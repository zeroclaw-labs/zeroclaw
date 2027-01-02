//! REST API handlers for the web dashboard.
//! All `/api/*` routes require bearer token authentication (PairingGuard).

use super::{AppState, GW_SESSION_PREFIX, gateway_cancel_key, gateway_session_key};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Json},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;
use zeroclaw_config::schema::{ChannelAliasInfo, Config};
use zeroclaw_infra::session_backend::StaleSettlement;
use zeroclaw_memory::MemoryEntry;

const MEMORY_API_CONTENT_MAX_CHARS: usize = 4096;
#[cfg(not(test))]
const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";

// Per-test upstream injection reaches the public HTTP handler without adding
// a production URL setting, global mutable test state or an auth bypass.
#[cfg(test)]
tokio::task_local! {
    static OPENROUTER_CREDITS_TEST_URL: String;
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct OpenRouterCreditsResponse {
    pub provider_alias: String,
    pub total_credits: f64,
    pub total_usage: f64,
    pub remaining_credits: f64,
}

#[derive(Debug, Deserialize)]
struct OpenRouterCreditsEnvelope {
    data: OpenRouterCreditsData,
}

#[derive(Debug, Deserialize)]
struct OpenRouterCreditsData {
    total_credits: f64,
    total_usage: f64,
}

fn active_openrouter_management_key(config: &Config) -> Option<(String, String)> {
    let mut agents: Vec<_> = config.agents.iter().collect();
    agents.sort_by_key(|(left, _)| *left);

    agents.into_iter().find_map(|(_, agent)| {
        if !agent.enabled {
            return None;
        }
        let (family, alias) = agent.model_provider.as_str().split_once('.')?;
        if family != "openrouter" {
            return None;
        }
        let provider = config.providers.models.openrouter.get(alias)?;
        if !provider.credit_balance_enabled {
            return None;
        }
        provider
            .base
            .api_key
            .as_deref()
            .filter(|key| !key.is_empty())?;
        provider
            .management_api_key
            .as_deref()
            .filter(|key| !key.is_empty())
            .map(|key| (alias.to_owned(), key.to_owned()))
    })
}

fn openrouter_credits_client(
    proxy: &zeroclaw_config::schema::ProxyConfig,
) -> anyhow::Result<reqwest::Client> {
    proxy
        .try_apply_to_reqwest_builder(
            reqwest::Client::builder().timeout(Duration::from_secs(5)),
            "model_provider.openrouter",
        )?
        .build()
        .map_err(Into::into)
}

fn integration_entry_json(
    entry: &zeroclaw_providers::integrations::IntegrationEntry,
) -> serde_json::Value {
    serde_json::json!({
        "name": &entry.name,
        "description": &entry.description,
        "category": entry.category,
        "category_label": entry.category.label(),
        "status": entry.status,
        // Canonical config map key (provider family key / ChannelsConfig map
        // key) for deep links; null when the entry has no config section.
        "key": &entry.key,
    })
}

// ── Bearer token auth extractor ─────────────────────────────────

/// Extract and validate bearer token from Authorization header.
pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.strip_prefix("Bearer "))
}

/// Verify bearer token against PairingGuard. Returns error response if unauthorized.
///
/// Only a shared-operator token passes. The routes behind this check act with
/// the operator's full authority, so a token bound to a roster user is
/// refused here; it works on the principal-aware surfaces instead.
pub(crate) fn require_auth(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if !state.pairing.require_pairing() {
        return Ok(());
    }

    let token = extract_bearer_token(headers).unwrap_or("");
    // Defense-in-depth: reject empty tokens explicitly so a future
    // refactor of is_authenticated cannot accidentally treat "" as valid.
    if token.is_empty() {
        // No bearer: a signed-in dashboard session may stand in for one,
        // as classified by the session layer for this request. Only an
        // administrator session is operator-equivalent.
        if let Some(caller) = crate::dashboard_session::current_caller() {
            return caller.admit_operator();
        }
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "Unauthorized — pair first via POST /pair, then send Authorization: Bearer <token>"
            })),
        ));
    }
    if state.pairing.is_authenticated(token) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "Unauthorized — pair first via POST /pair, then send Authorization: Bearer <token>"
            })),
        ))
    }
}

// ── Query parameters ─────────────────────────────────────────────

#[derive(Deserialize)]
pub struct MemoryQuery {
    pub query: Option<String>,
    pub category: Option<String>,
    /// Filter memories created at or after (RFC 3339 / ISO 8601)
    pub since: Option<String>,
    /// Filter memories created at or before (RFC 3339 / ISO 8601)
    pub until: Option<String>,
    /// When set to a configured agent alias, the request goes through
    /// that agent's per-alias memory backend (so SQL backends filter by
    /// the agent's UUID, Markdown reads only that agent's directory,
    /// etc.). Omit for the install-wide view.
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Deserialize)]
pub struct MemoryStoreBody {
    pub key: String,
    pub content: String,
    pub category: Option<String>,
    /// Configured agent alias to write under. When omitted the store goes
    /// to the install-wide memory backend (no per-agent attribution).
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Deserialize)]
pub struct MemoryDeleteQuery {
    /// Configured agent alias to delete from. Omit for the install-wide
    /// backend.
    #[serde(default)]
    pub agent: Option<String>,
}

#[derive(Deserialize)]
pub struct CronRunsQuery {
    pub limit: Option<u32>,
}

#[derive(Deserialize)]
pub struct CronAddBody {
    /// Configured agent alias the cron job will run as. Required —
    /// there is no default agent.
    pub agent: String,
    pub name: Option<String>,
    pub schedule: String,
    pub tz: Option<String>,
    pub command: Option<String>,
    pub job_type: Option<String>,
    pub prompt: Option<String>,
    pub delivery: Option<zeroclaw_runtime::cron::DeliveryConfig>,
    /// Agent session context: `"isolated"` (default) or `"main"`. For agent jobs,
    /// a present value that is not one of those two names is rejected; omitted
    /// keeps the isolated default. Same contract as the `cron_add` tool. Shell
    /// jobs ignore this field.
    pub session_target: Option<String>,
    pub model: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub delete_after_run: Option<bool>,
    /// If false, disable memory recall for this agent cron job (default: true).
    pub uses_memory: Option<bool>,
    /// Shell output format for shell-type cron jobs. `"wrapped"` (default) or
    /// `"raw"`. Only meaningful when `job_type` is `"shell"` (or inferred as
    /// shell when no prompt is given). Rejected for agent jobs.
    #[serde(default)]
    pub shell_output_format: Option<zeroclaw_config::schema::CronShellOutputFormat>,
}

// Keep the public CronAddBody usable in existing Rust struct literals.
#[derive(Deserialize)]
struct CronAddRequest {
    #[serde(flatten)]
    body: CronAddBody,
    /// Omit to start enabled, or send false to create a paused job.
    #[serde(default = "default_cron_job_enabled")]
    enabled: bool,
}

fn default_cron_job_enabled() -> bool {
    true
}

#[derive(Deserialize)]
pub struct CronPatchBody {
    /// Configured agent alias whose risk profile gates the new shell
    /// command. Only consulted when `command` is being patched; optional
    /// otherwise (e.g. a pure schedule/name change or an enable/disable
    /// toggle), so non-command patches need not supply it.
    #[serde(default)]
    pub agent: String,
    pub name: Option<String>,
    pub schedule: Option<String>,
    pub tz: Option<String>,
    pub clear_tz: Option<bool>,
    pub command: Option<String>,
    pub prompt: Option<String>,
    /// Toggle the job on/off without deleting it (pause/resume). `None` leaves
    /// the current state unchanged.
    pub enabled: Option<bool>,
    /// If false, disable memory recall for this agent cron job (default: true).
    pub uses_memory: Option<bool>,
    /// Shell output format override. `"wrapped"` (default) or `"raw"`.
    /// Only applied to shell-type jobs.
    #[serde(default)]
    pub shell_output_format: Option<zeroclaw_config::schema::CronShellOutputFormat>,
}

enum CronTimezonePatch {
    Preserve,
    Set(String),
    Clear,
}

fn bad_request(message: impl Into<String>) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": message.into() })),
    )
}

fn normalize_optional_timezone(
    tz: Option<String>,
) -> Result<Option<String>, (StatusCode, Json<serde_json::Value>)> {
    match tz {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err(bad_request(
                    "tz must be a non-empty IANA timezone; use clear_tz=true to clear it",
                ))
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        None => Ok(None),
    }
}

fn parse_timezone_patch(
    tz: Option<String>,
    clear_tz: Option<bool>,
) -> Result<CronTimezonePatch, (StatusCode, Json<serde_json::Value>)> {
    let tz = normalize_optional_timezone(tz)?;
    let clear_tz = clear_tz.unwrap_or(false);

    if clear_tz && tz.is_some() {
        return Err(bad_request("Provide either tz or clear_tz=true, not both"));
    }

    if clear_tz {
        Ok(CronTimezonePatch::Clear)
    } else if let Some(tz) = tz {
        Ok(CronTimezonePatch::Set(tz))
    } else {
        Ok(CronTimezonePatch::Preserve)
    }
}

fn cron_schedule_from_api(
    expr: String,
    tz: Option<String>,
) -> Result<zeroclaw_runtime::cron::Schedule, (StatusCode, Json<serde_json::Value>)> {
    let schedule = zeroclaw_runtime::cron::Schedule::Cron { expr, tz };
    zeroclaw_runtime::cron::validate_schedule(&schedule, chrono::Utc::now())
        .map_err(|e| bad_request(format!("Invalid cron schedule: {e}")))?;
    Ok(schedule)
}

#[derive(Deserialize)]
pub struct SessionMessagePostBody {
    pub content: String,
}

// ── Handlers ────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct StatusNodes {
    pub connected: Vec<String>,
    pub mdns_peers: Vec<crate::nodes::mdns::MdnsPeerSnapshot>,
}

#[derive(Debug, Clone, Serialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct StatusResponse {
    pub version: String,
    /// Dotted `<type>.<alias>` of the resolved model provider, or `null` when none is configured.
    /// The unqualified provider name is reserved; this field is always qualified.
    pub model_provider: Option<String>,
    pub model: String,
    /// Resolved model temperature, or `null` when no temperature is configured.
    pub temperature: Option<f64>,
    pub uptime_seconds: u64,
    /// RFC 3339 UTC wall-clock time when the daemon started.
    pub daemon_started_at: String,
    pub gateway_port: u16,
    pub locale: String,
    pub memory_backend: String,
    pub paired: bool,
    pub channels: BTreeMap<String, bool>,
    pub nodes: StatusNodes,
    pub health: zeroclaw_runtime::health::HealthSnapshot,
    /// Configured agent alias used for per-agent resolution, or `null` for the install-wide view.
    pub agent_alias: Option<String>,
    /// Self-process resource snapshot; unsupported hosts report zero memory and a null CPU value.
    pub process: zeroclaw_runtime::process_stats::ProcessStats,
    /// Whether the gateway polls for newer releases and shows an update indicator.
    pub check_updates: bool,
    /// Whether browser-triggered self-upgrade is enabled.
    pub allow_self_upgrade: bool,
    /// How the daemon is restarted after an upgrade: supervised, desktop_supervised,
    /// self-respawn, or manual.
    pub restart_mode: crate::version::RestartMode,
    /// Operator-facing command or instruction for completing an upgrade restart.
    pub restart_hint: String,
}

/// Query parameters for `GET /api/status`. Pass `?agent=<alias>` to
/// have `model_provider`, `model`, `temperature`, and `memory_backend`
/// reflect that specific agent's resolved config; omit it for the
/// install-wide summary.
/// The model a configured agent answers with, as the status page reports
/// it.
#[derive(Debug, Default)]
pub(crate) struct AgentModel {
    pub(crate) provider_ref: Option<String>,
    pub(crate) model: String,
    pub(crate) temperature: Option<f64>,
}

/// [`AgentModel`] for `alias`, or `None` when no such agent is configured.
pub(crate) fn agent_model(config: &Config, alias: &str) -> Option<AgentModel> {
    let agent = config.agent(alias)?;
    let provider_ref = if agent.model_provider.is_empty() {
        None
    } else {
        Some(agent.model_provider.as_str().to_string())
    };
    let resolved = config.resolved_model_provider_for_agent(alias);
    let model = resolved
        .as_ref()
        .and_then(|(_, _, cfg)| cfg.model.clone())
        .unwrap_or_default();
    let temperature = resolved.as_ref().and_then(|(_, _, cfg)| cfg.temperature);
    Some(AgentModel {
        provider_ref,
        model,
        temperature,
    })
}

#[derive(Debug, Deserialize)]
pub struct StatusQuery {
    #[serde(default)]
    pub agent: Option<String>,
}

/// GET /api/status — system status overview
pub async fn handle_api_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<StatusQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let health = zeroclaw_runtime::health::snapshot();

    // Per-alias map keyed by composite `<type>.<alias>`. Every
    // populated `[channels.<type>.<alias>]` is a separate dashboard row.
    let mut channels = BTreeMap::new();
    for info in config.channels_by_alias() {
        let composite = format!("{}.{}", info.channel_type, info.alias);
        channels.insert(composite, true);
    }

    let locale = config
        .locale
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or_else(zeroclaw_runtime::i18n::detect_locale);

    // Per-agent resolution when `?agent=<alias>` is supplied. Falls back
    // to the install-wide first-of-each view when the alias is unknown
    // (so the dashboard's old shape still renders during onboarding,
    // before any agent exists).
    let agent_alias = query.agent.as_deref().filter(|s| !s.trim().is_empty());
    let (model_provider, model, temperature, memory_backend) =
        match agent_alias.and_then(|alias| config.agent(alias).map(|a| (alias, a))) {
            Some((alias, _)) => {
                let AgentModel {
                    provider_ref,
                    model,
                    temperature,
                } = agent_model(&config, alias).unwrap_or_default();
                // Report the effective backend, not the per-agent selector:
                // only markdown and none override the install-wide
                // `[memory].backend`.
                let backend = zeroclaw_memory::configured_memory_backend(&config, Some(alias));
                (provider_ref, model, temperature, backend)
            }
            None => (
                config
                    .providers
                    .models
                    .iter_entries()
                    .next()
                    .map(|(ty, alias, _)| format!("{ty}.{alias}")),
                state.model.clone(),
                state.temperature,
                state.mem.name().to_string(),
            ),
        };

    let process = zeroclaw_runtime::process_stats::sample();

    // Upgrade affordance: whether the dashboard should poll for updates / offer
    // the upgrade button, and which restart command to show afterwards.
    let restart = crate::version::detect_restart();

    let body = StatusResponse {
        version: env!("CARGO_PKG_VERSION").to_string(),
        model_provider,
        model,
        temperature,
        uptime_seconds: health.uptime_seconds,
        daemon_started_at: zeroclaw_runtime::health::daemon_started_at(),
        gateway_port: state
            .config_authority
            .bound_gateway_port()
            .unwrap_or(config.gateway.port),
        locale,
        memory_backend,
        paired: state.pairing.is_paired(),
        channels,
        nodes: StatusNodes {
            connected: state.node_registry.node_ids(),
            mdns_peers: state.mdns_peer_registry.snapshots(),
        },
        health,
        agent_alias: agent_alias.map(String::from),
        process,
        check_updates: config.gateway.check_updates,
        allow_self_upgrade: config.gateway.allow_self_upgrade,
        restart_mode: restart.mode,
        restart_hint: restart.hint,
    };

    Json(body).into_response()
}

#[derive(Debug, Deserialize)]
pub struct ToolsQuery {
    #[serde(default)]
    pub agent: Option<String>,
}

/// GET /api/tools - list registered tool specs, optionally scoped to `?agent=`
pub async fn handle_api_tools(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ToolsQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let registry = query
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|alias| !alias.is_empty())
        .and_then(|alias| state.tools_registry_by_agent.get(alias).cloned())
        .unwrap_or_else(|| std::sync::Arc::clone(&state.tools_registry));

    let tools: Vec<serde_json::Value> = registry
        .iter()
        .map(|spec| {
            let display_description =
                zeroclaw_tools::mcp_context::unwrap_mcp_tool_description_for_display(
                    &spec.description,
                );
            let mut tool = serde_json::json!({
                "name": spec.name,
                "description": display_description,
                "parameters": spec.parameters,
            });
            if let Some(output) = &spec.output {
                tool["output"] = output.clone();
            }
            if !spec.param_domains.is_empty() {
                tool["param_domains"] = serde_json::json!(spec.param_domains);
            }
            tool
        })
        .collect();

    Json(serde_json::json!({"tools": tools})).into_response()
}

/// GET /api/cron — list cron jobs
pub async fn handle_api_cron_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    match zeroclaw_runtime::cron::list_jobs(&config) {
        Ok(jobs) => Json(serde_json::json!({"jobs": jobs})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to list cron jobs: {e}")})),
        )
            .into_response(),
    }
}

/// Create an enabled job using the original Rust request type.
pub async fn handle_api_cron_add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CronAddBody>,
) -> impl IntoResponse {
    add_cron_job(&state, &headers, body, default_cron_job_enabled())
}

/// POST /api/cron — create an enabled or paused job.
pub(crate) fn cron_add_route() -> axum::routing::MethodRouter<AppState> {
    axum::routing::post(handle_api_cron_add_request)
}

async fn handle_api_cron_add_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CronAddRequest>,
) -> impl IntoResponse {
    add_cron_job(&state, &headers, request.body, request.enabled)
}

fn add_cron_job(
    state: &AppState,
    headers: &HeaderMap,
    body: CronAddBody,
    enabled: bool,
) -> axum::response::Response {
    if let Err(e) = require_auth(state, headers) {
        return e.into_response();
    }

    let CronAddBody {
        agent: agent_alias,
        name,
        schedule,
        tz,
        command,
        job_type,
        prompt,
        delivery,
        session_target,
        model,
        allowed_tools,
        delete_after_run,
        uses_memory,
        shell_output_format,
    } = body;

    let _reservation = match state
        .agent_lifecycle
        .reserve_config_mutation(agent_alias.trim())
    {
        Ok(reservation) => reservation,
        Err(error) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({
                    "error": error.to_string()
                })),
            )
                .into_response();
        }
    };
    let config = state.config.read().clone();
    if config.agent(&agent_alias).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!(
                "Unknown agent {agent_alias:?} (no [agents.{agent_alias}] entry configured)"
            )})),
        )
            .into_response();
    }
    let tz = match normalize_optional_timezone(tz) {
        Ok(tz) => tz,
        Err(e) => return e.into_response(),
    };
    let schedule = match cron_schedule_from_api(schedule, tz) {
        Ok(schedule) => schedule,
        Err(e) => return e.into_response(),
    };
    if let Err(e) = zeroclaw_runtime::cron::validate_delivery_config(delivery.as_ref()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!("Failed to add cron job: {e}")})),
        )
            .into_response();
    }

    // Determine job type: explicit field, or infer "agent" when prompt is provided.
    let is_agent =
        matches!(job_type.as_deref(), Some("agent")) || (job_type.is_none() && prompt.is_some());
    let job = zeroclaw_runtime::cron::NewCronJob {
        agent_alias: &agent_alias,
        name,
        schedule,
        delivery,
        enabled,
    };

    let result = if is_agent {
        if shell_output_format.is_some() {
            return bad_request(
                "shell_output_format is not applicable to agent jobs; agent execution ignores it",
            )
            .into_response();
        }
        let prompt = match prompt.as_deref() {
            Some(p) if !p.trim().is_empty() => p,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": "Missing 'prompt' for agent job"})),
                )
                    .into_response();
            }
        };

        let session_target = match session_target {
            Some(raw) => match zeroclaw_runtime::cron::SessionTarget::try_parse(&raw) {
                Ok(target) => target,
                Err(e) => return bad_request(e).into_response(),
            },
            None => zeroclaw_runtime::cron::SessionTarget::Isolated,
        };

        let default_delete = matches!(job.schedule, zeroclaw_runtime::cron::Schedule::At { .. });
        let delete_after_run = delete_after_run.unwrap_or(default_delete);

        job.add_agent(
            &config,
            prompt,
            session_target,
            model,
            delete_after_run,
            allowed_tools,
            uses_memory.unwrap_or(true),
        )
    } else {
        let command = match command.as_deref() {
            Some(c) if !c.trim().is_empty() => c,
            _ => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({"error": "Missing 'command' for shell job"})),
                )
                    .into_response();
            }
        };

        job.add_shell(
            &config,
            command,
            false,
            shell_output_format.unwrap_or_default(),
        )
    };

    match result {
        Ok(job) => Json(serde_json::json!({"status": "ok", "job": job})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to add cron job: {e}")})),
        )
            .into_response(),
    }
}

/// GET /api/cron/:id/runs — list recent runs for a cron job
pub async fn handle_api_cron_runs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(params): Query<CronRunsQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let limit = params.limit.unwrap_or(20).clamp(1, 100) as usize;
    let config = state.config.read().clone();

    // A missing job is not necessarily a missing history: a successful
    // auto-delete one-shot removes its job row while its run record is
    // retained durably. 404 only when neither the job nor any run exists.
    if let Err(e) = zeroclaw_runtime::cron::get_job(&config, &id) {
        let retained = zeroclaw_runtime::cron::list_runs(&config, &id, 1)
            .map(|runs| !runs.is_empty())
            .unwrap_or(false);
        if !retained {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("Cron job not found: {e}")})),
            )
                .into_response();
        }
    }

    match zeroclaw_runtime::cron::list_runs(&config, &id, limit) {
        Ok(runs) => {
            let runs_json: Vec<serde_json::Value> = runs
                .iter()
                .map(|r| {
                    serde_json::json!({
                        "id": r.id,
                        "job_id": r.job_id,
                        "started_at": r.started_at.to_rfc3339(),
                        "finished_at": r.finished_at.to_rfc3339(),
                        "status": r.status,
                        "output": r.output,
                        "duration_ms": r.duration_ms,
                        "execution": r.execution,
                        "delivery": r.delivery,
                        "persistence": r.persistence,
                        "principal": r.principal,
                        "executing_agent": r.executing_agent,
                    })
                })
                .collect();
            Json(serde_json::json!({"runs": runs_json})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to list cron runs: {e}")})),
        )
            .into_response(),
    }
}

/// POST /api/cron/:id/run — trigger a cron job manually
pub async fn handle_api_cron_run(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let selection = zeroclaw_runtime::live_config_authority::AgentExecutionCapability::from_parts(
        state.config.clone(),
        state.agent_lifecycle.clone(),
    )
    .capture_selection();
    let config = state.config.read().clone();

    let job = match zeroclaw_runtime::cron::get_job(&config, &id) {
        Ok(job) => job,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("Cron job not found: {e}")})),
            )
                .into_response();
        }
    };

    let event_tx = Some(state.event_tx.clone());
    let result = zeroclaw_runtime::cron::scheduler::run_manual_job_with_selection(
        &config,
        &job,
        zeroclaw_runtime::cron::scheduler::CronDeliveryContext::GatewayManual,
        &event_tx,
        Some(selection),
    )
    .await;

    Json(serde_json::json!({
        "status": result.status,
        "job_id": result.job_id,
        "success": result.success,
        "output": result.output,
        "duration_ms": result.duration_ms,
        "started_at": result.started_at.to_rfc3339(),
        "finished_at": result.finished_at.to_rfc3339(),
    }))
    .into_response()
}

/// PATCH /api/cron/:id — update an existing cron job
pub async fn handle_api_cron_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<CronPatchBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let agent_alias = body.agent.clone();
    let CronPatchBody {
        agent: _,
        name,
        schedule: schedule_expr,
        tz,
        clear_tz,
        command,
        prompt,
        enabled,
        uses_memory,
        shell_output_format,
    } = body;
    let timezone_patch = match parse_timezone_patch(tz, clear_tz) {
        Ok(patch) => patch,
        Err(e) => return e.into_response(),
    };

    let existing = match zeroclaw_runtime::cron::get_job(&config, &id) {
        Ok(j) => j,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": format!("Cron job not found: {e}")})),
            )
                .into_response();
        }
    };
    let is_agent = matches!(existing.job_type, zeroclaw_runtime::cron::JobType::Agent);
    if shell_output_format.is_some() {
        if is_agent {
            return bad_request(
                "shell_output_format is not applicable to agent jobs; agent execution ignores it",
            )
            .into_response();
        }
        if existing.source == "declarative" {
            return bad_request(format!(
                "shell_output_format for declarative job '{id}' is set via \
                 cron.{id}.shell_output_format in config.toml, not the API; \
                 the DB column is not read for declarative jobs and this PATCH would have no effect"
            ))
            .into_response();
        }
    }
    let setting_shell_command = !is_agent && (command.is_some() || prompt.is_some());
    if setting_shell_command && config.agent(&agent_alias).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!(
                "Unknown agent {a:?} (no [agents.{a}] entry configured)",
                a = agent_alias
            )})),
        )
            .into_response();
    }
    let new_expr = schedule_expr
        .as_deref()
        .map(str::trim)
        .filter(|expr| !expr.is_empty())
        .map(str::to_string);
    let timezone_changed = !matches!(timezone_patch, CronTimezonePatch::Preserve);
    let schedule = if new_expr.is_some() || timezone_changed {
        let (expr, existing_tz) = match (&existing.schedule, new_expr) {
            (_, Some(expr)) => {
                let existing_tz = match &existing.schedule {
                    zeroclaw_runtime::cron::Schedule::Cron { tz, .. } => tz.clone(),
                    _ => None,
                };
                (expr, existing_tz)
            }
            (zeroclaw_runtime::cron::Schedule::Cron { expr, tz }, None) => {
                (expr.clone(), tz.clone())
            }
            (_, None) => {
                return bad_request("tz can only be updated on cron schedules").into_response();
            }
        };
        let tz = match timezone_patch {
            CronTimezonePatch::Preserve => existing_tz,
            CronTimezonePatch::Set(tz) => Some(tz),
            CronTimezonePatch::Clear => None,
        };
        match cron_schedule_from_api(expr, tz) {
            Ok(schedule) => Some(schedule),
            Err(e) => return e.into_response(),
        }
    } else {
        None
    };
    let (patch_command, patch_prompt) = if is_agent {
        (None, command.or(prompt))
    } else {
        (command.or(prompt), None)
    };

    let patch = zeroclaw_runtime::cron::CronJobPatch {
        name,
        schedule,
        command: patch_command,
        prompt: patch_prompt,
        enabled,
        uses_memory,
        shell_output_format,
        ..zeroclaw_runtime::cron::CronJobPatch::default()
    };

    match zeroclaw_runtime::cron::update_shell_job_with_approval(
        &config,
        &agent_alias,
        &id,
        patch,
        false,
    ) {
        Ok(job) => Json(serde_json::json!({"status": "ok", "job": job})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to update cron job: {e}")})),
        )
            .into_response(),
    }
}

/// DELETE /api/cron/:id — remove a cron job
pub async fn handle_api_cron_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    match zeroclaw_runtime::cron::remove_job(&config, &id) {
        Ok(()) => Json(serde_json::json!({"status": "ok"})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to remove cron job: {e}")})),
        )
            .into_response(),
    }
}

/// GET /api/cron/settings — return cron subsystem settings
pub async fn handle_api_cron_settings_get(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    Json(serde_json::json!({
        "enabled": config.scheduler.enabled,
        "catch_up_on_startup": config.scheduler.catch_up_on_startup,
        "max_run_history": config.scheduler.max_run_history,
    }))
    .into_response()
}

/// PATCH /api/cron/settings — update cron subsystem settings
pub async fn handle_api_cron_settings_patch(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    // Admit one serialized config commit: held from this read through the
    // save-and-publish below so a concurrent config writer can't land
    // between them. The save runs retained on the commit, so a dropped
    // request cannot abandon a dispatched save without its publication.
    let commit = match state.begin_config_commit().await {
        Ok(commit) => commit,
        Err(_) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({
                    "error": "config commit refused without any change: the daemon generation is closing"
                })),
            )
                .into_response();
        }
    };
    let mut config = commit.current_config();

    if let Some(v) = body.get("enabled").and_then(|v| v.as_bool()) {
        config.scheduler.enabled = v;
        config.mark_dirty("scheduler.enabled");
    }
    if let Some(v) = body.get("catch_up_on_startup").and_then(|v| v.as_bool()) {
        config.scheduler.catch_up_on_startup = v;
        config.mark_dirty("scheduler.catch-up-on-startup");
    }
    if let Some(v) = body.get("max_run_history").and_then(|v| v.as_u64()) {
        config.scheduler.max_run_history = u32::try_from(v).unwrap_or(u32::MAX);
        config.mark_dirty("scheduler.max-run-history");
    }

    let revision = match commit.next_revision() {
        Ok(revision) => revision,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("config revision unavailable: {e}")})),
            )
                .into_response();
        }
    };
    let task =
        zeroclaw_runtime::live_config_authority::spawn_agent_lifecycle_job(Box::pin(async move {
            if let Err(e) = config.save_dirty().await {
                return Err(format!("Failed to save config: {e}"));
            }
            commit
                .publish(revision, config.clone())
                .map_err(|e| format!("Failed to publish config: {e}"))?;
            Ok(config)
        }));
    let config = match task.await {
        Ok(Ok(config)) => config,
        Ok(Err(message)) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": message})),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("config commit task failed: {e}")})),
            )
                .into_response();
        }
    };

    Json(serde_json::json!({
        "status": "ok",
        "enabled": config.scheduler.enabled,
        "catch_up_on_startup": config.scheduler.catch_up_on_startup,
        "max_run_history": config.scheduler.max_run_history,
    }))
    .into_response()
}

/// GET /api/integrations — list all integrations with status
pub async fn handle_api_integrations(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let entries = zeroclaw_providers::integrations::registry::all_integrations(&config);

    let integrations: Vec<serde_json::Value> = entries.iter().map(integration_entry_json).collect();

    Json(serde_json::json!({"integrations": integrations})).into_response()
}

/// GET /api/integrations/settings — return per-integration settings (enabled + category)
pub async fn handle_api_integrations_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let entries = zeroclaw_providers::integrations::registry::all_integrations(&config);

    let mut settings = serde_json::Map::new();
    for entry in &entries {
        let enabled = matches!(
            entry.status,
            zeroclaw_providers::integrations::IntegrationStatus::Active
        );
        settings.insert(
            entry.name.clone(),
            serde_json::json!({
                "enabled": enabled,
                "category": entry.category,
                "status": entry.status,
            }),
        );
    }

    Json(serde_json::json!({"settings": settings})).into_response()
}

/// POST /api/doctor — run diagnostics
pub async fn handle_api_doctor(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let results = zeroclaw_runtime::doctor::diagnose(&config);

    let ok_count = results
        .iter()
        .filter(|r| r.severity == zeroclaw_runtime::doctor::Severity::Ok)
        .count();
    let warn_count = results
        .iter()
        .filter(|r| r.severity == zeroclaw_runtime::doctor::Severity::Warn)
        .count();
    let error_count = results
        .iter()
        .filter(|r| r.severity == zeroclaw_runtime::doctor::Severity::Error)
        .count();

    Json(serde_json::json!({
        "results": results,
        "summary": {
            "ok": ok_count,
            "warnings": warn_count,
            "errors": error_count,
        }
    }))
    .into_response()
}

async fn resolve_memory_handle(
    state: &AppState,
    agent_alias: Option<&str>,
) -> Result<std::sync::Arc<dyn zeroclaw_memory::Memory>, (StatusCode, Json<serde_json::Value>)> {
    let alias = match agent_alias.map(str::trim).filter(|s| !s.is_empty()) {
        Some(a) => a,
        None => return Ok(state.mem.clone()),
    };
    let config = state.config.read().clone();
    if config.agent(alias).is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": format!(
                "Unknown agent {alias:?} (no [agents.{alias}] entry configured)"
            )})),
        ));
    }
    let api_key = config
        .resolved_model_provider_for_agent(alias)
        .and_then(|(_, _, cfg)| cfg.api_key.clone());
    zeroclaw_memory::create_memory_for_agent(&config, alias, api_key.as_deref())
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(
                    serde_json::json!({"error": format!("Failed to build per-agent memory: {e:#}")}),
                ),
            )
        })
}

/// GET /api/memory — list or search memory entries
pub async fn handle_api_memory_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<MemoryQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let mem = match resolve_memory_handle(&state, params.agent.as_deref()).await {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };

    // Use recall when query or time range is provided
    if params.query.is_some() || params.since.is_some() || params.until.is_some() {
        let query = params.query.as_deref().unwrap_or("");
        let since = params.since.as_deref();
        let until = params.until.as_deref();
        match mem.recall(query, 50, None, since, until).await {
            Ok(entries) => {
                let entries = match params.category.as_deref() {
                    Some(cat) => entries
                        .into_iter()
                        .filter(|e| e.category.to_string() == cat)
                        .collect(),
                    None => entries,
                };
                Json(serde_json::json!({
                    "entries": sanitize_memory_entries_for_api(entries)
                }))
                .into_response()
            }
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Memory recall failed: {e}")})),
            )
                .into_response(),
        }
    } else {
        // List mode
        let category = params.category.as_deref().map(|cat| match cat {
            "core" => zeroclaw_memory::MemoryCategory::Core,
            "daily" => zeroclaw_memory::MemoryCategory::Daily,
            "conversation" => zeroclaw_memory::MemoryCategory::Conversation,
            other => zeroclaw_memory::MemoryCategory::Custom(other.to_string()),
        });

        match mem.list(category.as_ref(), None).await {
            Ok(entries) => Json(serde_json::json!({
                "entries": sanitize_memory_entries_for_api(entries)
            }))
            .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Memory list failed: {e}")})),
            )
                .into_response(),
        }
    }
}

fn sanitize_memory_entries_for_api(entries: Vec<MemoryEntry>) -> Vec<MemoryEntry> {
    entries
        .into_iter()
        .map(|mut entry| {
            entry.content = truncate_with_ellipsis_total_chars(entry.content);
            entry
        })
        .collect()
}

fn truncate_with_ellipsis_total_chars(mut s: String) -> String {
    if s.char_indices().nth(MEMORY_API_CONTENT_MAX_CHARS).is_none() {
        return s;
    }

    let keep_chars = MEMORY_API_CONTENT_MAX_CHARS - 3;
    let cut_idx = s
        .char_indices()
        .nth(keep_chars)
        .map(|(idx, _)| idx)
        .unwrap_or(s.len());
    s.truncate(cut_idx);
    s.push_str("...");
    s
}

/// POST /api/memory — store a memory entry
pub async fn handle_api_memory_store(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MemoryStoreBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let category = body
        .category
        .as_deref()
        .map(|cat| match cat {
            "core" => zeroclaw_memory::MemoryCategory::Core,
            "daily" => zeroclaw_memory::MemoryCategory::Daily,
            "conversation" => zeroclaw_memory::MemoryCategory::Conversation,
            other => zeroclaw_memory::MemoryCategory::Custom(other.to_string()),
        })
        .unwrap_or(zeroclaw_memory::MemoryCategory::Core);

    let mem = match resolve_memory_handle(&state, body.agent.as_deref()).await {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };

    match mem.store(&body.key, &body.content, category, None).await {
        Ok(()) => Json(serde_json::json!({"status": "ok"})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Memory store failed: {e}")})),
        )
            .into_response(),
    }
}

/// DELETE /api/memory/:key — delete a memory entry
pub async fn handle_api_memory_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(key): Path<String>,
    Query(query): Query<MemoryDeleteQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let mem = match resolve_memory_handle(&state, query.agent.as_deref()).await {
        Ok(m) => m,
        Err(e) => return e.into_response(),
    };

    match mem.forget(&key).await {
        Ok(deleted) => {
            Json(serde_json::json!({"status": "ok", "deleted": deleted})).into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Memory forget failed: {e}")})),
        )
            .into_response(),
    }
}

/// Query parameters for `GET /api/cost`. When `agent` is set, the
/// returned summary filters to records attributed to that alias.
#[derive(Debug, Deserialize)]
pub struct CostQuery {
    #[serde(default)]
    pub agent: Option<String>,
    /// RFC3339 UTC instants — caller-computed window bounds. The
    /// dashboard derives them in the operator's local timezone so
    /// "today" means the operator's today, not the daemon's UTC today.
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    /// Chat session id. When set, the response adds that conversation's
    /// ledger totals as `conversation`; `cost` and `budget` are unaffected.
    #[serde(default)]
    pub conversation: Option<String>,
}

/// The spending limits the dashboard draws its cost bars against, from the
/// config the budget check reads: the running tracker's when there is one,
/// otherwise the live `[cost]` section. `tracking` is false when the gateway
/// holds no tracker or `[cost].enabled` is off. A limit is `null` when it isn't a finite
/// number, so the dashboard shows the amount without a bar. The warning
/// percentage is capped at 100, as the budget check caps it.
fn cost_budget(state: &AppState) -> serde_json::Value {
    let (tracking, cost) = match &state.cost_tracker {
        Some(tracker) => {
            let cost = tracker.config();
            (cost.enabled, cost)
        }
        None => (false, state.config.read().cost.clone()),
    };
    let limit = |usd: f64| usd.is_finite().then_some(usd);
    serde_json::json!({
        "tracking": tracking,
        "daily_limit_usd": limit(cost.daily_limit_usd),
        "monthly_limit_usd": limit(cost.monthly_limit_usd),
        "warn_at_percent": cost.warn_at_percent.min(100),
    })
}

/// GET /api/cost — cost summary over `[from, to)` (either bound omitted
/// = unbounded on that side), plus the spending limits as `budget` (see
/// `cost_budget`). Pass `?agent=<alias>` for the per-agent view, which
/// ignores from/to and returns the alias's session+daily rollup. Pass
/// `?conversation=<session_id>` to also get that chat's totals. Without
/// `?agent=`, `period_models` lists paid spend per model for the current UTC
/// day and month.
pub async fn handle_api_cost(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CostQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let parse_bound = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|d| d.with_timezone(&chrono::Utc))
    };
    let from = query.from.as_deref().and_then(parse_bound);
    let to = query.to.as_deref().and_then(parse_bound);

    let conversation = query.conversation.as_deref().filter(|id| !id.is_empty());
    if conversation.is_some_and(|id| !zeroclaw_api::session_keys::is_canonical_session_key(id)) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid conversation id"})),
        )
            .into_response();
    }

    let summary_failed = |e: anyhow::Error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Cost summary failed: {e}")})),
        )
            .into_response()
    };

    let agent = query.agent.as_deref().filter(|s| !s.is_empty());
    let (cost, period_models) = match (&state.cost_tracker, agent) {
        (Some(tracker), Some(alias)) => match tracker.get_summary_for_agent(alias) {
            Ok(summary) => (serde_json::json!(summary), None),
            Err(e) => return summary_failed(e),
        },
        (Some(tracker), None) => match tracker.get_summary_in_bounds_with_period_models(from, to) {
            Ok((summary, models)) => (serde_json::json!(summary), Some(models)),
            Err(e) => return summary_failed(e),
        },
        (None, Some(_)) => (
            serde_json::json!(zeroclaw_config::cost::CostSummary::default()),
            None,
        ),
        (None, None) => (
            serde_json::json!(zeroclaw_config::cost::CostSummary::default()),
            Some(zeroclaw_config::cost::PeriodModelCosts::default()),
        ),
    };
    let mut body = serde_json::json!({
        "cost": cost,
        "budget": cost_budget(&state),
    });

    // Global spend only: the per-agent view must not carry other agents' models.
    if let Some(period_models) = period_models {
        body["period_models"] = serde_json::json!(period_models);
    }

    if let Some(id) = conversation {
        // `id` is the chat's session id, never its storage key, so a leading
        // `gw_` is part of the id. WebSocket turns record `gw_<id>`; RPC and
        // ACP turns record `<id>`.
        let gateway_key = format!("{GW_SESSION_PREFIX}{id}");
        let mut keys = vec![gateway_key.as_str()];
        // A recorded `gw_x` also means WebSocket chat `x`, so never match a
        // prefixed id bare.
        if !id.starts_with(GW_SESSION_PREFIX) {
            keys.push(id);
        }
        let stats = match &state.cost_tracker {
            Some(tracker) => match tracker.get_conversation_usage(&keys) {
                Ok(stats) => stats,
                Err(e) => return summary_failed(e),
            },
            None => Default::default(),
        };
        body["conversation"] = serde_json::json!(stats);
    }

    Json(body).into_response()
}

/// GET /api/openrouter/credits — account credit totals for an active
/// OpenRouter-backed agent. The dashboard treats 204 as unavailable and hides
/// the card. Secrets and upstream response bodies never cross this boundary.
pub async fn handle_api_openrouter_credits(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let (selection, proxy) = {
        let config = state.config.read();
        (
            active_openrouter_management_key(&config),
            config.proxy.clone(),
        )
    };
    let Some((provider_alias, management_key)) = selection else {
        return StatusCode::NO_CONTENT.into_response();
    };

    let client = match openrouter_credits_client(&proxy) {
        Ok(client) => client,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": error.to_string()})),
                "failed to build OpenRouter credits client"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
    };

    #[cfg(test)]
    let credits_url = OPENROUTER_CREDITS_TEST_URL
        .try_with(Clone::clone)
        .expect("credits tests must scope a controlled upstream");
    #[cfg(not(test))]
    let credits_url = OPENROUTER_CREDITS_URL;

    let response = match client
        .get(credits_url)
        .bearer_auth(management_key)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": error.to_string()})),
                "OpenRouter credits request failed"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
    };

    let status = response.status();
    if !status.is_success() {
        let message = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                "OpenRouter credits API rejected the configured management key"
            }
            _ => "OpenRouter credits API returned an unsuccessful status",
        };
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({"status": status.as_u16()})),
            message
        );
        return StatusCode::NO_CONTENT.into_response();
    }

    let credits = match response.json::<OpenRouterCreditsEnvelope>().await {
        Ok(credits) => credits.data,
        Err(error) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"error": error.to_string()})),
                "OpenRouter credits API returned an invalid response"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
    };

    Json(OpenRouterCreditsResponse {
        provider_alias,
        total_credits: credits.total_credits,
        total_usage: credits.total_usage,
        remaining_credits: credits.total_credits - credits.total_usage,
    })
    .into_response()
}

/// GET /api/cli-tools — discovered CLI tools
pub async fn handle_api_cli_tools(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    // `discover_cli_tools` spawns child processes and blocks; keep it off the
    // async executor so a slow PATH scan can't stall other gateway requests.
    let tools = match tokio::task::spawn_blocking(|| {
        zeroclaw_tools::cli_discovery::discover_cli_tools(&[], &[])
    })
    .await
    {
        Ok(tools) => tools,
        Err(e) => {
            // The blocking task panicked; degrade to an empty list rather
            // than failing the request, but record why it was empty.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                "cli-tools discovery task failed; returning empty list"
            );
            Vec::new()
        }
    };

    Json(serde_json::json!({"cli_tools": tools})).into_response()
}

/// GET /api/channels — list configured channels with status
pub async fn handle_api_channels(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let health = zeroclaw_runtime::health::snapshot();
    // One entry per `[channels.<type>.<alias>]` block. Owning
    // agent comes from the agents.<alias>.channels reverse lookup.
    let channels: Vec<serde_json::Value> = config
        .channels_by_alias()
        .into_iter()
        .map(|info| {
            let composite = format!("{}.{}", info.channel_type, info.alias);
            let compiled_key = compiled_readiness_key_for_alias(&config, &info);
            let compiled = zeroclaw_channels::listing::is_channel_type_compiled(compiled_key);
            let readiness = channel_readiness(&config, &info, &health, &state);
            let (status, health_status) = if compiled {
                channel_readiness_summary(&readiness)
            } else {
                ("not_compiled", "unavailable")
            };
            serde_json::json!({
                "name": composite,
                "type": info.channel_type,
                "alias": info.alias,
                "owning_agent": info.owning_agent,
                "enabled": info.enabled,
                "compiled": compiled,
                "status": status,
                "message_count": 0,
                "last_message_at": null,
                "health": health_status,
                "readiness": readiness,
            })
        })
        .collect();

    Json(serde_json::json!({ "channels": channels })).into_response()
}

/// POST /api/channels/{channel}/relink — replace a QR channel's pairing.
///
/// `{channel}` is the composite `<type>.<alias>` name returned by
/// `GET /api/channels`. Dispatches to the channel-owned relink hook
/// ([`zeroclaw_channels::login_relink::relink`]); the gateway performs no
/// file operations of its own and holds no knowledge of channel session
/// layouts.
///
/// Responses (all authenticated via the standard bearer guard):
///
/// - `200` with `"outcome": "cleared"` — persisted login removed
///   (`"removed"` lists the paths). `"restart_required": true`: the running
///   channel keeps its in-memory session until the daemon restarts it, so
///   the caller follows up with `POST /admin/reload` (which enforces its
///   own, stricter admin policy — relink deliberately does not bypass it).
/// - `200` with `"outcome": "nothing_to_clear"` — the channel supports
///   relinking but held no persisted login; the next start already mints a
///   fresh QR.
/// - `409` with `"outcome": "unsupported"` — the channel type has no relink
///   hook (it does not use QR-pairing sessions) or its feature is not
///   compiled into this binary. **Explicit no-op: nothing was touched.**
/// - `404` — no `[channels.<type>.<alias>]` block matches `{channel}`.
pub async fn handle_api_channel_relink(
    State(state): State<AppState>,
    Path(channel): Path<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let config = state.config.read().clone();
    let Some(info) = config
        .channels_by_alias()
        .into_iter()
        .find(|info| format!("{}.{}", info.channel_type, info.alias) == channel)
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": format!("unknown channel {channel} — use the composite name from GET /api/channels"),
            })),
        )
            .into_response();
    };

    // Resolve the string key to the typed QR-pairing channel once; probe
    // and relink dispatch on the same enum. `None` means the channel type
    // has no relink hook or its feature is not compiled — an explicit
    // no-op conflict where nothing is touched.
    let compiled_key = compiled_readiness_key_for_alias(&config, &info);
    let Some(qr_channel) = zeroclaw_channels::listing::qr_pairing_channel(compiled_key) else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "channel": channel,
                "outcome": "unsupported",
                "error": format!(
                    "channel type {} has no relink operation (it does not use QR-pairing sessions) \
                     or the feature is not compiled into this binary; nothing was changed",
                    info.channel_type
                ),
            })),
        )
            .into_response();
    };

    match zeroclaw_channels::login_relink::relink(qr_channel, &config, &info.alias) {
        Ok(zeroclaw_channels::login_relink::RelinkOutcome::Cleared { removed }) => {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(::serde_json::json!({"channel": channel, "removed": removed})),
                "channel persisted login cleared for relink"
            );
            Json(serde_json::json!({
                "channel": channel,
                "outcome": "cleared",
                "removed": removed,
                "restart_required": true,
                "note": "restart the channel (POST /admin/reload) to begin the fresh QR pairing",
            }))
            .into_response()
        }
        Ok(zeroclaw_channels::login_relink::RelinkOutcome::NothingToClear) => {
            Json(serde_json::json!({
                "channel": channel,
                "outcome": "nothing_to_clear",
                "removed": [],
                "restart_required": false,
                "note": "no persisted login was stored; the next channel start already begins a fresh QR pairing",
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "channel": channel,
                "error": format!("failed to clear persisted login: {e}"),
            })),
        )
            .into_response(),
    }
}

/// GET /api/tuis — list connected TUI sessions
pub async fn handle_api_tuis(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let tuis: Vec<serde_json::Value> = state
        .tui_registry
        .as_ref()
        .map(|r| {
            r.list()
                .into_iter()
                .map(|e| {
                    serde_json::json!({
                        "tui_id": e.tui_id,
                        "connected_at": e.connected_at.to_rfc3339(),
                        "peer_label": e.peer_label,
                        "transport": e.transport,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    Json(serde_json::json!({ "tuis": tuis })).into_response()
}

fn compiled_readiness_key_for_alias<'a>(config: &'a Config, info: &'a ChannelAliasInfo) -> &'a str {
    if info.channel_type == "whatsapp"
        && config
            .channels
            .whatsapp
            .get(&info.alias)
            .is_some_and(|whatsapp| whatsapp.backend_type() == "web")
    {
        "whatsapp-web"
    } else {
        info.channel_type.as_str()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ChannelReadinessState {
    Ready,
    Missing,
    Unknown,
}

const CHANNEL_LISTENER_HEALTH_MAX_AGE_SECS: i64 = 30;

#[derive(Debug, Clone, Serialize)]
struct ChannelReadiness {
    enabled: ChannelReadinessState,
    bound_to_agent: ChannelReadinessState,
    authenticated: ChannelReadinessState,
    listening: ChannelReadinessState,
    requirements: Vec<String>,
    notes: Vec<String>,
}

fn channel_readiness(
    config: &zeroclaw_config::schema::Config,
    info: &zeroclaw_config::schema::ChannelAliasInfo,
    health: &zeroclaw_runtime::health::HealthSnapshot,
    state: &AppState,
) -> ChannelReadiness {
    let mut readiness = ChannelReadiness {
        enabled: if info.enabled {
            ChannelReadinessState::Ready
        } else {
            ChannelReadinessState::Missing
        },
        bound_to_agent: if info.owning_agent.is_some() {
            ChannelReadinessState::Ready
        } else {
            ChannelReadinessState::Missing
        },
        authenticated: ChannelReadinessState::Unknown,
        listening: ChannelReadinessState::Unknown,
        requirements: Vec::new(),
        notes: Vec::new(),
    };

    if readiness.enabled == ChannelReadinessState::Missing {
        readiness
            .requirements
            .push("Enable this channel alias.".to_string());
    }
    if readiness.bound_to_agent == ChannelReadinessState::Missing {
        readiness
            .requirements
            .push("Bind this channel to an enabled agent.".to_string());
    }

    if readiness.enabled == ChannelReadinessState::Ready
        && readiness.bound_to_agent == ChannelReadinessState::Ready
    {
        if info.channel_type == "webhook" {
            apply_webhook_readiness(config, &info.alias, health, state, &mut readiness);
        } else {
            apply_persisted_login_readiness(config, info, &mut readiness);
        }
    }

    readiness
}

/// Fill `readiness.authenticated` from the channel-owned persisted-login
/// probe (`zeroclaw_channels::login_probe`). The probe resolves the same
/// on-disk session signal each QR-pairing channel uses at startup to decide
/// between resuming a session and minting a fresh QR code; nothing is
/// cached and nothing is written. Channel types without a typed QR-pairing
/// key (no probe, or feature not compiled) keep `authenticated: unknown`
/// and the existing "not checked yet" note.
fn apply_persisted_login_readiness(
    config: &zeroclaw_config::schema::Config,
    info: &zeroclaw_config::schema::ChannelAliasInfo,
    readiness: &mut ChannelReadiness,
) {
    use zeroclaw_channels::login_probe::PersistedLogin;

    // Resolve the string key to the typed QR-pairing channel once; all
    // downstream dispatch is on the enum.
    let compiled_key = compiled_readiness_key_for_alias(config, info);
    let Some(channel) = zeroclaw_channels::listing::qr_pairing_channel(compiled_key) else {
        readiness.notes.push(format!(
            "Live readiness is not checked for `{}` channels yet.",
            info.channel_type
        ));
        return;
    };

    match zeroclaw_channels::login_probe::persisted_login(channel, config, &info.alias) {
        PersistedLogin::Present => {
            readiness.authenticated = ChannelReadinessState::Ready;
            readiness.notes.push(format!(
                "Live listener readiness is not checked for `{}` channels yet.",
                info.channel_type
            ));
        }
        PersistedLogin::Absent => {
            readiness.authenticated = ChannelReadinessState::Missing;
            readiness.requirements.push(
                "Pair this channel: no persisted login session was found on disk.".to_string(),
            );
        }
    }
}

fn channel_readiness_summary(readiness: &ChannelReadiness) -> (&'static str, &'static str) {
    if readiness.enabled == ChannelReadinessState::Missing
        || readiness.bound_to_agent == ChannelReadinessState::Missing
    {
        return ("inactive", "degraded");
    }

    if readiness.authenticated == ChannelReadinessState::Missing
        || readiness.listening == ChannelReadinessState::Missing
    {
        return ("error", "down");
    }

    if readiness.authenticated == ChannelReadinessState::Ready
        && readiness.listening == ChannelReadinessState::Ready
    {
        ("active", "healthy")
    } else {
        // At least one probe is Unknown and none reported Missing: not
        // enough signal to call the channel either healthy or down.
        ("unknown", "degraded")
    }
}

fn apply_webhook_readiness(
    config: &zeroclaw_config::schema::Config,
    alias: &str,
    health: &zeroclaw_runtime::health::HealthSnapshot,
    state: &AppState,
    readiness: &mut ChannelReadiness,
) {
    let Some(webhook) = config.channels.webhook.get(alias) else {
        readiness.authenticated = ChannelReadinessState::Missing;
        readiness.listening = ChannelReadinessState::Missing;
        readiness
            .requirements
            .push("Webhook config block is missing.".to_string());
        return;
    };

    if state.pairing.require_pairing() && !state.pairing.is_paired() {
        readiness.authenticated = ChannelReadinessState::Missing;
        readiness
            .requirements
            .push("Pair the gateway before using the webhook endpoint.".to_string());
    } else {
        readiness.authenticated = ChannelReadinessState::Ready;
    }

    let component = format!("channel:webhook.{alias}");
    let component_health = health.components.get(&component);
    let component_status = component_health.map(|component| component.status.as_str());
    let supervised_listener_ok = component_health.is_some_and(component_health_ok_and_fresh);
    let listen_path = normalized_webhook_path(webhook.listen_path.as_deref());

    if supervised_listener_ok {
        readiness.listening = ChannelReadinessState::Ready;
    } else if component_status == Some("error") {
        readiness.listening = ChannelReadinessState::Missing;
        readiness.requirements.push(format!(
            "Resolve the listener error for `webhook.{alias}` before using this channel."
        ));
    } else {
        readiness.listening = ChannelReadinessState::Missing;
        readiness.requirements.push(format!(
            "Start a channel listener for `webhook.{alias}` on port {}{}.",
            webhook.port, listen_path
        ));
    }
}

fn component_health_ok_and_fresh(component: &zeroclaw_runtime::health::ComponentHealth) -> bool {
    if component.status != "ok" {
        return false;
    }

    let Ok(updated_at) = chrono::DateTime::parse_from_rfc3339(&component.updated_at) else {
        return false;
    };
    let age = chrono::Utc::now().signed_duration_since(updated_at.with_timezone(&chrono::Utc));
    age >= chrono::Duration::zero()
        && age <= chrono::Duration::seconds(CHANNEL_LISTENER_HEALTH_MAX_AGE_SECS)
}

fn normalized_webhook_path(path: Option<&str>) -> String {
    let trimmed = path.unwrap_or("/webhook").trim();
    if trimmed.is_empty() {
        "/webhook".to_string()
    } else if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

/// GET /api/health — component health snapshot
pub async fn handle_api_health(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let snapshot = zeroclaw_runtime::health::snapshot();
    Json(serde_json::json!({"health": snapshot})).into_response()
}

// ── Helpers ─────────────────────────────────────────────────────

// ── Session API handlers ─────────────────────────────────────────

/// GET /api/sessions — list gateway sessions
pub async fn handle_api_sessions_list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    if state.session_backend.is_none() {
        return Json(serde_json::json!({
            "sessions": [],
            "message": "Session persistence is disabled"
        }))
        .into_response();
    }

    Json(serde_json::json!({ "sessions": legacy_session_list(&state, true) })).into_response()
}

pub(crate) fn add_session_labels(
    entry: &mut serde_json::Value,
    name: Option<String>,
    title: Option<String>,
    show_titles: bool,
) {
    if let Some(name) = name {
        entry["name"] = serde_json::Value::String(name);
    }
    // Disabling generated titles restores the id label without deleting the title.
    if show_titles && let Some(title) = title.filter(|title| !title.is_empty()) {
        entry["title"] = serde_json::Value::String(title);
    }
}

pub(crate) fn legacy_session_list(
    state: &AppState,
    include_webchat: bool,
) -> Vec<serde_json::Value> {
    let Some(backend) = &state.session_backend else {
        return Vec::new();
    };
    // Include every session that's attributable (agent_alias stamped,
    // or a channel_id that resolves to an owning agent).
    // Pre-migration rows with neither set are skipped as orphans.
    //
    // The WebSocket handshake claims ownership before anything is sent, so a
    // socket that never sends a message (or reconnects right after a clear)
    // leaves a metadata row with no messages. Those claim-only rows are not
    // conversations and are skipped, unless the session has been named or
    // titled, or its first turn is still running and not yet persisted.
    let config = state.config.read().clone();
    let running: std::collections::HashSet<String> = backend
        .list_running_sessions()
        .into_iter()
        .map(|meta| meta.key)
        .collect();
    let all_metadata = backend.list_sessions_with_metadata();
    all_metadata
        .into_iter()
        .filter(|meta| include_webchat || !meta.key.starts_with(GW_SESSION_PREFIX))
        .filter(|meta| meta.agent_alias.is_some() || meta.channel_id.is_some())
        .filter(|meta| !is_claim_only_session(meta) || running.contains(&meta.key))
        .map(|meta| {
            // Resolve owning agent: prefer the stamped alias, otherwise
            // reverse-look-up via channel_id (= `<type>.<alias>`) against
            // each agent's `channels` list.
            let agent_alias = meta.agent_alias.clone().or_else(|| {
                meta.channel_id
                    .as_deref()
                    .and_then(|c| config.agent_for_channel(c))
                    .map(str::to_string)
            });
            // Drop the gw_ prefix for display; channel keys stay as-is so
            // the frontend can show the channel context inline.
            let session_id = meta
                .key
                .strip_prefix("gw_")
                .map(str::to_string)
                .unwrap_or_else(|| meta.key.clone());
            let mut entry = serde_json::json!({
                // Display form: `gw_` stripped for gateway sessions, full
                // composite for channel-driven sessions.
                "session_id": session_id,
                // Full DB key for API operations (delete, messages, abort).
                "session_key": meta.key.clone(),
                "created_at": meta.created_at.to_rfc3339(),
                "last_activity": meta.last_activity.to_rfc3339(),
                "message_count": meta.message_count,
                "agent_alias": agent_alias,
                "channel_id": meta.channel_id,
            });
            add_session_labels(
                &mut entry,
                meta.name,
                meta.title,
                config.gateway.session_titles,
            );
            entry
        })
        .collect()
}

/// A metadata row with no messages, no name and no title: what an ownership
/// claim leaves behind for a session nothing was ever sent to.
fn is_claim_only_session(meta: &zeroclaw_infra::session_backend::SessionMetadata) -> bool {
    let blank = |value: &Option<String>| value.as_deref().is_none_or(|v| v.trim().is_empty());
    meta.message_count == 0 && blank(&meta.name) && blank(&meta.title)
}

/// Resolve a path `{id}` to the persisted session key.
///
/// `GET /api/sessions` advertises both a display `session_id` (`gw_` stripped
/// for gateway sessions) and the full DB `session_key` for API operations.
/// Accept either form so callers that reuse `session_key` do not get a doubled
/// `gw_` prefix (`gw_gw_<id>`).
///
/// Resolution prefers **key existence** over punctuation heuristics (WebSocket
/// clients may pick display ids that contain `_`, e.g. `team_alpha` →
/// `gw_team_alpha`):
/// 1. exact `id` if it already exists as a session key
/// 2. raw `gw_{id}` if it already exists
/// 3. the canonical sanitized gateway key
/// 4. namespace fallback: keep a `gw_`-prefixed id as-is; otherwise use the
///    canonical sanitized gateway key
fn resolve_gateway_session_key(id: &str, exists: impl Fn(&str) -> bool) -> String {
    if exists(id) {
        return id.to_string();
    }
    if !id.starts_with("gw_") {
        let legacy_key = format!("{GW_SESSION_PREFIX}{id}");
        if exists(&legacy_key) {
            return legacy_key;
        }
        return gateway_session_key(id);
    }
    id.to_string()
}

/// Resolve an API session id to a live process-local cancellation key.
///
/// Cancellation registration deliberately keeps the accepted display id raw,
/// because sanitization would make `team.alpha` and `team_alpha` share a
/// token. A full persisted key is checked first so callers can pass the
/// `session_key` returned by `GET /api/sessions`; when the caller passes a
/// display id, the raw gateway prefix is added exactly once. There is no
/// sanitized fallback here: guessing from a lossy key could abort a different
/// live session.
fn resolve_gateway_cancel_key(id: &str, exists: impl Fn(&str) -> bool) -> Option<String> {
    if exists(id) {
        return Some(id.to_string());
    }

    let display_key = gateway_cancel_key(id);
    exists(&display_key).then_some(display_key)
}

/// Display session id used by WebSocket `?session_id=` / event filters.
fn gateway_display_session_id(session_key: &str) -> &str {
    session_key.strip_prefix("gw_").unwrap_or(session_key)
}

/// GET /api/sessions/{id}/messages — load persisted gateway WebSocket chat transcript
pub async fn handle_api_session_messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let Some(ref backend) = state.session_backend else {
        return Json(serde_json::json!({
            "session_id": id,
            "messages": [],
            "session_persistence": false,
        }))
        .into_response();
    };

    let session_key = resolve_gateway_session_key(&id, |key| backend.session_exists(key));
    let msgs = backend.load_with_timestamps(&session_key);
    let messages: Vec<serde_json::Value> = msgs
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "role": m.message.role,
                "content": m.message.content,
                "created_at": m.created_at.map(|dt| dt.to_rfc3339()),
            })
        })
        .collect();

    Json(serde_json::json!({
        "session_id": id,
        "messages": messages,
        "session_persistence": true,
    }))
    .into_response()
}

/// POST /api/sessions/{id}/messages — push a visible notification into a gateway session
pub async fn handle_api_session_message_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<SessionMessagePostBody>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    if body.content.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "content is required"})),
        )
            .into_response();
    }

    let Some(ref backend) = state.session_backend else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "Session persistence is disabled"})),
        )
            .into_response();
    };

    let raw_gateway = format!("{GW_SESSION_PREFIX}{id}");
    let normalized_gateway = gateway_session_key(&id);
    let keys: &[&str] = if id.starts_with(GW_SESSION_PREFIX) {
        &[&id]
    } else {
        &[&id, &raw_gateway, &normalized_gateway]
    };
    let admission = match std::sync::Arc::clone(backend).admit_existing_append(
        keys,
        zeroclaw_infra::session_backend::AppendKeyLookup::Addressed,
    ) {
        Ok(Some(admission)) => admission,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Session not found"})),
            )
                .into_response();
        }
        Err(error) => return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to admit session message: {error}")})),
        )
            .into_response(),
    };
    let session_key = admission.key();

    let (expected_generation, _session_lifecycle_lease) =
        state.session_queue.capture_generation(session_key).await;
    let _session_guard = match state.session_queue.acquire(session_key).await {
        Ok(guard) => guard,
        Err(crate::session_queue::SessionQueueError::QueueFull { .. }) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({"error": "Session queue is full"})),
            )
                .into_response();
        }
        Err(crate::session_queue::SessionQueueError::Timeout { .. }) => {
            return (
                StatusCode::REQUEST_TIMEOUT,
                Json(serde_json::json!({"error": "Timed out waiting for session queue"})),
            )
                .into_response();
        }
    };

    if state.session_queue.lifecycle_generation(session_key).await != expected_generation {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Session not found"})),
        )
            .into_response();
    }

    let message = zeroclaw_providers::ChatMessage::assistant(&body.content);
    if let Err(e) = admission.append(&message, &|_| Ok(Box::new(())), false, &mut || {}) {
        if e.kind() == std::io::ErrorKind::NotFound {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Session not found"})),
            )
                .into_response();
        }
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to append session message: {e}")})),
        )
            .into_response();
    }
    state.session_queue.advance_generation(session_key);

    // Match WS `?session_id=` / `event_matches_session` (display id), not the
    // path string — callers that pass the full `session_key` must still notify
    // the connected WebSocket.
    let display_session_id = gateway_display_session_id(session_key);
    let event = serde_json::json!({
        "type": "message",
        "session_id": display_session_id,
        "role": "assistant",
        "content": body.content.clone(),
        "source": "api",
        "timestamp": chrono::Utc::now().to_rfc3339(),
    });
    let _ = state.event_tx.send(event);

    Json(serde_json::json!({
        "status": "ok",
        "session_id": display_session_id,
        "message": {
            "role": "assistant",
            "content": message.content,
        },
        "session_persistence": true,
    }))
    .into_response()
}

#[cfg(test)]
type DeleteCommitTestPause = (
    String,
    std::sync::Arc<tokio::sync::Notify>,
    std::sync::Arc<tokio::sync::Notify>,
);

#[cfg(test)]
static DELETE_COMMIT_TEST_PAUSE: std::sync::Mutex<Option<DeleteCommitTestPause>> =
    std::sync::Mutex::new(None);

/// DELETE /api/sessions/{id} — delete a gateway session
pub async fn handle_api_session_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let Some(backend) = state.session_backend.clone() else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Session persistence is disabled"})),
        )
            .into_response();
    };

    // The Dashboard passes the exact storage key from its session list.
    // Keep a prefixed key literal even when its row has already disappeared.
    let admission_id = id.clone();
    let authorize = |_: &[zeroclaw_infra::session_backend::SessionDeletionCandidate]| -> std::io::Result<
        Box<dyn zeroclaw_infra::session_backend::SessionEffectGuard>,
    > { Ok(Box::new(())) };
    let admission = match tokio::task::spawn_blocking(move || {
        if admission_id.starts_with(GW_SESSION_PREFIX) {
            return backend.admit_session_deletion(&[&admission_id], &authorize);
        }
        let gateway_raw = format!("gw_{admission_id}");
        let gateway_normalized = gateway_session_key(&admission_id);
        let candidates = [
            admission_id.as_str(),
            gateway_raw.as_str(),
            gateway_normalized.as_str(),
        ];
        backend.admit_session_deletion(&candidates, &authorize)
    })
    .await
    {
        Ok(Ok(admission)) => admission,
        Ok(Err(_)) => return (
            StatusCode::CONFLICT,
            Json(
                serde_json::json!({"error": "Session deletion target is ambiguous or unavailable"}),
            ),
        )
            .into_response(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let Some(session_key) = admission.selected_key().map(str::to_owned) else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Session not found"})),
        )
            .into_response();
    };
    // This route can fence gateway queues only. A raw non-gateway row may
    // belong to a channel or RPC lifecycle whose owner is not established here.
    if !session_key.starts_with("gw_") {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "Session lifecycle identity cannot be established"})),
        )
            .into_response();
    }
    if !admission.queue_identity_is_exact() {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({"error": "Gateway session lifecycle identity is ambiguous"})),
        )
            .into_response();
    }
    let (expected_generation, _session_lifecycle_lease) =
        state.session_queue.capture_generation(&session_key).await;

    // Do not remove the token before finalization: the active turn owns that
    // registration and will clean it up. Cancellation is bound to the queue
    // incarnation captured above, so a stale DELETE cannot affect a same-ID
    // successor that has registered its own token.
    let request_cancelled = tokio_util::sync::CancellationToken::new();
    let _request_guard = request_cancelled.clone().drop_guard();
    let cancellation_request = request_cancelled.clone();
    let cancellation_key = session_key.clone();
    let cancellation_state = state.clone();
    let (admission, deletion_cancellation) = match tokio::task::spawn_blocking(move || {
        let mut deletion_cancellation = None;
        admission.with_current(&authorize, &mut || {
            if cancellation_request.is_cancelled() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "session deletion request cancelled",
                ));
            }
            deletion_cancellation = Some(signal_gateway_deletion_at_generation(
                &cancellation_state,
                &cancellation_key,
                expected_generation,
            ));
            Ok(())
        })?;
        Ok::<_, std::io::Error>((
            admission,
            deletion_cancellation.expect("validated callback supplies a cancellation guard"),
        ))
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            return (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": "Session deletion target changed"})),
            )
                .into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if deletion_cancellation.cancelled_active_turn {
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(
                ::serde_json::json!({
                    "session_key": session_key,
                })
            ),
            "cancelled in-flight turn for deleted session"
        );
    }

    // Wait for the cancelled turn's finalization path before deleting durable
    // state. Reconnecting sockets' history refreshes use the same permit, so
    // neither a turn nor a refresh can straddle the deletion.
    let _session_guard = match state.session_queue.acquire(&session_key).await {
        Ok(guard) => guard,
        Err(crate::session_queue::SessionQueueError::QueueFull { .. }) => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(serde_json::json!({"error": "Session queue is full"})),
            )
                .into_response();
        }
        Err(crate::session_queue::SessionQueueError::Timeout { .. }) => {
            return (
                StatusCode::REQUEST_TIMEOUT,
                Json(serde_json::json!({"error": "Timed out waiting for session queue"})),
            )
                .into_response();
        }
    };

    // Once storage commits, both fences must be published even if the HTTP
    // request times out or disconnects. Move the permit and deletion latch
    // into the settling task; cancellation before commit still stops it.
    let queue = state.session_queue.clone();
    let settlement = zeroclaw_spawn::spawn!(async move {
        let _guards = (
            _session_guard,
            _session_lifecycle_lease,
            deletion_cancellation,
        );
        if queue.lifecycle_generation(&session_key).await != expected_generation {
            return (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Session not found"})),
            )
                .into_response();
        }
        if request_cancelled.is_cancelled() {
            return StatusCode::REQUEST_TIMEOUT.into_response();
        }
        let deletion = tokio::task::spawn_blocking(move || {
            admission.delete(&|current| {
                if request_cancelled.is_cancelled() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "session deletion request cancelled",
                    ));
                }
                authorize(current)
            })
        })
        .await;
        let Ok(deletion) = deletion else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        match deletion {
            Ok(true) => {
                #[cfg(test)]
                {
                    let pause = {
                        let mut slot = DELETE_COMMIT_TEST_PAUSE.lock().unwrap();
                        if slot.as_ref().is_some_and(|(key, _, _)| key == &session_key) {
                            slot.take()
                        } else {
                            None
                        }
                    };
                    if let Some((_, arrived, release)) = pause {
                        arrived.notify_one();
                        release.notified().await;
                    }
                }
                // Invalidate every already-connected holder only after durable
                // deletion succeeds. A successor that later reuses this ID gets
                // the new incarnation.
                queue.invalidate(&session_key).await;
                // A connection still holding the deleted conversation must not
                // mistake a recreation under the same key for its own history.
                queue.advance_generation(&session_key);
                Json(serde_json::json!({"deleted": true, "session_id": id})).into_response()
            }
            Ok(false) => (
                StatusCode::NOT_FOUND,
                Json(serde_json::json!({"error": "Session not found"})),
            )
                .into_response(),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                StatusCode::REQUEST_TIMEOUT.into_response()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (
                StatusCode::CONFLICT,
                Json(serde_json::json!({"error": "Session deletion target changed"})),
            )
                .into_response(),
            Err(e) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": format!("Failed to delete session: {e}")})),
            )
                .into_response(),
        }
    });
    settlement
        .await
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Signal deletion through the shared gateway lifecycle authority.
pub(crate) fn signal_gateway_deletion_at_generation(
    state: &AppState,
    session_key: &str,
    expected_generation: u64,
) -> zeroclaw_infra::gateway_session::GatewayDeletionCancellation {
    zeroclaw_infra::gateway_session::signal_deletion_at_generation(
        &state.cancel_tokens,
        session_key,
        expected_generation,
    )
}

/// PUT /api/sessions/{id} — rename a gateway session
pub async fn handle_api_session_rename(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let Some(ref backend) = state.session_backend else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Session persistence is disabled"})),
        )
            .into_response();
    };

    let name = body["name"].as_str().unwrap_or("").trim();
    if name.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "name is required"})),
        )
            .into_response();
    }

    let session_key = resolve_gateway_session_key(&id, |key| backend.session_exists(key));

    // Verify the session exists before renaming
    if !backend.session_exists(&session_key) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Session not found"})),
        )
            .into_response();
    }

    match backend.set_session_name(&session_key, name) {
        Ok(()) => Json(serde_json::json!({"session_id": id, "name": name})).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to rename session: {e}")})),
        )
            .into_response(),
    }
}

// Config owns the current aliases; deletion cannot retire an alias with active
// work. Lifecycle leases own activity, independent of transport or persistence.
pub(crate) fn runtime_work_is_busy(state: &AppState) -> bool {
    use zeroclaw_runtime::live_config_authority::AgentDeleteBlocker;
    state.config.read().agents.keys().any(|alias| {
        state.agent_lifecycle.active_turn_count(alias) > 0
            || matches!(
                state.agent_lifecycle.delete_blocker(alias),
                Some(
                    AgentDeleteBlocker::Reservations { .. }
                        | AgentDeleteBlocker::Deleting { .. }
                        | AgentDeleteBlocker::GenerationClosing
                )
            )
    })
}

/// GET /api/config/activity — scoped configuration clients can observe live
/// runtime work without borrowing the pairing-only sessions endpoint.
pub async fn handle_config_activity(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({"busy": runtime_work_is_busy(&state)}))
}

/// Request projection; activity comes from the live admission coordinator,
/// never from persisted session metadata.
#[derive(Default, Deserialize)]
pub struct RunningSessionsQuery {
    #[serde(default)]
    pub activity_only: bool,
}

/// GET /api/sessions/running — optionally probe activity without reading history.
pub async fn handle_api_sessions_running(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RunningSessionsQuery>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    if query.activity_only {
        return Json(serde_json::json!({"busy": runtime_work_is_busy(&state)})).into_response();
    }
    let Some(ref backend) = state.session_backend else {
        return Json(serde_json::json!({
            "busy": runtime_work_is_busy(&state),
            "sessions": [],
            "message": "Session persistence is disabled"
        }))
        .into_response();
    };

    let running = backend.list_running_sessions();
    let sessions: Vec<serde_json::Value> = running
        .into_iter()
        .filter_map(|meta| {
            let session_id = meta.key.strip_prefix("gw_")?;
            Some(serde_json::json!({
                "session_id": session_id,
                "created_at": meta.created_at.to_rfc3339(),
                "last_activity": meta.last_activity.to_rfc3339(),
                "message_count": meta.message_count,
            }))
        })
        .collect();

    Json(serde_json::json!({ "busy": runtime_work_is_busy(&state), "sessions": sessions }))
        .into_response()
}

/// GET /api/sessions/{id}/state — get session state
pub async fn handle_api_session_state(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    let Some(ref backend) = state.session_backend else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Session persistence is disabled"})),
        )
            .into_response();
    };

    let session_key = resolve_gateway_session_key(&id, |key| backend.session_exists(key));
    match backend.get_session_state(&session_key) {
        Ok(Some(ss)) => {
            let mut resp = serde_json::json!({
                "session_id": id,
                "state": ss.state,
            });
            if let Some(turn_id) = ss.turn_id {
                resp["turn_id"] = serde_json::Value::String(turn_id);
            }
            if let Some(started) = ss.turn_started_at {
                resp["turn_started_at"] = serde_json::Value::String(started.to_rfc3339());
            }
            Json(resp).into_response()
        }
        Ok(None) => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "Session not found"})),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": format!("Failed to get session state: {e}")})),
        )
            .into_response(),
    }
}

// ── Session abort endpoint ────────────────────────────────────────

pub async fn handle_api_session_abort(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    if let Err(e) = require_auth(&state, &headers) {
        return e.into_response();
    }

    // Resolve + look up under one lock so display ids and full session keys
    // both address the raw, collision-safe cancellation key.
    let (cancel_key, token) = {
        let tokens = state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock poisoned");
        let cancel_key = resolve_gateway_cancel_key(&id, |key| tokens.contains_key(key));
        let token = cancel_key.as_deref().and_then(|key| {
            tokens
                .get(key)
                .map(|entry| std::sync::Arc::clone(&entry.token))
        });
        (cancel_key, token)
    };

    if let (Some(cancel_key), Some(token)) = (cancel_key, token) {
        token.cancel();
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_attrs(::serde_json::json!({"cancel_key": cancel_key})),
            "session abort requested"
        );
        Json(serde_json::json!({ "status": "aborted" })).into_response()
    } else if settle_stale_running_state(&state, &id) {
        Json(serde_json::json!({ "status": "aborted" })).into_response()
    } else {
        Json(serde_json::json!({ "status": "no_active_response" })).into_response()
    }
}

/// Clear a stored `running` row that no registered turn owns, so a Stop request
/// can end a session whose terminal state write was lost.
///
/// DELETE holds storage while signalling the registry, so never hold the
/// registry lock across a backend call. Admission registers before publishing
/// `running`: check the registry after reading the row, then settle only the
/// observed turn id so a later admission cannot lose its state.
///
/// Only a `gw_` transcript row is a gateway row. The provider treats `gw_x`,
/// `rpc_x` and `x` as one durable session, so the absence of a gateway cancel
/// token says nothing about an RPC-owned turn: those rows are left alone.
fn settle_stale_running_state(state: &AppState, id: &str) -> bool {
    let Some(ref backend) = state.session_backend else {
        return false;
    };
    let session_key = resolve_gateway_session_key(id, |key| backend.session_exists(key));
    if !session_key.starts_with(GW_SESSION_PREFIX) {
        return false;
    }
    let observed_turn_id = match backend.get_session_state(&session_key) {
        Ok(Some(ref stored)) if stored.state == "running" => stored.turn_id.clone(),
        _ => return false,
    };
    if state
        .cancel_tokens
        .lock()
        .expect("cancel_tokens lock poisoned")
        .contains_key(&session_key)
    {
        return false;
    }
    match backend.settle_stale_session_state(&session_key, observed_turn_id.as_deref()) {
        Ok(StaleSettlement::Settled) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                    .with_attrs(::serde_json::json!({
                        "session_key": session_key,
                        "turn_id": observed_turn_id,
                    })),
                "session abort settled a stale running state"
            );
            true
        }
        Ok(StaleSettlement::Superseded) => false,
        Ok(StaleSettlement::Unsupported) => false,
        Err(error) => {
            // A failed settlement leaves the row to the next attempt; the
            // failure is logged rather than reported as a successful abort.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "session_key": session_key,
                        "turn_id": observed_turn_id,
                        "error": error.to_string(),
                    })),
                "session abort could not settle a stale running state"
            );
            false
        }
    }
}

// ── Claude Code hook endpoint ────────────────────────────────────

#[cfg(feature = "tool-claude-code-runner")]
pub async fn handle_claude_code_hook(
    State(state): State<AppState>,
    Json(payload): Json<zeroclaw_tools::claude_code_runner::ClaudeCodeHookEvent>,
) -> impl IntoResponse {
    // Do not require bearer-token auth: Claude Code subprocesses cannot easily
    // obtain a pairing token, and the hook carries a session_id that ties it
    // back to a session we spawned.
    let _ = &state; // retained for future Slack update wiring

    ::zeroclaw_log::record!(INFO, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_attrs(::serde_json::json!({"session_id": payload.session_id, "event_type": payload.event_type, "tool_name": payload.tool_name, "summary": payload.summary})), "Claude Code hook event received");

    Json(serde_json::json!({ "ok": true }))
}

// Shared test helper: `api_config` tests reuse this AppState builder for the
// agent rename/delete cascade handlers/coverage).

#[cfg(test)]
pub(crate) use tests::test_state;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{AppState, GatewayRateLimiter, IdempotencyStore, nodes};
    use async_trait::async_trait;
    use axum::response::IntoResponse;
    use http_body_util::BodyExt;
    // Gated on every channel feature whose `AppState` fields below are built
    // with `HashMap::new()`, not just `channel-linq`. With only one of the
    // others enabled the import vanished while its uses remained, so
    // `--features channel-nextcloud` alone failed to compile. `--all-features`
    // hid it, because `channel-linq` was always along for the ride.
    #[cfg(any(
        feature = "channel-linq",
        feature = "channel-sendblue",
        feature = "channel-nextcloud",
        feature = "channel-whatsapp-cloud"
    ))]
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use zeroclaw_infra::session_backend::SessionBackend;
    use zeroclaw_infra::session_sqlite::SqliteSessionBackend;
    use zeroclaw_infra::session_store::SessionStore;
    use zeroclaw_memory::{Memory, MemoryCategory, MemoryEntry};
    use zeroclaw_providers::ModelProvider;
    use zeroclaw_runtime::security::pairing::PairingGuard;

    #[test]
    fn openrouter_credits_require_an_enabled_agent_and_both_keys() {
        let mut config = Config::default();
        let provider = zeroclaw_config::schema::OpenRouterModelProviderConfig {
            base: zeroclaw_config::schema::ModelProviderConfig {
                api_key: Some("inference-key".into()),
                ..Default::default()
            },
            management_api_key: Some("management-key".into()),
            credit_balance_enabled: true,
        };
        config
            .providers
            .models
            .openrouter
            .insert("primary".into(), provider);

        let agent = zeroclaw_config::schema::AliasedAgentConfig {
            model_provider: "openrouter.primary".into(),
            ..Default::default()
        };
        config.agents.insert("assistant".into(), agent);

        assert_eq!(
            active_openrouter_management_key(&config),
            Some(("primary".into(), "management-key".into()))
        );

        config
            .providers
            .models
            .openrouter
            .get_mut("primary")
            .unwrap()
            .credit_balance_enabled = false;
        assert!(active_openrouter_management_key(&config).is_none());
        // Disabling reporting retains both credentials and inference routing.
        let provider = config
            .providers
            .models
            .openrouter
            .get_mut("primary")
            .unwrap();
        assert_eq!(provider.base.api_key.as_deref(), Some("inference-key"));
        assert_eq!(
            provider.management_api_key.as_deref(),
            Some("management-key")
        );
        provider.credit_balance_enabled = true;
        assert!(active_openrouter_management_key(&config).is_some());

        config.agents.get_mut("assistant").unwrap().enabled = false;
        assert!(active_openrouter_management_key(&config).is_none());
    }

    #[test]
    fn openrouter_credits_ignore_orphaned_or_incomplete_provider_entries() {
        let mut config = Config::default();
        let provider = zeroclaw_config::schema::OpenRouterModelProviderConfig {
            management_api_key: Some("management-key".into()),
            credit_balance_enabled: true,
            ..Default::default()
        };
        config
            .providers
            .models
            .openrouter
            .insert("primary".into(), provider);

        let agent = zeroclaw_config::schema::AliasedAgentConfig {
            model_provider: "openrouter.primary".into(),
            ..Default::default()
        };
        config.agents.insert("assistant".into(), agent);

        assert!(active_openrouter_management_key(&config).is_none());
    }

    #[tokio::test]
    async fn openrouter_credits_client_uses_the_selected_service_proxy() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = zeroclaw_config::schema::ProxyConfig {
            enabled: true,
            scope: zeroclaw_config::schema::ProxyScope::Services,
            services: vec!["model_provider.openrouter".into()],
            all_proxy: Some(format!("http://{}", listener.local_addr().unwrap())),
            ..Default::default()
        };
        let server = ::zeroclaw_spawn::spawn!(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let size = stream.read(&mut request).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8_lossy(&request[..size]).into_owned()
        });
        let client = openrouter_credits_client(&proxy).unwrap();
        assert!(
            client
                .get("https://balance-test.invalid/credits")
                .send()
                .await
                .is_err()
        );
        let request = tokio::time::timeout(Duration::from_secs(6), server)
            .await
            .unwrap()
            .unwrap();
        assert!(request.starts_with("CONNECT balance-test.invalid:443"));
    }

    #[test]
    fn openrouter_credits_return_the_selected_alias_with_its_key() {
        let mut config = Config::default();
        for (agent_alias, provider_alias) in [("a-agent", "first"), ("b-agent", "second")] {
            config.providers.models.openrouter.insert(
                provider_alias.into(),
                zeroclaw_config::schema::OpenRouterModelProviderConfig {
                    base: zeroclaw_config::schema::ModelProviderConfig {
                        api_key: Some("inference-fixture".into()),
                        ..Default::default()
                    },
                    management_api_key: Some(format!("key-{provider_alias}")),
                    credit_balance_enabled: true,
                },
            );
            config.agents.insert(
                agent_alias.into(),
                zeroclaw_config::schema::AliasedAgentConfig {
                    model_provider: format!("openrouter.{provider_alias}").into(),
                    ..Default::default()
                },
            );
        }
        assert_eq!(
            active_openrouter_management_key(&config),
            Some(("first".into(), "key-first".into()))
        );
        config.agents.get_mut("a-agent").unwrap().enabled = false;
        assert_eq!(
            active_openrouter_management_key(&config),
            Some(("second".into(), "key-second".into()))
        );
    }

    fn openrouter_credits_config() -> Config {
        let mut config = Config::default();
        config.providers.models.openrouter.insert(
            "primary".into(),
            zeroclaw_config::schema::OpenRouterModelProviderConfig {
                base: zeroclaw_config::schema::ModelProviderConfig {
                    api_key: Some("inference-fixture".into()),
                    ..Default::default()
                },
                management_api_key: Some("management-fixture".into()),
                credit_balance_enabled: true,
            },
        );
        config.agents.insert(
            "assistant".into(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "openrouter.primary".into(),
                ..Default::default()
            },
        );
        config
    }

    async fn request_openrouter_credits(
        config: Config,
        url: String,
        token: Option<&str>,
    ) -> axum::response::Response {
        use tower::ServiceExt;
        let mut state = test_state(config);
        state.pairing = Arc::new(PairingGuard::new(
            true,
            &["gateway-fixture".to_string()],
            zeroclaw_config::pairing::PairingCodePolicy::default(),
        ));
        let app = axum::Router::new()
            .route(
                "/api/openrouter/credits",
                axum::routing::get(handle_api_openrouter_credits),
            )
            .with_state(state);
        let mut request = axum::http::Request::builder().uri("/api/openrouter/credits");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        OPENROUTER_CREDITS_TEST_URL
            .scope(
                url,
                app.oneshot(request.body(axum::body::Body::empty()).expect("request")),
            )
            .await
            .expect("HTTP response")
    }

    fn credits_payload() -> serde_json::Value {
        serde_json::json!({"data":{"total_credits":40.0,"total_usage":7.5}})
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_requires_valid_bearer_before_upstream_access() {
        let server = wiremock::MockServer::start().await;
        for token in [None, Some("wrong-token")] {
            let response = request_openrouter_credits(
                openrouter_credits_config(),
                format!("{}/credits", server.uri()),
                token,
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        assert!(
            server
                .received_requests()
                .await
                .expect("requests")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_maps_success_and_keeps_credentials_private() {
        use wiremock::{
            Mock, ResponseTemplate,
            matchers::{header as match_header, method, path},
        };
        let server = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/credits"))
            .and(match_header("authorization", "Bearer management-fixture"))
            .respond_with(ResponseTemplate::new(200).set_body_json(credits_payload()))
            .expect(1)
            .mount(&server)
            .await;
        let response = request_openrouter_credits(
            openrouter_credits_config(),
            format!("{}/credits", server.uri()),
            Some("gateway-fixture"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response_json(response).await,
            serde_json::json!({
                "provider_alias":"primary","total_credits":40.0,"total_usage":7.5,"remaining_credits":32.5
            })
        );
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_without_keys_is_empty_and_does_not_call_upstream() {
        let server = wiremock::MockServer::start().await;
        let response = request_openrouter_credits(
            Config::default(),
            format!("{}/credits", server.uri()),
            Some("gateway-fixture"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            response
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .is_empty()
        );
        assert!(
            server
                .received_requests()
                .await
                .expect("requests")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_hides_upstream_http_failures() {
        use wiremock::{Mock, ResponseTemplate, matchers::method};
        for status in [401, 429, 500] {
            let server = wiremock::MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_string("upstream detail must not cross the API boundary"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let response = request_openrouter_credits(
                openrouter_credits_config(),
                format!("{}/credits", server.uri()),
                Some("gateway-fixture"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert!(
                response
                    .into_body()
                    .collect()
                    .await
                    .expect("body")
                    .to_bytes()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_hides_invalid_upstream_json() {
        use wiremock::{Mock, ResponseTemplate, matchers::method};
        for body in [
            "not-json",
            r#"{"data":{"total_credits":"invalid","total_usage":0}}"#,
            r#"{"other":1}"#,
        ] {
            let server = wiremock::MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
                .expect(1)
                .mount(&server)
                .await;
            let response = request_openrouter_credits(
                openrouter_credits_config(),
                format!("{}/credits", server.uri()),
                Some("gateway-fixture"),
            )
            .await;
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            assert!(
                response
                    .into_body()
                    .collect()
                    .await
                    .expect("body")
                    .to_bytes()
                    .is_empty()
            );
        }
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_hides_transport_errors() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("loopback port");
        let address = listener.local_addr().expect("address");
        drop(listener);
        let response = request_openrouter_credits(
            openrouter_credits_config(),
            format!("http://{address}/credits"),
            Some("gateway-fixture"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_uses_service_scoped_http_proxy() {
        use wiremock::{
            Mock, ResponseTemplate,
            matchers::{method, path},
        };
        let proxy = wiremock::MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/credits"))
            .respond_with(ResponseTemplate::new(200).set_body_json(credits_payload()))
            .expect(1)
            .mount(&proxy)
            .await;
        let mut config = openrouter_credits_config();
        config.proxy = zeroclaw_config::schema::ProxyConfig {
            enabled: true,
            http_proxy: Some(proxy.uri()),
            scope: zeroclaw_config::schema::ProxyScope::Services,
            services: vec!["model_provider.openrouter".into()],
            ..Default::default()
        };
        let response = request_openrouter_credits(
            config,
            "http://openrouter.invalid/api/v1/credits".into(),
            Some("gateway-fixture"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_json(response).await["remaining_credits"], 32.5);
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_uses_https_proxy_without_direct_fallback() {
        use wiremock::{Mock, ResponseTemplate, matchers::method};
        let proxy = wiremock::MockServer::start().await;
        Mock::given(method("CONNECT"))
            .respond_with(ResponseTemplate::new(502))
            .expect(1)
            .mount(&proxy)
            .await;
        let mut config = openrouter_credits_config();
        config.proxy = zeroclaw_config::schema::ProxyConfig {
            enabled: true,
            https_proxy: Some(proxy.uri()),
            ..Default::default()
        };
        let response = request_openrouter_credits(
            config,
            "https://openrouter.invalid/api/v1/credits".into(),
            Some("gateway-fixture"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            response
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn openrouter_credits_endpoint_invalid_proxy_never_falls_back_to_direct() {
        let upstream = wiremock::MockServer::start().await;
        let mut config = openrouter_credits_config();
        config.proxy = zeroclaw_config::schema::ProxyConfig {
            enabled: true,
            all_proxy: Some("http://[invalid".into()),
            ..Default::default()
        };
        let response = request_openrouter_credits(
            config,
            format!("{}/credits", upstream.uri()),
            Some("gateway-fixture"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            upstream
                .received_requests()
                .await
                .expect("requests")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn openrouter_credits_http_disabled_returns_no_content_without_upstream() {
        let upstream = wiremock::MockServer::start().await;
        let mut config = openrouter_credits_config();
        config
            .providers
            .models
            .openrouter
            .get_mut("primary")
            .unwrap()
            .credit_balance_enabled = false;
        let response =
            request_openrouter_credits(config, upstream.uri(), Some("gateway-fixture")).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(upstream.received_requests().await.unwrap().is_empty());
    }

    #[derive(Default)]
    struct MockMemory {
        entries: Vec<MemoryEntry>,
    }

    #[async_trait]
    impl Memory for MockMemory {
        fn name(&self) -> &str {
            "mock"
        }

        async fn store(
            &self,
            _key: &str,
            _content: &str,
            _category: MemoryCategory,
            _session_id: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn recall(
            &self,
            _query: &str,
            _limit: usize,
            _session_id: Option<&str>,
            _since: Option<&str>,
            _until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            Ok(self.entries.clone())
        }

        async fn get(&self, _key: &str) -> anyhow::Result<Option<MemoryEntry>> {
            Ok(None)
        }

        async fn list(
            &self,
            _category: Option<&MemoryCategory>,
            _session_id: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            Ok(self.entries.clone())
        }

        async fn forget(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(false)
        }

        async fn forget_for_agent(&self, _key: &str, _agent_id: &str) -> anyhow::Result<bool> {
            Ok(false)
        }

        async fn count(&self) -> anyhow::Result<usize> {
            Ok(self.entries.len())
        }

        async fn health_check(&self) -> bool {
            true
        }

        async fn store_with_agent(
            &self,
            _key: &str,
            _content: &str,
            _category: MemoryCategory,
            _session_id: Option<&str>,
            _namespace: Option<&str>,
            _importance: Option<f64>,
            _agent_id: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn recall_for_agents(
            &self,
            _allowed_agent_ids: &[&str],
            _query: &str,
            _limit: usize,
            _session_id: Option<&str>,
            _since: Option<&str>,
            _until: Option<&str>,
        ) -> anyhow::Result<Vec<MemoryEntry>> {
            Ok(Vec::new())
        }

        async fn purge_agent(&self, _agent_alias: &str) -> anyhow::Result<usize> {
            Ok(0)
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for MockMemory {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Memory(
                ::zeroclaw_api::attribution::MemoryKind::InMemory,
            )
        }
        fn alias(&self) -> &str {
            "MockMemory"
        }
    }

    struct MockModelProvider;

    #[async_trait]
    impl ModelProvider for MockModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for MockModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "MockModelProvider"
        }
    }

    /// Wire a minimal agent + model_provider + risk_profile into a test config
    /// so cron-add API tests have an `agent` reference to bind to.
    fn with_test_agent(
        mut config: zeroclaw_config::schema::Config,
    ) -> zeroclaw_config::schema::Config {
        config.providers.models.openrouter.insert(
            "default".to_string(),
            zeroclaw_config::schema::OpenRouterModelProviderConfig::default(),
        );
        config.risk_profiles.insert(
            "test-profile".to_string(),
            zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        config.agents.insert(
            "test-agent".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                model_provider: "openrouter.default".into(),
                risk_profile: "test-profile".into(),
                ..Default::default()
            },
        );
        config
    }

    pub(crate) fn test_state(config: zeroclaw_config::schema::Config) -> AppState {
        let state_authority = zeroclaw_runtime::LiveConfigAuthority::new(config);
        AppState {
            config: state_authority.live_handle(),
            config_authority: state_authority.clone(),
            agent_lifecycle: state_authority.agent_lifecycle(),
            acp_lifecycle: Arc::new(
                zeroclaw_channels::orchestrator::acp_server::AcpLifecycleDomain::default(),
            ),
            model_provider: Arc::new(MockModelProvider),
            model: "test-model".into(),
            temperature: None,
            mem: Arc::new(MockMemory::default()),
            memory_strategy: Arc::new(
                zeroclaw_runtime::agent::memory_strategy::DefaultMemoryStrategy::with_config(
                    Arc::new(MockMemory::default()),
                    zeroclaw_config::schema::MemoryConfig::default(),
                    std::path::PathBuf::new(),
                ),
            ),
            auto_save: false,
            pairing: Arc::new(PairingGuard::new(
                false,
                &[],
                zeroclaw_config::pairing::PairingCodePolicy::default(),
            )),
            trust_forwarded_headers: false,
            rate_limiter: Arc::new(GatewayRateLimiter::new(100, 100, 100)),
            auth_limiter: Arc::new(crate::auth_rate_limit::AuthRateLimiter::new()),
            idempotency_store: Arc::new(IdempotencyStore::new(Duration::from_secs(300), 1000)),
            #[cfg(feature = "channel-whatsapp-cloud")]
            whatsapp: HashMap::new(),
            #[cfg(feature = "channel-whatsapp-cloud")]
            whatsapp_app_secret: HashMap::new(),
            #[cfg(feature = "channel-linq")]
            linq: HashMap::new(),
            #[cfg(feature = "channel-linq")]
            linq_signing_secrets: HashMap::new(),
            #[cfg(feature = "channel-sendblue")]
            sendblue: HashMap::new(),
            #[cfg(feature = "channel-sendblue")]
            sendblue_signing_secrets: HashMap::new(),
            #[cfg(feature = "channel-nextcloud")]
            nextcloud_talk: HashMap::new(),
            #[cfg(feature = "channel-nextcloud")]
            nextcloud_talk_webhook_secret: HashMap::new(),
            #[cfg(feature = "channel-email")]
            gmail_push: None,
            observer: Arc::new(zeroclaw_runtime::observability::NoopObserver),
            tools_registry: Arc::new(Vec::new()),
            tools_registry_by_agent: Arc::new(std::collections::HashMap::new()),
            cost_tracker: None,
            event_tx: tokio::sync::broadcast::channel(16).0,
            event_buffer: Arc::new(crate::sse::EventBuffer::new(16)),
            shutdown_tx: tokio::sync::watch::channel(false).0,
            node_registry: Arc::new(nodes::NodeRegistry::new(16)),
            mdns_peer_registry: nodes::mdns::MdnsPeerRegistry::default(),
            session_backend: None,
            session_queue: Arc::new(crate::session_queue::SessionActorQueue::new(8, 30, 600)),
            device_registry: None,
            path_prefix: String::new(),
            web_dist_dir: None,
            canvas_store: zeroclaw_runtime::tools::CanvasStore::new(),
            cancel_tokens: Arc::new(std::sync::Mutex::new(
                crate::GatewayCancellationRegistry::default(),
            )),
            pending_reload: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tui_registry: None,
            reload_tx: None,
            sop_engine: None,
            sop_audit: None,
            sop_driver_handles: None,
            #[cfg(feature = "webauthn")]
            webauthn: None,
        }
    }

    fn test_state_with_memory(
        config: zeroclaw_config::schema::Config,
        entries: Vec<MemoryEntry>,
    ) -> AppState {
        AppState {
            mem: Arc::new(MockMemory { entries }),
            ..test_state(config)
        }
    }

    async fn response_json(response: axum::response::Response) -> serde_json::Value {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        serde_json::from_slice(&body).expect("valid json response")
    }

    async fn cost_response(state: AppState) -> serde_json::Value {
        let response = handle_api_cost(
            State(state),
            HeaderMap::new(),
            Query(CostQuery {
                agent: None,
                from: None,
                to: None,
                conversation: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        response_json(response).await
    }

    async fn conversation_cost_response(
        state: AppState,
        conversation: &str,
    ) -> (StatusCode, serde_json::Value) {
        let response = handle_api_cost(
            State(state),
            HeaderMap::new(),
            Query(CostQuery {
                agent: None,
                from: None,
                to: None,
                conversation: Some(conversation.into()),
            }),
        )
        .await
        .into_response();
        let status = response.status();
        (status, response_json(response).await)
    }

    #[tokio::test]
    async fn api_cost_adds_the_requested_conversations_totals() {
        let temp = tempfile::tempdir().unwrap();
        let config = zeroclaw_config::schema::Config::default();
        let ledger = temp.path().join("state").join("costs.jsonl");
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        let lines: String = ["gw_chat-1", "chat-1", "gw_gw_chat-1", "gw_chat-2", ""]
            .into_iter()
            .map(|conversation| {
                let usage = zeroclaw_config::cost::types::TokenUsage::new(
                    "test/model",
                    1000,
                    500,
                    200,
                    3.0,
                    15.0,
                    0.5,
                );
                let record = zeroclaw_config::cost::types::CostRecord::new("tracker", usage)
                    .with_conversation_id(Some(conversation.into()));
                format!("{}\n", serde_json::to_string(&record).unwrap())
            })
            .collect();
        std::fs::write(&ledger, lines).unwrap();
        let tracker =
            zeroclaw_runtime::cost::CostTracker::new(config.cost.clone(), temp.path()).unwrap();
        let mut state = test_state(config);
        state.cost_tracker = Some(Arc::new(tracker));

        let without = cost_response(state.clone()).await;
        assert!(without.get("conversation").is_none());

        let (status, with) = conversation_cost_response(state.clone(), "chat-1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(with["cost"], without["cost"]);
        assert_eq!(with["budget"], without["budget"]);
        assert_eq!(with["conversation"]["request_count"], 2);
        assert_eq!(with["conversation"]["input_tokens"], 2000);
        assert_eq!(with["conversation"]["cached_input_tokens"], 400);
        assert_eq!(with["conversation"]["cache_reported_input_tokens"], 2000);
        assert_eq!(with["conversation"]["reasoning_request_count"], 0);
        assert!(with["conversation"].get("reasoning_tokens").is_none());

        let (status, prefixed) = conversation_cost_response(state.clone(), "gw_chat-1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(prefixed["conversation"]["request_count"], 1);
        assert_eq!(prefixed["conversation"]["input_tokens"], 1000);

        let (status, bare_prefix) = conversation_cost_response(state.clone(), "gw_").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bare_prefix["conversation"]["request_count"], 0);

        for invalid in ["../bad", "has space"] {
            let (status, _) = conversation_cost_response(state.clone(), invalid).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");
        }
    }

    #[tokio::test]
    async fn api_cost_reports_partial_cache_and_reasoning_without_repricing() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = zeroclaw_config::schema::Config::default();
        config.cost.enabled = true;
        let tracker =
            zeroclaw_runtime::cost::CostTracker::new(config.cost.clone(), temp.path()).unwrap();
        for (reported, reasoning) in [(true, Some(0)), (false, None)] {
            let mut usage =
                zeroclaw_config::cost::TokenUsage::new("test/model", 100, 25, 0, 0., 0., 0.);
            usage.reasoning_tokens = reasoning;
            tracker
                .record_provider_usage_attributed(
                    usage,
                    None,
                    None,
                    Some("gw_chat-1".into()),
                    reported,
                )
                .unwrap();
        }
        let mut state = test_state(config);
        state.cost_tracker = Some(Arc::new(tracker));
        let (status, body) = conversation_cost_response(state, "chat-1").await;
        assert_eq!(status, StatusCode::OK);
        let c = &body["conversation"];
        assert_eq!(c["cache_reported_input_tokens"], 100);
        assert_eq!(c["input_tokens"], 200);
        assert_eq!(c["reasoning_request_count"], 1);
        assert_eq!(c["reasoning_tokens"], 0);
        assert_eq!(c["total_tokens"], 250);
        assert_eq!(c["cost_usd"], 0.0);
    }

    #[tokio::test]
    async fn api_cost_lists_paid_models_only_outside_the_agent_view() {
        let temp = tempfile::tempdir().unwrap();
        let config = zeroclaw_config::schema::Config::default();
        let tracker =
            zeroclaw_runtime::cost::CostTracker::new(config.cost.clone(), temp.path()).unwrap();
        for (model, price) in [("paid/model", 2.0), ("local/model", 0.0)] {
            tracker
                .record_usage(zeroclaw_config::cost::types::TokenUsage::new(
                    model, 1_000_000, 0, 0, price, 0.0, 0.0,
                ))
                .unwrap();
        }
        let mut state = test_state(config);
        state.cost_tracker = Some(Arc::new(tracker));

        let (status, json) = conversation_cost_response(state.clone(), "chat-1").await;
        assert_eq!(status, StatusCode::OK);
        let paid = serde_json::json!([{"model": "paid/model", "cost_usd": 2.0}]);
        assert_eq!(
            json["period_models"],
            serde_json::json!({"daily": paid, "monthly": paid})
        );

        let response = handle_api_cost(
            State(state),
            HeaderMap::new(),
            Query(CostQuery {
                agent: Some("agent-a".into()),
                from: None,
                to: None,
                conversation: None,
            }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response_json(response).await.get("period_models").is_none());
    }

    #[tokio::test]
    async fn api_cost_reports_an_empty_conversation_without_a_tracker() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let (status, json) = conversation_cost_response(state, "chat-1").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["conversation"]["request_count"], 0);
        assert_eq!(
            json["period_models"],
            serde_json::json!({"daily": [], "monthly": []})
        );
    }

    #[tokio::test]
    async fn api_cost_reports_the_limits_without_a_tracker() {
        let json = cost_response(test_state(zeroclaw_config::schema::Config::default())).await;
        assert_eq!(json["cost"]["daily_cost_usd"], serde_json::json!(0.0));
        assert_eq!(
            json["budget"],
            serde_json::json!({
                "tracking": false,
                "daily_limit_usd": 10.0,
                "monthly_limit_usd": 100.0,
                "warn_at_percent": 80,
            })
        );
    }

    #[tokio::test]
    async fn api_cost_reports_the_running_trackers_limits() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = zeroclaw_config::schema::Config::default();
        config.cost.daily_limit_usd = 0.0;
        config.cost.monthly_limit_usd = 55.5;
        config.cost.warn_at_percent = 150;
        let tracker =
            zeroclaw_runtime::cost::CostTracker::new(config.cost.clone(), temp.path()).unwrap();
        let mut state = test_state(config.clone());
        state.cost_tracker = Some(Arc::new(tracker));
        let json = cost_response(state).await;
        assert_eq!(
            json["budget"],
            serde_json::json!({
                "tracking": true,
                "daily_limit_usd": 0.0,
                "monthly_limit_usd": 55.5,
                "warn_at_percent": 100,
            }),
            "an explicit zero limit stays a number, and the warning percentage is capped"
        );

        config.cost.enabled = false;
        let tracker =
            zeroclaw_runtime::cost::CostTracker::new(config.cost.clone(), temp.path()).unwrap();
        let mut state = test_state(config);
        state.cost_tracker = Some(Arc::new(tracker));
        let json = cost_response(state).await;
        assert_eq!(json["budget"]["tracking"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn api_status_contract_includes_connected_nodes_and_mdns_peers() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let (invoke_tx, _invoke_rx) = tokio::sync::mpsc::channel(1);
        assert!(state.node_registry.register(nodes::NodeInfo {
            node_id: "connected-node".into(),
            capabilities: Vec::new(),
            invoke_tx,
        }));
        state.mdns_peer_registry.insert(
            "peer-1".into(),
            nodes::mdns::MdnsPeer {
                name: "peer-one".into(),
                addr: "10.0.0.2".into(),
                port: 42617,
                version: "0.8.2".into(),
                path_prefix: Some("/peer".into()),
                last_seen: Instant::now(),
            },
        );

        let response = handle_api_status(
            State(state),
            HeaderMap::new(),
            Query(StatusQuery { agent: None }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let json = response_json(response).await;
        assert_eq!(
            json["nodes"]["connected"],
            serde_json::json!(["connected-node"])
        );
        assert_eq!(
            json["nodes"]["mdns_peers"],
            serde_json::json!([{
                "id": "peer-1",
                "name": "peer-one",
                "addr": "10.0.0.2",
                "port": 42617,
                "version": "0.8.2",
                "path_prefix": "/peer",
                "base_url": "http://10.0.0.2:42617/peer",
            }])
        );
    }

    #[tokio::test]
    async fn api_status_contract_preserves_nullable_and_nested_fields() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let response = handle_api_status(
            State(state),
            HeaderMap::new(),
            Query(StatusQuery { agent: None }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let json = response_json(response).await;
        let actual_fields: std::collections::BTreeSet<_> = json
            .as_object()
            .expect("status response object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected_fields = [
            "agent_alias",
            "allow_self_upgrade",
            "channels",
            "check_updates",
            "daemon_started_at",
            "gateway_port",
            "health",
            "locale",
            "memory_backend",
            "model",
            "model_provider",
            "nodes",
            "paired",
            "process",
            "restart_hint",
            "restart_mode",
            "temperature",
            "uptime_seconds",
            "version",
        ]
        .into_iter()
        .collect();
        assert_eq!(actual_fields, expected_fields);
        assert!(json["version"].as_str().is_some());
        assert!(json["temperature"].is_null());
        assert!(json["agent_alias"].is_null());
        assert!(json["uptime_seconds"].is_u64());
        assert!(json["daemon_started_at"].as_str().is_some());
        assert!(json["channels"].is_object());
        assert!(json["nodes"]["connected"].is_array());
        assert!(json["nodes"]["mdns_peers"].is_array());
        assert!(json["health"]["pid"].is_u64());
        assert!(json["health"]["components"].is_object());
        assert!(json["process"]["rss_bytes"].is_u64());
        assert!(
            json["process"]["cpu_percent"].is_null() || json["process"]["cpu_percent"].is_number()
        );
        assert!(json["check_updates"].is_boolean());
        assert!(json["allow_self_upgrade"].is_boolean());
        assert_eq!(
            json["restart_mode"],
            crate::version::detect_restart().mode.as_str()
        );
        assert!(json["restart_hint"].as_str().is_some());
    }

    #[tokio::test]
    async fn api_status_reports_the_effective_memory_backend_for_an_agent() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;

        let mut config = zeroclaw_config::schema::Config::default();
        config.memory.backend = "postgres.default".into();
        config.agents.insert(
            "worker".into(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );

        // Only markdown and none override the install-wide backend; every
        // SQL/vector selector inherits `[memory].backend`. The install-wide
        // value varies per case so postgres cannot pass by matching its own
        // selector.
        for (install_wide, selector, expected) in [
            ("postgres.default", MemoryBackendKind::Sqlite, "postgres"),
            ("postgres.default", MemoryBackendKind::Qdrant, "postgres"),
            ("sqlite.default", MemoryBackendKind::Postgres, "sqlite"),
            ("postgres.default", MemoryBackendKind::Markdown, "markdown"),
            ("postgres.default", MemoryBackendKind::None, "none"),
        ] {
            config.memory.backend = install_wide.into();
            config.agents.get_mut("worker").unwrap().memory.backend = selector;

            let response = handle_api_status(
                State(test_state(config.clone())),
                HeaderMap::new(),
                Query(StatusQuery {
                    agent: Some("worker".into()),
                }),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response).await;
            assert_eq!(
                json["memory_backend"],
                serde_json::json!(expected),
                "selector {selector:?} under {install_wide} must report the effective backend"
            );
        }
    }

    #[tokio::test]
    async fn api_status_reports_invalid_only_for_agents_using_an_unknown_shared_backend() {
        use zeroclaw_config::multi_agent::MemoryBackendKind;

        let mut config = zeroclaw_config::schema::Config::default();
        config.memory.backend = "custom.default".into();
        config.agents.insert(
            "worker".into(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );

        for (selector, expected) in [
            (MemoryBackendKind::Sqlite, "invalid"),
            (MemoryBackendKind::Markdown, "markdown"),
            (MemoryBackendKind::None, "none"),
        ] {
            config.agents.get_mut("worker").unwrap().memory.backend = selector;

            let response = handle_api_status(
                State(test_state(config.clone())),
                HeaderMap::new(),
                Query(StatusQuery {
                    agent: Some("worker".into()),
                }),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::OK);

            let json = response_json(response).await;
            assert_eq!(
                json["memory_backend"],
                serde_json::json!(expected),
                "selector {selector:?} must resolve the unknown install-wide kind"
            );
        }
    }

    #[test]
    fn integration_entry_json_derives_category_label_from_category() {
        let entry = zeroclaw_providers::integrations::IntegrationEntry {
            name: "Browser".into(),
            description: "Run browser automation".into(),
            category: zeroclaw_providers::integrations::IntegrationCategory::ToolsAutomation,
            status: zeroclaw_providers::integrations::IntegrationStatus::Active,
            key: None,
        };

        let json = integration_entry_json(&entry);

        assert_eq!(json["category"], "ToolsAutomation");
        assert_eq!(json["category_label"], "Tools & Automation");
        assert_eq!(json["status"], "Active");
        assert!(json["key"].is_null());
    }

    #[test]
    fn integration_entry_json_exposes_config_key() {
        let entry = zeroclaw_providers::integrations::IntegrationEntry {
            name: "Z.AI".into(),
            description: String::new(),
            category: zeroclaw_providers::integrations::IntegrationCategory::AiModel,
            status: zeroclaw_providers::integrations::IntegrationStatus::Available,
            key: Some("zai".into()),
        };

        let json = integration_entry_json(&entry);

        assert_eq!(json["key"], "zai");
    }

    fn memory_entry_with_content(content: String) -> MemoryEntry {
        MemoryEntry {
            principal_id: None,
            id: "entry-1".into(),
            key: "huge-memory".into(),
            content,
            category: MemoryCategory::Conversation,
            timestamp: "2026-04-06T00:00:00Z".into(),
            session_id: None,
            score: None,
            namespace: "default".into(),
            importance: Some(0.5),
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: None,
            agent_id: None,
        }
    }

    fn memory_content_from_response(json: &serde_json::Value) -> &str {
        json["entries"][0]["content"]
            .as_str()
            .expect("string content")
    }

    #[test]
    fn truncate_memory_api_content_caps_total_chars_with_ellipsis() {
        let exact = "x".repeat(MEMORY_API_CONTENT_MAX_CHARS);
        assert_eq!(truncate_with_ellipsis_total_chars(exact.clone()), exact);

        let short = "short memory".to_string();
        assert_eq!(truncate_with_ellipsis_total_chars(short.clone()), short);

        let over = "火".repeat(MEMORY_API_CONTENT_MAX_CHARS + 1);
        let truncated = truncate_with_ellipsis_total_chars(over.clone());
        assert_eq!(truncated.chars().count(), MEMORY_API_CONTENT_MAX_CHARS);
        assert!(truncated.ends_with("..."));
        assert_ne!(truncated, over);
    }

    #[tokio::test]
    async fn handle_api_memory_list_truncates_oversized_content() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.require_pairing = false;
        let huge = "x".repeat(MEMORY_API_CONTENT_MAX_CHARS + 128);
        let state = test_state_with_memory(config, vec![memory_entry_with_content(huge.clone())]);

        let response = handle_api_memory_list(
            State(state),
            HeaderMap::new(),
            Query(MemoryQuery {
                query: None,
                category: None,
                since: None,
                until: None,
                agent: None,
            }),
        )
        .await
        .into_response();

        let json = response_json(response).await;
        let content = memory_content_from_response(&json);

        assert_eq!(content.chars().count(), MEMORY_API_CONTENT_MAX_CHARS);
        assert!(content.ends_with("..."));
        assert_eq!(json["entries"][0]["key"], "huge-memory");
        assert_eq!(json["entries"][0]["category"], "conversation");
        assert_ne!(content, huge);
    }

    #[tokio::test]
    async fn handle_api_memory_search_truncates_oversized_content_after_filtering() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.require_pairing = false;
        let huge = "火".repeat(MEMORY_API_CONTENT_MAX_CHARS + 128);
        let state = test_state_with_memory(config, vec![memory_entry_with_content(huge.clone())]);

        let response = handle_api_memory_list(
            State(state),
            HeaderMap::new(),
            Query(MemoryQuery {
                query: Some("huge".into()),
                category: Some("conversation".into()),
                since: None,
                until: None,
                agent: None,
            }),
        )
        .await
        .into_response();

        let json = response_json(response).await;
        let content = memory_content_from_response(&json);

        assert_eq!(content.chars().count(), MEMORY_API_CONTENT_MAX_CHARS);
        assert!(content.ends_with("..."));
        assert_ne!(content, huge);
    }

    #[tokio::test]
    async fn handle_api_tools_scopes_listing_by_agent_query() {
        use zeroclaw_api::tool::ToolSpec;

        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.require_pairing = false;
        let mut state = test_state(config);

        let spec = |name: &str| {
            ToolSpec::new(
                name.to_string(),
                format!("{name} desc"),
                serde_json::json!({}),
            )
        };
        state.tools_registry = Arc::new(vec![spec("default_tool")]);
        let mut by_agent: std::collections::HashMap<String, Arc<Vec<ToolSpec>>> =
            std::collections::HashMap::new();
        by_agent.insert("alpha".to_string(), Arc::new(vec![spec("alpha_tool")]));
        by_agent.insert("beta".to_string(), Arc::new(vec![spec("beta_tool")]));
        state.tools_registry_by_agent = Arc::new(by_agent);

        async fn tool_names(state: AppState, agent: Option<&str>) -> Vec<String> {
            let response = handle_api_tools(
                State(state),
                HeaderMap::new(),
                Query(ToolsQuery {
                    agent: agent.map(str::to_string),
                }),
            )
            .await
            .into_response();
            response_json(response).await["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        }

        // A known agent gets its own scoped listing.
        assert_eq!(
            tool_names(state.clone(), Some("beta")).await,
            vec!["beta_tool".to_string()]
        );
        // Omitted agent falls back to the default seed listing.
        assert_eq!(
            tool_names(state.clone(), None).await,
            vec!["default_tool".to_string()]
        );
        // Unknown and blank aliases fall back to the default rather than error,
        // so a stale UI selection still renders something.
        assert_eq!(
            tool_names(state.clone(), Some("ghost")).await,
            vec!["default_tool".to_string()]
        );
        assert_eq!(
            tool_names(state.clone(), Some("   ")).await,
            vec!["default_tool".to_string()]
        );
    }

    #[tokio::test]
    async fn handle_api_tools_unwraps_mcp_description_fence_for_dashboard_display() {
        use zeroclaw_api::tool::ToolSpec;

        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.require_pairing = false;
        let mut state = test_state(config);

        let wrapped = zeroclaw_tools::mcp_context::wrap_mcp_tool_description(
            "fs__list_dir",
            Some("List <dir> & files"),
        );
        state.tools_registry = Arc::new(vec![
            ToolSpec::new("fs__list_dir", wrapped, serde_json::json!({})),
            ToolSpec::new("shell", "Run shell command", serde_json::json!({})),
        ]);

        let response = handle_api_tools(
            State(state),
            HeaderMap::new(),
            Query(ToolsQuery { agent: None }),
        )
        .await
        .into_response();
        let body = response_json(response).await;
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools[0]["description"], "List <dir> & files");
        assert_eq!(tools[1]["description"], "Run shell command");
    }

    #[test]
    fn api_channels_readiness_key_tracks_whatsapp_backend_type() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.channels.whatsapp.insert(
            "web".to_string(),
            zeroclaw_config::schema::WhatsAppConfig {
                enabled: true,
                session_path: Some("~/.zeroclaw/state/whatsapp-web/session.db".into()),
                ..Default::default()
            },
        );
        config.channels.whatsapp.insert(
            "cloud".to_string(),
            zeroclaw_config::schema::WhatsAppConfig {
                enabled: true,
                access_token: Some("token".into()),
                phone_number_id: Some("phone-id".into()),
                verify_token: Some("verify".into()),
                ..Default::default()
            },
        );
        config.channels.whatsapp.insert(
            "ambiguous".to_string(),
            zeroclaw_config::schema::WhatsAppConfig {
                enabled: true,
                access_token: Some("token".into()),
                phone_number_id: Some("phone-id".into()),
                verify_token: Some("verify".into()),
                session_path: Some("~/.zeroclaw/state/whatsapp-web/session.db".into()),
                ..Default::default()
            },
        );

        let web = zeroclaw_config::schema::ChannelAliasInfo {
            channel_type: "whatsapp".to_string(),
            alias: "web".to_string(),
            owning_agent: None,
            enabled: true,
        };
        let cloud = zeroclaw_config::schema::ChannelAliasInfo {
            channel_type: "whatsapp".to_string(),
            alias: "cloud".to_string(),
            owning_agent: None,
            enabled: true,
        };
        let ambiguous = zeroclaw_config::schema::ChannelAliasInfo {
            channel_type: "whatsapp".to_string(),
            alias: "ambiguous".to_string(),
            owning_agent: None,
            enabled: true,
        };
        let discord = zeroclaw_config::schema::ChannelAliasInfo {
            channel_type: "discord".to_string(),
            alias: "default".to_string(),
            owning_agent: None,
            enabled: true,
        };

        assert_eq!(
            compiled_readiness_key_for_alias(&config, &web),
            "whatsapp-web"
        );
        assert_eq!(
            compiled_readiness_key_for_alias(&config, &cloud),
            "whatsapp"
        );
        assert_eq!(
            compiled_readiness_key_for_alias(&config, &ambiguous),
            "whatsapp",
            "ambiguous WhatsApp configs follow runtime Cloud precedence"
        );
        assert_eq!(
            compiled_readiness_key_for_alias(&config, &discord),
            "discord"
        );
    }

    #[cfg(not(feature = "channel-nextcloud"))]
    #[tokio::test]
    async fn api_channels_marks_configured_uncompiled_channel_unavailable() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.channels.nextcloud_talk.insert(
            "default".to_string(),
            zeroclaw_config::schema::NextcloudTalkConfig {
                enabled: true,
                base_url: "https://cloud.example.com".to_string(),
                app_token: None,
                ..Default::default()
            },
        );

        let response = handle_api_channels(State(test_state(config)), HeaderMap::new())
            .await
            .into_response();
        let json = response_json(response).await;
        let channels = json["channels"].as_array().expect("channels array");
        let nextcloud = channels
            .iter()
            .find(|channel| channel["alias"] == "default")
            .expect("configured channel is listed");

        assert!(
            matches!(
                nextcloud["type"].as_str(),
                Some("nextcloud-talk" | "nextcloud_talk")
            ),
            "unexpected channel type: {}",
            nextcloud["type"]
        );
        assert_eq!(nextcloud["enabled"], true);
        assert_eq!(nextcloud["compiled"], false);
        assert_eq!(nextcloud["status"], "not_compiled");
        assert_eq!(nextcloud["health"], "unavailable");
    }

    /// Bind `channel_ref` (e.g. `"wechat.admin"`) to an enabled agent so
    /// readiness reaches the authenticated/listening probes.
    fn bind_channel_to_agent(config: &mut zeroclaw_config::schema::Config, channel_ref: &str) {
        config.agents.insert(
            "rowan".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                channels: vec![zeroclaw_config::providers::ChannelRef::new(
                    channel_ref.to_string(),
                )],
                ..Default::default()
            },
        );
    }

    #[cfg(feature = "channel-wechat")]
    #[tokio::test]
    async fn api_channels_wechat_authenticated_tracks_persisted_login() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.require_pairing = false;
        config.channels.wechat.insert(
            "admin".to_string(),
            zeroclaw_config::schema::WeChatConfig {
                enabled: true,
                state_dir: Some(temp.path().to_string_lossy().into_owned()),
                ..Default::default()
            },
        );
        bind_channel_to_agent(&mut config, "wechat.admin");

        // Unpaired: nothing persisted in the channel's state dir.
        let response = handle_api_channels(State(test_state(config.clone())), HeaderMap::new())
            .await
            .into_response();
        let json = response_json(response).await;
        let channel = json["channels"]
            .as_array()
            .expect("channels array")
            .iter()
            .find(|channel| channel["name"] == "wechat.admin")
            .cloned()
            .expect("wechat channel is listed");
        assert_eq!(channel["readiness"]["authenticated"], "missing");
        assert_eq!(channel["status"], "error");
        assert_eq!(channel["health"], "down");
        assert!(
            channel["readiness"]["requirements"]
                .as_array()
                .expect("requirements array")
                .iter()
                .any(|item| item
                    .as_str()
                    .is_some_and(|s| s.contains("Pair this channel")))
        );

        // Paired: the channel's own persisted login (account.json token).
        std::fs::write(
            temp.path().join("account.json"),
            r#"{"token": "tok_persisted", "account_id": "acct_1"}"#,
        )
        .unwrap();
        let response = handle_api_channels(State(test_state(config)), HeaderMap::new())
            .await
            .into_response();
        let json = response_json(response).await;
        let channel = json["channels"]
            .as_array()
            .expect("channels array")
            .iter()
            .find(|channel| channel["name"] == "wechat.admin")
            .cloned()
            .expect("wechat channel is listed");
        assert_eq!(channel["readiness"]["authenticated"], "ready");
        // Listener liveness is still unprobed, so the summary stays
        // conservative rather than claiming the channel is up.
        assert_eq!(channel["readiness"]["listening"], "unknown");
        assert_eq!(channel["status"], "unknown");
    }

    #[cfg(feature = "whatsapp-web")]
    #[tokio::test]
    async fn api_channels_whatsapp_web_unpaired_reports_missing_auth_without_touching_disk() {
        let temp = tempfile::tempdir().unwrap();
        let session_path = temp.path().join("session.db");
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.require_pairing = false;
        config.channels.whatsapp.insert(
            "admin".to_string(),
            zeroclaw_config::schema::WhatsAppConfig {
                enabled: true,
                session_path: Some(session_path.to_string_lossy().into_owned()),
                ..Default::default()
            },
        );
        bind_channel_to_agent(&mut config, "whatsapp.admin");

        let response = handle_api_channels(State(test_state(config)), HeaderMap::new())
            .await
            .into_response();
        let json = response_json(response).await;
        let channel = json["channels"]
            .as_array()
            .expect("channels array")
            .iter()
            .find(|channel| channel["name"] == "whatsapp.admin")
            .cloned()
            .expect("whatsapp channel is listed");
        assert_eq!(channel["readiness"]["authenticated"], "missing");
        assert_eq!(channel["status"], "error");
        assert!(
            !session_path.exists(),
            "the readiness probe must never create the session database"
        );
    }

    #[tokio::test]
    async fn api_channels_without_login_probe_keeps_authenticated_unknown() {
        let mut config = config_with_telegram("default");
        bind_channel_to_agent(&mut config, "telegram.default");

        let response = handle_api_channels(State(test_state(config)), HeaderMap::new())
            .await
            .into_response();
        let json = response_json(response).await;
        let channel = json["channels"]
            .as_array()
            .expect("channels array")
            .iter()
            .find(|channel| channel["name"] == "telegram.default")
            .cloned()
            .expect("telegram channel is listed");
        assert_eq!(channel["readiness"]["authenticated"], "unknown");
        assert!(
            channel["readiness"]["notes"]
                .as_array()
                .expect("notes array")
                .iter()
                .any(|note| {
                    note.as_str()
                        .is_some_and(|s| s.contains("not checked for `telegram`"))
                })
        );
    }

    #[cfg(feature = "channel-wechat")]
    #[tokio::test]
    async fn api_channel_relink_wechat_clears_persisted_login_then_noops() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = zeroclaw_config::schema::Config {
            config_path: temp.path().join("config.toml"),
            ..Default::default()
        };
        config.gateway.require_pairing = false;
        config.channels.wechat.insert(
            "admin".to_string(),
            zeroclaw_config::schema::WeChatConfig {
                enabled: true,
                state_dir: Some(temp.path().to_string_lossy().into_owned()),
                ..Default::default()
            },
        );
        std::fs::write(
            temp.path().join("account.json"),
            r#"{"token": "tok_persisted", "account_id": "acct_1"}"#,
        )
        .unwrap();
        std::fs::write(temp.path().join("sync.json"), r#"{"get_updates_buf": "c"}"#).unwrap();

        let response = handle_api_channel_relink(
            State(test_state(config.clone())),
            Path("wechat.admin".to_string()),
            HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["outcome"], "cleared");
        assert_eq!(json["restart_required"], true);
        assert_eq!(json["removed"].as_array().expect("removed array").len(), 2);
        assert!(!temp.path().join("account.json").exists());
        assert!(!temp.path().join("sync.json").exists());

        // Relinking again is the documented no-op.
        let response = handle_api_channel_relink(
            State(test_state(config)),
            Path("wechat.admin".to_string()),
            HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["outcome"], "nothing_to_clear");
        assert_eq!(json["restart_required"], false);
    }

    #[cfg(feature = "whatsapp-web")]
    #[tokio::test]
    async fn api_channel_relink_whatsapp_web_unpaired_noops_without_touching_disk() {
        let temp = tempfile::tempdir().unwrap();
        let session_path = temp.path().join("session.db");
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.require_pairing = false;
        config.channels.whatsapp.insert(
            "admin".to_string(),
            zeroclaw_config::schema::WhatsAppConfig {
                enabled: true,
                session_path: Some(session_path.to_string_lossy().into_owned()),
                ..Default::default()
            },
        );

        let response = handle_api_channel_relink(
            State(test_state(config)),
            Path("whatsapp.admin".to_string()),
            HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["outcome"], "nothing_to_clear");
        assert!(
            !session_path.exists(),
            "relinking an unpaired channel must not create the session database"
        );
    }

    #[tokio::test]
    async fn api_channel_relink_unsupported_channel_is_explicit_conflict_noop() {
        let config = config_with_telegram("default");

        let response = handle_api_channel_relink(
            State(test_state(config)),
            Path("telegram.default".to_string()),
            HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let json = response_json(response).await;
        assert_eq!(json["outcome"], "unsupported");
        assert!(
            json["error"]
                .as_str()
                .expect("error string")
                .contains("nothing was changed")
        );
    }

    #[tokio::test]
    async fn api_channel_relink_unknown_channel_is_not_found() {
        let response = handle_api_channel_relink(
            State(test_state(zeroclaw_config::schema::Config::default())),
            Path("wechat.ghost".to_string()),
            HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn api_channel_relink_requires_bearer_auth_when_pairing_enabled() {
        let state = AppState {
            pairing: Arc::new(PairingGuard::new(
                true,
                &[],
                zeroclaw_config::pairing::PairingCodePolicy::default(),
            )),
            ..test_state(config_with_telegram("default"))
        };

        let response = handle_api_channel_relink(
            State(state),
            Path("telegram.default".to_string()),
            HeaderMap::new(),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    struct RunningSessionsProbeBackend {
        on_list:
            Box<dyn Fn() -> Vec<zeroclaw_infra::session_backend::SessionMetadata> + Send + Sync>,
    }

    impl SessionBackend for RunningSessionsProbeBackend {
        fn load(&self, _key: &str) -> Vec<zeroclaw_api::model_provider::ChatMessage> {
            unreachable!("activity probes must not read transcripts")
        }
        fn append(
            &self,
            _key: &str,
            _message: &zeroclaw_api::model_provider::ChatMessage,
        ) -> std::io::Result<()> {
            unreachable!("activity probes must not write transcripts")
        }
        fn remove_last(&self, _key: &str) -> std::io::Result<bool> {
            unreachable!("activity probes must not change transcripts")
        }
        fn list_sessions(&self) -> Vec<String> {
            unreachable!("activity probes must not enumerate sessions")
        }
        fn list_running_sessions(&self) -> Vec<zeroclaw_infra::session_backend::SessionMetadata> {
            (self.on_list)()
        }
    }

    #[tokio::test]
    async fn api_sessions_running_activity_only_skips_backend_enumeration() {
        use tower::ServiceExt;
        let mut config = config_with_telegram("default");
        config
            .agents
            .insert("test-agent".into(), Default::default());
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = reads.clone();
        let mut state = test_state(config);
        state.session_backend = Some(Arc::new(RunningSessionsProbeBackend {
            on_list: Box::new(move || {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Vec::new()
            }),
        }));
        let router = axum::Router::new()
            .route(
                "/api/sessions/running",
                axum::routing::get(handle_api_sessions_running),
            )
            .with_state(state.clone());
        let mut lease = Some(state.agent_lifecycle.reserve_turn("test-agent").unwrap());
        for expected_busy in [true, false] {
            let response = router
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/api/sessions/running?activity_only=true")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response_json(response).await,
                serde_json::json!({"busy":expected_busy})
            );
            if expected_busy {
                drop(lease.take());
            }
        }
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 0);
        let response = router
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/sessions/running?activity_only=false")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response_json(response).await["sessions"],
            serde_json::json!([])
        );
        assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn api_sessions_running_activity_only_preserves_bearer_authentication() {
        use tower::ServiceExt;
        let mut state = test_state(Config::default());
        state.pairing = Arc::new(PairingGuard::new(true, &[], Default::default()));
        let router = axum::Router::new()
            .route(
                "/api/sessions/running",
                axum::routing::get(handle_api_sessions_running),
            )
            .with_state(state);
        let response = router
            .oneshot(
                axum::http::Request::builder()
                    .uri("/api/sessions/running?activity_only=true")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn api_sessions_running_samples_busy_after_metadata_enumeration() {
        let mut config = config_with_telegram("default");
        config
            .agents
            .insert("test-agent".into(), Default::default());
        let mut state = test_state(config);
        let lifecycle = state.agent_lifecycle.clone();
        let turn = Arc::new(std::sync::Mutex::new(None));
        let held = turn.clone();
        state.session_backend = Some(Arc::new(RunningSessionsProbeBackend {
            on_list: Box::new(move || {
                *held.lock().unwrap() = Some(lifecycle.reserve_turn("test-agent").unwrap());
                Vec::new()
            }),
        }));
        assert!(!runtime_work_is_busy(&state));
        let response = handle_api_sessions_running(
            State(state.clone()),
            HeaderMap::new(),
            Query(RunningSessionsQuery::default()),
        )
        .await
        .into_response();
        assert_eq!(response_json(response).await["busy"], true);
        turn.lock().unwrap().take();
        assert!(!runtime_work_is_busy(&state));
    }

    #[tokio::test]
    async fn api_sessions_running_reports_runtime_work_without_persisted_sessions() {
        let mut config = config_with_telegram("default");
        config.agents.insert(
            "test-agent".into(),
            zeroclaw_config::schema::AliasedAgentConfig::default(),
        );
        let state = test_state(config);
        assert!(state.session_backend.is_none());
        // These leases are the same source used by web, RPC and channel turns.
        let lease = state.agent_lifecycle.reserve_turn("test-agent").unwrap();
        let response = handle_api_sessions_running(
            State(state.clone()),
            HeaderMap::new(),
            Query(RunningSessionsQuery::default()),
        )
        .await
        .into_response();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["busy"], true);
        assert_eq!(body["sessions"], serde_json::json!([]));
        drop(lease);
        let response = handle_api_sessions_running(
            State(state.clone()),
            HeaderMap::new(),
            Query(RunningSessionsQuery::default()),
        )
        .await
        .into_response();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["busy"], false);
        let reservation = state
            .agent_lifecycle
            .reserve_admission("test-agent")
            .unwrap();
        assert!(runtime_work_is_busy(&state));
        drop(reservation);
        state.agent_lifecycle.close_generation();
        assert!(runtime_work_is_busy(&state));
    }

    fn link_job_to_test_agent(state: &AppState, job_id: &str) {
        state.publish_test_config(|config| {
            config
                .agents
                .get_mut("test-agent")
                .expect("test-agent configured by with_test_agent")
                .cron_jobs
                .push(job_id.to_string());
        });
    }

    fn config_with_webhook(
        alias: &str,
        enabled: bool,
        bound: bool,
        port: u16,
        listen_path: Option<&str>,
    ) -> zeroclaw_config::schema::Config {
        let mut config = zeroclaw_config::schema::Config::default();
        config.gateway.port = 42617;
        config.gateway.require_pairing = false;
        config.channels.webhook.insert(
            alias.to_string(),
            zeroclaw_config::schema::WebhookConfig {
                enabled,
                port,
                listen_path: listen_path.map(ToString::to_string),
                ..Default::default()
            },
        );
        if bound {
            config.agents.insert(
                "rowan".to_string(),
                zeroclaw_config::schema::AliasedAgentConfig {
                    channels: vec![zeroclaw_config::providers::ChannelRef::new(format!(
                        "webhook.{alias}"
                    ))],
                    ..Default::default()
                },
            );
        }
        config
    }

    fn config_with_telegram(alias: &str) -> zeroclaw_config::schema::Config {
        let mut config = zeroclaw_config::schema::Config::default();
        config.channels.telegram.insert(
            alias.to_string(),
            zeroclaw_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "test-token".to_string(),
                ..Default::default()
            },
        );
        config.agents.insert(
            "rowan".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                channels: vec![zeroclaw_config::providers::ChannelRef::new(format!(
                    "telegram.{alias}"
                ))],
                ..Default::default()
            },
        );
        config
    }

    fn first_channel_info(
        config: &zeroclaw_config::schema::Config,
    ) -> zeroclaw_config::schema::ChannelAliasInfo {
        config
            .channels_by_alias()
            .into_iter()
            .next()
            .expect("channel alias should be present")
    }

    #[test]
    fn channel_readiness_webhook_does_not_call_gateway_route_healthy_without_listener() {
        let config = config_with_webhook("default", true, true, 42617, Some("/webhook"));
        let state = test_state(config.clone());
        let health = zeroclaw_runtime::health::snapshot();
        let info = first_channel_info(&config);
        let readiness = channel_readiness(&config, &info, &health, &state);

        assert_eq!(readiness.authenticated, ChannelReadinessState::Ready);
        assert_eq!(readiness.listening, ChannelReadinessState::Missing);
        assert_eq!(channel_readiness_summary(&readiness), ("error", "down"));
        assert!(
            readiness
                .requirements
                .iter()
                .any(|item| item.contains("Start a channel listener"))
        );
    }

    #[test]
    fn channel_readiness_webhook_does_not_call_custom_path_healthy_without_listener() {
        let config = config_with_webhook("custom_path", true, true, 42632, Some("/eyrie"));
        let state = test_state(config.clone());
        let health = zeroclaw_runtime::health::snapshot();
        let info = first_channel_info(&config);
        let readiness = channel_readiness(&config, &info, &health, &state);

        assert_eq!(readiness.authenticated, ChannelReadinessState::Ready);
        assert_eq!(readiness.listening, ChannelReadinessState::Missing);
        assert_eq!(channel_readiness_summary(&readiness), ("error", "down"));
        assert!(
            readiness
                .requirements
                .iter()
                .any(|item| item.contains("Start a channel listener"))
        );
    }

    #[test]
    fn channel_readiness_webhook_uses_supervised_listener_health_for_custom_path() {
        let config = config_with_webhook("supervised", true, true, 42632, Some("/eyrie"));
        zeroclaw_runtime::health::mark_component_ok("channel:webhook.supervised");
        let state = test_state(config.clone());
        let health = zeroclaw_runtime::health::snapshot();
        let info = first_channel_info(&config);
        let readiness = channel_readiness(&config, &info, &health, &state);

        assert_eq!(readiness.listening, ChannelReadinessState::Ready);
        assert_eq!(channel_readiness_summary(&readiness), ("active", "healthy"));
    }

    #[test]
    fn channel_readiness_webhook_rejects_stale_listener_health() {
        let config = config_with_webhook("stale", true, true, 42632, Some("/eyrie"));
        let component = "channel:webhook.stale".to_string();
        let old = (chrono::Utc::now()
            - chrono::Duration::seconds(CHANNEL_LISTENER_HEALTH_MAX_AGE_SECS + 5))
        .to_rfc3339();
        let health = zeroclaw_runtime::health::HealthSnapshot {
            pid: std::process::id(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            uptime_seconds: 1,
            components: std::collections::BTreeMap::from([(
                component,
                zeroclaw_runtime::health::ComponentHealth {
                    status: "ok".to_string(),
                    updated_at: old,
                    last_ok: None,
                    last_error: None,
                    restart_count: 0,
                },
            )]),
        };
        let state = test_state(config.clone());
        let info = first_channel_info(&config);
        let readiness = channel_readiness(&config, &info, &health, &state);

        assert_eq!(readiness.listening, ChannelReadinessState::Missing);
        assert_eq!(channel_readiness_summary(&readiness), ("error", "down"));
    }

    #[test]
    fn channel_readiness_webhook_uses_live_pairing_guard_for_auth() {
        let config = config_with_webhook("paired", true, true, 42632, Some("/eyrie"));
        zeroclaw_runtime::health::mark_component_ok("channel:webhook.paired");
        let mut state = test_state(config.clone());
        state.pairing = Arc::new(PairingGuard::new(
            true,
            &[],
            zeroclaw_config::pairing::PairingCodePolicy::default(),
        ));
        let health = zeroclaw_runtime::health::snapshot();
        let info = first_channel_info(&config);
        let readiness = channel_readiness(&config, &info, &health, &state);

        assert_eq!(readiness.authenticated, ChannelReadinessState::Missing);
        assert_eq!(readiness.listening, ChannelReadinessState::Ready);
        assert_eq!(channel_readiness_summary(&readiness), ("error", "down"));
    }

    #[test]
    fn channel_readiness_unchecked_channel_types_are_unknown_not_down() {
        let config = config_with_telegram("ops");
        let state = test_state(config.clone());
        let health = zeroclaw_runtime::health::snapshot();
        let info = first_channel_info(&config);
        let readiness = channel_readiness(&config, &info, &health, &state);

        assert_eq!(readiness.enabled, ChannelReadinessState::Ready);
        assert_eq!(readiness.bound_to_agent, ChannelReadinessState::Ready);
        assert_eq!(readiness.authenticated, ChannelReadinessState::Unknown);
        assert_eq!(readiness.listening, ChannelReadinessState::Unknown);
        assert_eq!(
            channel_readiness_summary(&readiness),
            ("unknown", "degraded")
        );
        assert!(readiness.requirements.is_empty());
        assert!(
            readiness
                .notes
                .iter()
                .any(|item| item.contains("not checked"))
        );
    }

    #[test]
    fn channel_readiness_orphan_channel_reports_missing_agent_binding_without_broken_health() {
        let config = config_with_webhook("orphan", true, false, 42617, Some("/webhook"));
        let state = test_state(config.clone());
        let health = zeroclaw_runtime::health::snapshot();
        let info = first_channel_info(&config);
        let readiness = channel_readiness(&config, &info, &health, &state);

        assert_eq!(readiness.bound_to_agent, ChannelReadinessState::Missing);
        assert_eq!(readiness.listening, ChannelReadinessState::Unknown);
        assert_eq!(
            channel_readiness_summary(&readiness),
            ("inactive", "degraded")
        );
        assert!(
            readiness
                .requirements
                .iter()
                .any(|item| item.contains("Bind this channel"))
        );
    }

    #[test]
    fn require_auth_rejects_empty_bearer_token() {
        let config = zeroclaw_config::schema::Config::default();
        let mut state = test_state(config);
        state.pairing = Arc::new(PairingGuard::new(
            true,
            &[],
            zeroclaw_config::pairing::PairingCodePolicy::default(),
        ));

        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            "Bearer ".parse().unwrap(), // empty token after prefix
        );

        let result = require_auth(&state, &headers);
        assert!(result.is_err(), "empty bearer token must be rejected");
        let (status, _) = result.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn api_channels_serializes_readiness_without_duplicate_summary_fields() {
        let config = config_with_webhook("ops", true, true, 42617, Some("/webhook"));
        let state = test_state(config);

        let response = handle_api_channels(State(state), HeaderMap::new())
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        let channel = &json["channels"][0];
        let webhook_compiled = zeroclaw_channels::listing::is_channel_type_compiled("webhook");
        assert_eq!(channel["name"], "webhook.ops");
        assert_eq!(channel["compiled"], webhook_compiled);
        if webhook_compiled {
            assert_eq!(channel["status"], "error");
            assert_eq!(channel["health"], "down");
        } else {
            assert_eq!(channel["status"], "not_compiled");
            assert_eq!(channel["health"], "unavailable");
        }
        assert_eq!(channel["readiness"]["enabled"], "ready");
        assert_eq!(channel["readiness"]["authenticated"], "ready");
        assert_eq!(channel["readiness"]["listening"], "missing");
        assert!(channel["readiness"].get("configured").is_none());
        assert!(channel["readiness"].get("status").is_none());
        assert!(channel["readiness"].get("health").is_none());
    }

    pub(crate) fn test_state_with_session_backend(
        config: zeroclaw_config::schema::Config,
        backend: Arc<dyn SessionBackend>,
    ) -> AppState {
        let mut state = test_state(config);
        state.session_backend = Some(backend);
        state
    }

    #[tokio::test]
    async fn sessions_list_shows_a_generated_title_only_while_titling_is_on() {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        for key in ["gw_titled", "gw_named"] {
            backend
                .append(
                    key,
                    &zeroclaw_providers::ChatMessage::user("plan the migration"),
                )
                .unwrap();
            backend.set_session_agent_alias(key, "default").unwrap();
        }
        assert!(
            backend
                .set_generated_session_title(
                    "gw_titled",
                    "Postgres migration",
                    backend.transcript_token("gw_titled"),
                )
                .unwrap()
        );
        backend.set_session_name("gw_named", "Billing DB").unwrap();

        let store =
            Arc::new(zeroclaw_infra::acp_session_store::AcpSessionStore::new(tmp.path()).unwrap());
        store
            .import_legacy_gateway_sessions(backend.as_ref(), |_| {
                ("default".into(), tmp.path().into())
            })
            .unwrap();
        let listed = |cutover: bool, enabled: bool| {
            let mut config = zeroclaw_config::schema::Config::default();
            config.gateway.session_titles = enabled;
            let state = test_state_with_session_backend(config, backend.clone());
            let cutover = cutover.then(|| {
                axum::Extension(crate::dashboard_core::CutoverWebChat {
                    store: Arc::clone(&store),
                    turns: Arc::new(crate::acp::AcpTurnHub::new(Arc::clone(
                        &state.session_queue,
                    ))),
                })
            });
            async move {
                let response = crate::dashboard_core::sessions_list(
                    State(state),
                    cutover,
                    None,
                    None,
                    HeaderMap::new(),
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                let json = response_json(response).await;
                let row = |id: &str| {
                    json["sessions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|s| s["session_id"] == id)
                        .cloned()
                        .unwrap()
                };
                (row("titled"), row("named"))
            }
        };

        for cutover in [false, true] {
            let (titled, named) = listed(cutover, false).await;
            assert!(titled.get("title").is_none());
            assert_eq!(named["name"], "Billing DB");

            let (titled, named) = listed(cutover, true).await;
            assert_eq!(titled["title"], "Postgres migration");
            assert!(titled.get("name").is_none());
            assert_eq!(named["name"], "Billing DB");
            assert!(named.get("title").is_none());
        }
        assert_eq!(
            backend
                .get_session_metadata("gw_titled")
                .and_then(|meta| meta.title)
                .as_deref(),
            Some("Postgres migration")
        );
    }

    #[tokio::test]
    async fn sessions_list_skips_claim_only_sessions() {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        // A socket that connected and never sent anything leaves only the
        // ownership claim behind.
        backend
            .claim_session_agent_alias("gw_untouched", "default")
            .unwrap();
        // A cleared conversation: the socket reconnects with the same id
        // and the handshake claims it again.
        backend
            .append("gw_cleared", &zeroclaw_providers::ChatMessage::user("hi"))
            .unwrap();
        backend
            .set_session_agent_alias("gw_cleared", "default")
            .unwrap();
        assert!(backend.delete_session("gw_cleared").unwrap());
        backend
            .claim_session_agent_alias("gw_cleared", "default")
            .unwrap();
        // A deliberately named empty session stays listed.
        backend
            .claim_session_agent_alias("gw_named", "default")
            .unwrap();
        backend.set_session_name("gw_named", "Scratch").unwrap();
        // A first turn still running has no persisted messages yet.
        backend
            .claim_session_agent_alias("gw_running", "default")
            .unwrap();
        backend
            .set_session_state("gw_running", "running", Some("t1"))
            .unwrap();
        backend
            .append("gw_used", &zeroclaw_providers::ChatMessage::user("hello"))
            .unwrap();
        backend
            .set_session_agent_alias("gw_used", "default")
            .unwrap();

        let state = test_state_with_session_backend(
            zeroclaw_config::schema::Config::default(),
            backend.clone(),
        );
        let response = handle_api_sessions_list(State(state), HeaderMap::new())
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        let mut ids: Vec<String> = json["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["session_id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        assert_eq!(ids, ["named", "running", "used"]);
    }

    #[tokio::test]
    async fn session_message_post_persists_and_broadcasts_to_session() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let mut rx = state.event_tx.subscribe();

        let response = handle_api_session_message_post(
            State(state.clone()),
            HeaderMap::new(),
            Path("operator-1".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "deploy finished"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "ok");
        assert_eq!(json["session_id"], "operator-1");
        assert_eq!(json["message"]["role"], "assistant");
        assert_eq!(json["message"]["content"], "deploy finished");
        assert!(json.get("message_count").is_none());

        let messages = backend.load("gw_operator-1");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].content, "deploy finished");

        let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("broadcast event")
            .expect("broadcast value");
        assert_eq!(event["type"], "message");
        assert_eq!(event["session_id"], "operator-1");
        assert_eq!(event["role"], "assistant");
        assert_eq!(event["content"], "deploy finished");

        let history = state.event_buffer.snapshot();
        assert!(
            history.is_empty(),
            "session-scoped chat messages stay out of global event history"
        );
    }

    #[tokio::test]
    async fn session_message_post_rejects_empty_content() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let state = test_state_with_session_backend(config, backend);

        let response = handle_api_session_message_post(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "   "
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let json = response_json(response).await;
        assert_eq!(json["error"], "content is required");
    }

    #[tokio::test]
    async fn session_message_post_rejects_unknown_session_without_creating_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let state = test_state_with_session_backend(config, backend.clone());

        let response = handle_api_session_message_post(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "deploy finished"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let json = response_json(response).await;
        assert_eq!(json["error"], "Session not found");
        assert!(backend.load("gw_operator-1").is_empty());
    }

    #[tokio::test]
    async fn session_message_post_waits_for_session_queue_before_append() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let session_guard = state.session_queue.acquire("gw_operator-1").await.unwrap();

        let response_fut = handle_api_session_message_post(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "queued notification"
                }))
                .expect("body should deserialize"),
            ),
        );
        tokio::pin!(response_fut);

        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut response_fut)
                .await
                .is_err(),
            "POST should wait behind the active session queue guard"
        );
        assert_eq!(backend.load("gw_operator-1").len(), 1);

        drop(session_guard);
        let response = tokio::time::timeout(Duration::from_secs(1), response_fut)
            .await
            .expect("queued POST should complete")
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let messages = backend.load("gw_operator-1");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "queued notification");
    }

    #[tokio::test]
    async fn session_message_post_does_not_recreate_a_session_deleted_while_queued() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let session_guard = state.session_queue.acquire("gw_operator-1").await.unwrap();

        let response_fut = handle_api_session_message_post(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "stale queued notification"
                }))
                .expect("body should deserialize"),
            ),
        );
        tokio::pin!(response_fut);

        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut response_fut)
                .await
                .is_err(),
            "POST should be queued before deletion"
        );
        assert!(backend.delete_session("gw_operator-1").unwrap());
        drop(session_guard);

        let response = tokio::time::timeout(Duration::from_secs(1), response_fut)
            .await
            .expect("queued POST should complete")
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!backend.session_exists("gw_operator-1"));
        assert!(backend.load("gw_operator-1").is_empty());
    }

    #[tokio::test]
    async fn session_message_post_does_not_append_to_a_same_id_successor_after_delete() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("predecessor"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let session_guard = state.session_queue.acquire("gw_operator-1").await.unwrap();

        let response_fut = handle_api_session_message_post(
            State(state.clone()),
            HeaderMap::new(),
            Path("operator-1".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "stale queued notification"
                }))
                .expect("body should deserialize"),
            ),
        );
        tokio::pin!(response_fut);

        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut response_fut)
                .await
                .is_err(),
            "POST should be queued before the lifecycle changes"
        );
        assert!(backend.delete_session("gw_operator-1").unwrap());
        state.session_queue.invalidate("gw_operator-1").await;
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("successor"),
            )
            .unwrap();
        drop(session_guard);

        let response = tokio::time::timeout(Duration::from_secs(1), response_fut)
            .await
            .expect("queued POST should complete")
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let messages = backend.load("gw_operator-1");
        assert_eq!(messages.len(), 1, "the successor must remain untouched");
        assert_eq!(messages[0].content, "successor");
    }

    #[tokio::test]
    async fn session_message_post_rejects_same_key_successor_without_queue_invalidation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        let key = "rpc_test-session";
        backend
            .append(
                key,
                &zeroclaw_providers::ChatMessage::assistant("predecessor"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let session_guard = state.session_queue.acquire(key).await.unwrap();
        let response_fut = handle_api_session_message_post(
            State(state),
            HeaderMap::new(),
            Path(key.to_string()),
            Json(
                serde_json::from_value(serde_json::json!({
                    "content": "stale queued notification"
                }))
                .unwrap(),
            ),
        );
        tokio::pin!(response_fut);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut response_fut)
                .await
                .is_err()
        );
        assert!(backend.delete_session(key).unwrap());
        backend
            .append(
                key,
                &zeroclaw_providers::ChatMessage::assistant("successor"),
            )
            .unwrap();
        drop(session_guard);

        let response = tokio::time::timeout(Duration::from_secs(1), response_fut)
            .await
            .expect("queued POST should complete")
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let messages = backend.load(key);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "successor");
    }

    #[tokio::test]
    async fn session_delete_refuses_sqlite_reset_successor_while_queued() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        let other = zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap();
        let key = "gw_reset-successor";
        backend
            .append(key, &zeroclaw_providers::ChatMessage::user("old"))
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let before = state.session_queue.lifecycle_generation(key).await;
        let guard = state.session_queue.acquire(key).await.unwrap();
        let delete = handle_api_session_delete(
            State(state.clone()),
            HeaderMap::new(),
            Path("reset-successor".to_string()),
        );
        tokio::pin!(delete);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut delete)
                .await
                .is_err()
        );
        other.reset_session(key).unwrap();
        other
            .append(key, &zeroclaw_providers::ChatMessage::user("successor"))
            .unwrap();
        other
            .set_session_prompt(key, "task", "successor prompt")
            .unwrap();
        drop(guard);
        let response = tokio::time::timeout(Duration::from_secs(5), delete)
            .await
            .unwrap()
            .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(backend.load(key)[0].content, "successor");
        assert_eq!(backend.list_session_prompts(key).unwrap().len(), 1);
        assert_eq!(state.session_queue.lifecycle_generation(key).await, before);
    }

    #[tokio::test]
    async fn session_delete_finishes_fencing_after_http_request_is_dropped() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        let key = "gw_http-delete-disconnect";
        backend
            .append(
                key,
                &zeroclaw_providers::ChatMessage::assistant("predecessor"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let lifecycle_before = state.session_queue.lifecycle_generation(key).await;
        let transcript_before = state.session_queue.transcript_generation(key);
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *DELETE_COMMIT_TEST_PAUSE.lock().unwrap() =
            Some((key.into(), arrived.clone(), release.clone()));
        let request_state = state.clone();
        let request = zeroclaw_spawn::spawn!(async move {
            handle_api_session_delete(
                State(request_state),
                HeaderMap::new(),
                Path("http-delete-disconnect".to_string()),
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), arrived.notified())
            .await
            .unwrap();
        assert!(
            !backend.session_exists(key),
            "storage must be committed before cancellation"
        );
        request.abort();
        assert!(matches!(request.await, Err(error) if error.is_cancelled()));
        release.notify_one();
        let _successor_permit =
            tokio::time::timeout(Duration::from_secs(5), state.session_queue.acquire(key))
                .await
                .expect("settlement must release its permit")
                .unwrap();
        assert_ne!(
            state.session_queue.lifecycle_generation(key).await,
            lifecycle_before
        );
        assert_ne!(
            state.session_queue.transcript_generation(key),
            transcript_before
        );
    }

    #[tokio::test]
    async fn session_delete_does_not_remove_a_same_id_successor_after_queue_wait() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("predecessor"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let session_guard = state.session_queue.acquire("gw_operator-1").await.unwrap();

        let delete_fut = handle_api_session_delete(
            State(state.clone()),
            HeaderMap::new(),
            Path("operator-1".to_string()),
        );
        tokio::pin!(delete_fut);

        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut delete_fut)
                .await
                .is_err(),
            "DELETE should be queued behind the lifecycle guard"
        );
        assert!(backend.delete_session("gw_operator-1").unwrap());
        state.session_queue.invalidate("gw_operator-1").await;
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("successor"),
            )
            .unwrap();
        drop(session_guard);

        let response = tokio::time::timeout(Duration::from_secs(1), delete_fut)
            .await
            .expect("queued DELETE should finish")
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let messages = backend.load("gw_operator-1");
        assert_eq!(messages.len(), 1, "the successor must remain intact");
        assert_eq!(messages[0].content, "successor");
    }

    #[tokio::test]
    async fn stale_session_delete_cannot_cancel_a_same_id_successor_turn() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let session_key = "gw_operator-1";
        let predecessor_generation = 4;
        let successor_generation = predecessor_generation + 1;
        let successor_token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                session_key.to_string(),
                crate::GatewayCancellationEntry {
                    session_key: session_key.to_string(),
                    generation: successor_generation,
                    token: Arc::new(successor_token.clone()),
                },
            );

        let stale =
            signal_gateway_deletion_at_generation(&state, session_key, predecessor_generation);
        assert!(
            !stale.cancelled_active_turn,
            "a stale DELETE must not find the successor token"
        );
        drop(stale);
        assert!(
            !successor_token.is_cancelled(),
            "a stale DELETE must not cancel the same-ID successor"
        );

        let active =
            signal_gateway_deletion_at_generation(&state, session_key, successor_generation);
        assert!(active.cancelled_active_turn);
        assert!(successor_token.is_cancelled());
    }

    #[test]
    fn session_delete_retains_generation_latches_out_of_order() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let session_key = "gw_operator-1";
        let predecessor_generation = 4;
        let successor_generation = predecessor_generation + 1;

        let predecessor =
            signal_gateway_deletion_at_generation(&state, session_key, predecessor_generation);
        assert!(
            state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .pending_deletions()
                .get(session_key)
                .is_some_and(|generations| generations.contains_key(&predecessor_generation))
        );

        let successor =
            signal_gateway_deletion_at_generation(&state, session_key, successor_generation);
        assert!(
            state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .pending_deletions()
                .get(session_key)
                .is_some_and(|generations| {
                    generations.contains_key(&predecessor_generation)
                        && generations.contains_key(&successor_generation)
                }),
            "a successor DELETE must retain a stale predecessor latch"
        );

        drop(predecessor);
        assert!(
            state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .pending_deletions()
                .get(session_key)
                .is_some_and(|generations| generations.contains_key(&successor_generation)),
            "the predecessor guard must not clear the successor latch"
        );

        let late_predecessor =
            signal_gateway_deletion_at_generation(&state, session_key, predecessor_generation);
        assert!(
            state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .pending_deletions()
                .get(session_key)
                .is_some_and(|generations| {
                    generations.contains_key(&predecessor_generation)
                        && generations.contains_key(&successor_generation)
                }),
            "an out-of-order stale DELETE must not overwrite the successor latch"
        );
        drop(late_predecessor);

        drop(successor);
        assert!(
            !state
                .cancel_tokens
                .lock()
                .expect("cancel_tokens lock")
                .pending_deletions()
                .contains_key(session_key)
        );
    }

    #[test]
    fn resolve_gateway_session_key_accepts_full_key_and_display_id() {
        let none = |_key: &str| false;
        assert_eq!(
            resolve_gateway_session_key("operator-1", none),
            "gw_operator-1"
        );
        assert_eq!(
            resolve_gateway_session_key("gw_operator-1", none),
            "gw_operator-1"
        );
        // Underscore-bearing display ids must still map into the gw_ namespace
        // when no exact key exists (punctuation is not a session namespace).
        assert_eq!(
            resolve_gateway_session_key("team_alpha", none),
            "gw_team_alpha"
        );

        let gateway_only = |key: &str| key == "gw_team_alpha";
        assert_eq!(
            resolve_gateway_session_key("team_alpha", gateway_only),
            "gw_team_alpha"
        );
        assert_eq!(
            resolve_gateway_session_key("gw_team_alpha", gateway_only),
            "gw_team_alpha"
        );

        let channel_only = |key: &str| key == "discord.clamps_room";
        assert_eq!(
            resolve_gateway_session_key("discord.clamps_room", channel_only),
            "discord.clamps_room"
        );

        // Exact match wins when both the bare id and gw_ form exist.
        let both = |key: &str| key == "team_alpha" || key == "gw_team_alpha";
        assert_eq!(
            resolve_gateway_session_key("team_alpha", both),
            "team_alpha"
        );

        let legacy_dotted = |key: &str| key == "gw_team.alpha";
        assert_eq!(
            resolve_gateway_session_key("team.alpha", legacy_dotted),
            "gw_team.alpha",
            "existing raw gateway keys remain addressable"
        );
        assert_eq!(
            resolve_gateway_session_key("team.alpha", none),
            "gw_team_alpha",
            "new dotted display ids use the canonical sanitized gateway key"
        );
    }

    #[test]
    fn resolve_gateway_cancel_key_accepts_display_and_full_ids_without_collisions() {
        let dotted = |key: &str| key == "gw_team.alpha";
        assert_eq!(
            resolve_gateway_cancel_key("team.alpha", dotted),
            Some("gw_team.alpha".to_string())
        );
        assert_eq!(
            resolve_gateway_cancel_key("gw_team.alpha", dotted),
            Some("gw_team.alpha".to_string())
        );

        let both = |key: &str| key == "gw_team.alpha" || key == "gw_team_alpha";
        assert_eq!(
            resolve_gateway_cancel_key("team.alpha", both),
            Some("gw_team.alpha".to_string()),
            "dotted display ids must retain their raw cancellation identity"
        );
        assert_eq!(
            resolve_gateway_cancel_key("team_alpha", both),
            Some("gw_team_alpha".to_string()),
            "underscored display ids must not collide with dotted ids"
        );
    }

    #[test]
    fn gateway_display_session_id_strips_gw_prefix() {
        assert_eq!(gateway_display_session_id("gw_operator-1"), "operator-1");
        assert_eq!(gateway_display_session_id("gw_team_alpha"), "team_alpha");
        assert_eq!(
            gateway_display_session_id("discord.clamps_room"),
            "discord.clamps_room"
        );
    }

    #[tokio::test]
    async fn session_abort_accepts_full_session_key_from_sessions_list() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let session_key = "gw_operator-1".to_string();
        let token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                session_key.clone(),
                crate::GatewayCancellationEntry {
                    session_key: session_key.clone(),
                    generation: 0,
                    token: Arc::new(token.clone()),
                },
            );

        // Same id GET /api/sessions advertises as session_key for abort.
        let response = handle_api_session_abort(State(state), HeaderMap::new(), Path(session_key))
            .await
            .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(
            json["status"], "aborted",
            "full session_key must abort; doubled gw_ prefix yields no_active_response"
        );
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn session_abort_still_accepts_display_session_id() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_operator-1".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_operator-1".to_string(),
                    generation: 0,
                    token: Arc::new(token.clone()),
                },
            );

        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "aborted");
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn session_abort_accepts_underscore_display_session_id() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_team_alpha".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_team_alpha".to_string(),
                    generation: 0,
                    token: Arc::new(token.clone()),
                },
            );

        // List contract: session_id=team_alpha, session_key=gw_team_alpha.
        // Treating "_" as "already a full key" would miss this cancel token.
        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("team_alpha".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(
            json["status"], "aborted",
            "underscore display ids must resolve to gw_ + id, not the bare id"
        );
        assert!(token.is_cancelled());
    }

    /// A backend that keeps one row's state in memory, so the abort route can
    /// be exercised without a SQLite file.
    struct StateOnlyBackend {
        /// The single stored row. Kept keyed so `session_exists` answers like a
        /// real backend: the abort route resolves a display id against stored
        /// keys, and a stand-in that claims every key exists would resolve it
        /// past the row it is meant to test.
        state: std::sync::Mutex<Option<(String, zeroclaw_infra::session_backend::SessionState)>>,
    }

    impl StateOnlyBackend {
        fn with_state(state: &str) -> Self {
            Self::with_state_at("gw_operator-1", state)
        }

        fn with_state_at(key: &str, state: &str) -> Self {
            Self {
                state: std::sync::Mutex::new(Some((
                    key.to_string(),
                    zeroclaw_infra::session_backend::SessionState {
                        state: state.to_string(),
                        turn_id: Some("turn-1".to_string()),
                        turn_started_at: None,
                    },
                ))),
            }
        }

        fn state(&self) -> String {
            self.state
                .lock()
                .expect("state lock")
                .as_ref()
                .expect("row still exists")
                .1
                .state
                .clone()
        }

        fn turn_id(&self) -> Option<String> {
            self.state
                .lock()
                .expect("state lock")
                .as_ref()
                .expect("row still exists")
                .1
                .turn_id
                .clone()
        }
    }

    impl zeroclaw_infra::session_backend::SessionBackend for StateOnlyBackend {
        fn load(&self, _session_key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            Vec::new()
        }
        fn append(
            &self,
            _session_key: &str,
            _message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            Ok(())
        }
        fn remove_last(&self, _session_key: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
        fn session_exists(&self, session_key: &str) -> bool {
            self.state
                .lock()
                .expect("state lock")
                .as_ref()
                .is_some_and(|(key, _)| key == session_key)
        }
        fn get_session_state(
            &self,
            session_key: &str,
        ) -> std::io::Result<Option<zeroclaw_infra::session_backend::SessionState>> {
            Ok(self
                .state
                .lock()
                .expect("state lock")
                .as_ref()
                .filter(|(key, _)| key == session_key)
                .map(|(_, stored)| stored.clone()))
        }
        fn set_session_state(
            &self,
            session_key: &str,
            state: &str,
            turn_id: Option<&str>,
        ) -> std::io::Result<()> {
            if let Some((key, stored)) = self.state.lock().expect("state lock").as_mut()
                && key == session_key
            {
                stored.state = state.to_string();
                stored.turn_id = turn_id.map(str::to_owned);
            }
            Ok(())
        }
        fn settle_stale_session_state(
            &self,
            session_key: &str,
            observed_turn_id: Option<&str>,
        ) -> std::io::Result<zeroclaw_infra::session_backend::StaleSettlement> {
            // Mirror the SQLite predicate: only the observed turn is cleared.
            let mut guard = self.state.lock().expect("state lock");
            let Some((key, stored)) = guard.as_mut() else {
                return Ok(zeroclaw_infra::session_backend::StaleSettlement::Superseded);
            };
            if key != session_key
                || stored.state != "running"
                || stored.turn_id.as_deref() != observed_turn_id
            {
                return Ok(zeroclaw_infra::session_backend::StaleSettlement::Superseded);
            }
            stored.state = "idle".to_string();
            stored.turn_id = None;
            Ok(zeroclaw_infra::session_backend::StaleSettlement::Settled)
        }
    }

    #[tokio::test]
    async fn session_abort_settles_a_stale_running_row() {
        // No turn is registered, but the row still says `running`: the
        // terminal state write of an earlier turn was lost. Stop must clear it
        // rather than answer `no_active_response` and leave every reader
        // locked until the next start recovers the row.
        let backend = std::sync::Arc::new(StateOnlyBackend::with_state("running"));
        let state = AppState {
            session_backend: Some(backend.clone()),
            ..test_state(zeroclaw_config::schema::Config::default())
        };

        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "aborted");
        assert_eq!(backend.state(), "idle", "the stale running row is cleared");
    }

    #[tokio::test]
    async fn session_abort_leaves_an_idle_row_alone() {
        let backend = std::sync::Arc::new(StateOnlyBackend::with_state("idle"));
        let state = AppState {
            session_backend: Some(backend.clone()),
            ..test_state(zeroclaw_config::schema::Config::default())
        };

        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
        )
        .await
        .into_response();

        let json = response_json(response).await;
        assert_eq!(json["status"], "no_active_response");
        assert_eq!(backend.state(), "idle");
    }

    #[tokio::test]
    async fn session_abort_does_not_settle_a_row_whose_turn_is_registered() {
        // A live turn owns its row: the abort cancels it and leaves the state
        // write to the turn, which is what clears `running` when it ends.
        let backend = std::sync::Arc::new(StateOnlyBackend::with_state("running"));
        let state = AppState {
            session_backend: Some(backend.clone()),
            ..test_state(zeroclaw_config::schema::Config::default())
        };
        let token = tokio_util::sync::CancellationToken::new();
        crate::register_cancel_token(
            &state.cancel_tokens,
            "gw_operator-1",
            "gw_operator-1",
            0,
            Arc::new(token.clone()),
        );

        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
        )
        .await
        .into_response();

        let json = response_json(response).await;
        assert_eq!(json["status"], "aborted");
        assert!(token.is_cancelled());
        assert_eq!(
            backend.state(),
            "running",
            "the running turn, not the abort route, ends the turn's state"
        );
    }

    /// A backend that admits a new turn exactly between the stale check and the
    /// settlement, which is the interleaving the ownership check has to survive.
    struct AdmissionRaceBackend {
        inner: StateOnlyBackend,
        key: &'static str,
        registry: Arc<std::sync::Mutex<crate::GatewayCancellationRegistry>>,
    }

    impl zeroclaw_infra::session_backend::SessionBackend for AdmissionRaceBackend {
        fn load(&self, key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
            self.inner.load(key)
        }
        fn append(
            &self,
            key: &str,
            message: &zeroclaw_providers::ChatMessage,
        ) -> std::io::Result<()> {
            self.inner.append(key, message)
        }
        fn remove_last(&self, key: &str) -> std::io::Result<bool> {
            self.inner.remove_last(key)
        }
        fn list_sessions(&self) -> Vec<String> {
            self.inner.list_sessions()
        }
        fn session_exists(&self, key: &str) -> bool {
            self.inner.session_exists(key)
        }
        fn get_session_state(
            &self,
            key: &str,
        ) -> std::io::Result<Option<zeroclaw_infra::session_backend::SessionState>> {
            assert!(
                self.registry.try_lock().is_ok(),
                "DELETE takes storage first"
            );
            self.inner.get_session_state(key)
        }
        fn settle_stale_session_state(
            &self,
            session_key: &str,
            observed_turn_id: Option<&str>,
        ) -> std::io::Result<zeroclaw_infra::session_backend::StaleSettlement> {
            // The caller already observed `turn-1`; a new gateway turn is
            // admitted and publishes its own id right here, before the write.
            assert!(
                self.registry.try_lock().is_ok(),
                "DELETE takes storage first"
            );
            self.inner
                .set_session_state(self.key, "running", Some("turn-2"))?;
            self.inner
                .settle_stale_session_state(session_key, observed_turn_id)
        }
    }

    #[tokio::test]
    async fn session_abort_leaves_a_turn_admitted_after_the_stale_check() {
        // A turn can be admitted between the read of the row and the settlement.
        // Settlement matches on the observed turn id, so the row the new turn
        // published keeps its state instead of being closed by the abort.
        let mut state = test_state(zeroclaw_config::schema::Config::default());
        let backend = std::sync::Arc::new(AdmissionRaceBackend {
            inner: StateOnlyBackend::with_state("running"),
            key: "gw_operator-1",
            registry: Arc::clone(&state.cancel_tokens),
        });
        state.session_backend = Some(backend.clone());

        let settled = settle_stale_running_state(&state, "operator-1");

        assert!(!settled, "an abort must not claim a turn it did not stop");
        assert_eq!(backend.inner.state(), "running");
        assert_eq!(
            backend.inner.turn_id().as_deref(),
            Some("turn-2"),
            "the newer turn keeps ownership of the row"
        );
    }

    #[tokio::test]
    async fn session_abort_leaves_an_rpc_owned_row_alone() {
        // The provider treats `rpc_x`, `gw_x` and `x` as one durable session, so
        // a missing gateway cancel token does not prove an RPC turn is inactive.
        // A stored row owned by the RPC turn, not by a gateway turn.
        let backend =
            std::sync::Arc::new(StateOnlyBackend::with_state_at("rpc_operator-1", "running"));
        let state = AppState {
            session_backend: Some(backend.clone()),
            ..test_state(zeroclaw_config::schema::Config::default())
        };

        let settled = settle_stale_running_state(&state, "rpc_operator-1");

        assert!(!settled, "a gateway abort does not settle an RPC row");
        assert_eq!(backend.state(), "running");
    }

    #[tokio::test]
    async fn session_abort_does_not_report_success_when_settlement_fails() {
        // A failed settlement leaves the row for the next attempt; answering
        // `aborted` here would tell the operator the session stopped.
        struct UnsupportedBackend(StateOnlyBackend);
        impl zeroclaw_infra::session_backend::SessionBackend for UnsupportedBackend {
            fn load(&self, key: &str) -> Vec<zeroclaw_providers::ChatMessage> {
                self.0.load(key)
            }
            fn append(
                &self,
                key: &str,
                message: &zeroclaw_providers::ChatMessage,
            ) -> std::io::Result<()> {
                self.0.append(key, message)
            }
            fn remove_last(&self, key: &str) -> std::io::Result<bool> {
                self.0.remove_last(key)
            }
            fn list_sessions(&self) -> Vec<String> {
                self.0.list_sessions()
            }
            fn session_exists(&self, key: &str) -> bool {
                self.0.session_exists(key)
            }
            fn get_session_state(
                &self,
                key: &str,
            ) -> std::io::Result<Option<zeroclaw_infra::session_backend::SessionState>>
            {
                self.0.get_session_state(key)
            }
            // No `settle_stale_session_state` override: the default reports
            // `Unsupported`, as a backend that cannot express the condition does.
        }
        let backend =
            std::sync::Arc::new(UnsupportedBackend(StateOnlyBackend::with_state("running")));
        let state = AppState {
            session_backend: Some(backend.clone()),
            ..test_state(zeroclaw_config::schema::Config::default())
        };

        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("operator-1".to_string()),
        )
        .await
        .into_response();

        let json = response_json(response).await;
        assert_eq!(json["status"], "no_active_response");
        assert_eq!(
            backend.0.state(),
            "running",
            "an unsettled row stays running"
        );
    }

    #[tokio::test]
    async fn session_abort_accepts_dotted_display_session_id() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_team.alpha".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_team.alpha".to_string(),
                    generation: 0,
                    token: Arc::new(token.clone()),
                },
            );

        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("team.alpha".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "aborted");
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn session_abort_accepts_full_dotted_session_key() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_team.alpha".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_team.alpha".to_string(),
                    generation: 0,
                    token: Arc::new(token.clone()),
                },
            );

        let response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("gw_team.alpha".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "aborted");
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn session_abort_keeps_dotted_and_underscored_ids_separate() {
        let state = test_state(zeroclaw_config::schema::Config::default());
        let dotted_token = tokio_util::sync::CancellationToken::new();
        let underscored_token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_team.alpha".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_team.alpha".to_string(),
                    generation: 0,
                    token: Arc::new(dotted_token.clone()),
                },
            );
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_team_alpha".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_team_alpha".to_string(),
                    generation: 0,
                    token: Arc::new(underscored_token.clone()),
                },
            );

        let dotted_response = handle_api_session_abort(
            State(state.clone()),
            HeaderMap::new(),
            Path("team.alpha".to_string()),
        )
        .await
        .into_response();
        assert_eq!(dotted_response.status(), StatusCode::OK);
        assert_eq!(response_json(dotted_response).await["status"], "aborted");
        assert!(dotted_token.is_cancelled());
        assert!(
            !underscored_token.is_cancelled(),
            "aborting team.alpha must not cancel team_alpha"
        );

        let underscored_response = handle_api_session_abort(
            State(state),
            HeaderMap::new(),
            Path("team_alpha".to_string()),
        )
        .await
        .into_response();
        assert_eq!(underscored_response.status(), StatusCode::OK);
        assert_eq!(
            response_json(underscored_response).await["status"],
            "aborted"
        );
        assert!(underscored_token.is_cancelled());
    }

    #[tokio::test]
    async fn session_delete_full_key_preserves_other_prefixed_rows() {
        for (raw, doubled) in [(true, false), (false, true), (true, true)] {
            let tmp = tempfile::TempDir::new().unwrap();
            let config = zeroclaw_config::schema::Config {
                data_dir: tmp.path().join("workspace"),
                config_path: tmp.path().join("config.toml"),
                ..zeroclaw_config::schema::Config::default()
            };
            std::fs::create_dir_all(&config.data_dir).unwrap();
            let backend: Arc<dyn SessionBackend> =
                Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
            for (exists, key) in [(raw, "gw_alpha"), (doubled, "gw_gw_alpha")] {
                if exists {
                    backend
                        .append(key, &zeroclaw_providers::ChatMessage::assistant("saved"))
                        .unwrap();
                }
            }
            let state = test_state_with_session_backend(config, backend.clone());
            let response = handle_api_session_delete(
                State(state),
                HeaderMap::new(),
                Path("gw_alpha".to_string()),
            )
            .await
            .into_response();
            assert_eq!(
                response.status(),
                if raw {
                    StatusCode::OK
                } else {
                    StatusCode::NOT_FOUND
                }
            );
            assert!(!backend.session_exists("gw_alpha"));
            assert_eq!(backend.session_exists("gw_gw_alpha"), doubled);
        }
    }

    #[tokio::test]
    async fn session_delete_refuses_lossy_jsonl_gateway_identity() {
        for requested in ["team.alpha", "gw_team_alpha"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let config = zeroclaw_config::schema::Config {
                data_dir: tmp.path().join("workspace"),
                config_path: tmp.path().join("config.toml"),
                ..zeroclaw_config::schema::Config::default()
            };
            std::fs::create_dir_all(&config.data_dir).unwrap();
            let backend: Arc<dyn SessionBackend> =
                Arc::new(zeroclaw_infra::session_store::SessionStore::new(tmp.path()).unwrap());
            backend
                .append(
                    "gw_team_alpha",
                    &zeroclaw_providers::ChatMessage::assistant("existing"),
                )
                .unwrap();
            let state = test_state_with_session_backend(config, backend.clone());
            let dotted = tokio_util::sync::CancellationToken::new();
            let normalized = tokio_util::sync::CancellationToken::new();
            {
                let mut tokens = state.cancel_tokens.lock().unwrap();
                for (lookup, queue, token) in [
                    ("gw_team.alpha", "gw_team.alpha", &dotted),
                    ("gw_team_alpha", "gw_team_alpha", &normalized),
                ] {
                    tokens.insert(
                        lookup.to_string(),
                        crate::GatewayCancellationEntry {
                            session_key: queue.to_string(),
                            generation: 0,
                            token: Arc::new(token.clone()),
                        },
                    );
                }
            }
            let response = handle_api_session_delete(
                State(state),
                HeaderMap::new(),
                Path(requested.to_string()),
            )
            .await
            .into_response();
            assert_eq!(response.status(), StatusCode::CONFLICT);
            assert!(!dotted.is_cancelled());
            assert!(!normalized.is_cancelled());
            assert!(backend.session_exists("gw_team_alpha"));
        }
    }

    #[tokio::test]
    async fn session_delete_cancels_full_dotted_session_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_team.alpha",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_team.alpha".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_team.alpha".to_string(),
                    generation: 0,
                    token: Arc::new(token.clone()),
                },
            );

        let response = handle_api_session_delete(
            State(state),
            HeaderMap::new(),
            Path("gw_team.alpha".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(token.is_cancelled());
        assert!(
            !backend.session_exists("gw_team.alpha"),
            "deletion must target the persisted dotted session key"
        );
    }

    #[tokio::test]
    async fn session_delete_cancels_raw_dotted_turn_for_sanitized_persistence_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        // This is the persistence identity used by the streamed webhook
        // path. The live cancellation identity must remain the raw dotted
        // display id, so deletion has to resolve the two independently.
        backend
            .append(
                "gw_team_alpha",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let token = tokio_util::sync::CancellationToken::new();
        state
            .cancel_tokens
            .lock()
            .expect("cancel_tokens lock")
            .insert(
                "gw_team.alpha".to_string(),
                crate::GatewayCancellationEntry {
                    session_key: "gw_team_alpha".to_string(),
                    generation: 0,
                    token: Arc::new(token.clone()),
                },
            );

        let response = handle_api_session_delete(
            State(state),
            HeaderMap::new(),
            Path("team.alpha".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            token.is_cancelled(),
            "deletion must cancel the raw dotted turn even when persistence is sanitized"
        );
        assert!(!backend.session_exists("gw_team_alpha"));
    }

    #[tokio::test]
    async fn session_delete_preserves_a_distinct_dotted_session_and_turn() {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        for key in ["gw_team.alpha", "gw_team_alpha"] {
            backend
                .append(key, &zeroclaw_providers::ChatMessage::assistant("existing"))
                .unwrap();
        }
        let state = test_state_with_session_backend(
            zeroclaw_config::schema::Config::default(),
            Arc::clone(&backend),
        );
        let dotted = Arc::new(tokio_util::sync::CancellationToken::new());
        let underscored = Arc::new(tokio_util::sync::CancellationToken::new());
        for (key, token) in [
            ("gw_team.alpha", Arc::clone(&dotted)),
            ("gw_team_alpha", Arc::clone(&underscored)),
        ] {
            crate::register_cancel_token(&state.cancel_tokens, key, key, 0, token);
        }

        let response = handle_api_session_delete(
            State(state),
            HeaderMap::new(),
            Path("team_alpha".to_string()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(underscored.is_cancelled());
        assert!(!dotted.is_cancelled());
        assert!(!backend.session_exists("gw_team_alpha"));
        assert!(backend.session_exists("gw_team.alpha"));
        assert_eq!(backend.load("gw_team.alpha").len(), 1);
    }

    #[tokio::test]
    async fn session_message_post_accepts_full_session_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let mut rx = state.event_tx.subscribe();

        let response = handle_api_session_message_post(
            State(state),
            HeaderMap::new(),
            Path("gw_operator-1".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "via session_key"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "ok");
        assert_eq!(
            json["session_id"], "operator-1",
            "API response should use the display session id"
        );
        let messages = backend.load("gw_operator-1");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "via session_key");

        let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("broadcast event")
            .expect("broadcast value");
        assert_eq!(event["type"], "message");
        assert_eq!(
            event["session_id"], "operator-1",
            "broadcast must use display id so the WS filter accepts it"
        );
        assert_eq!(event["content"], "via session_key");
    }

    #[tokio::test]
    async fn session_message_post_accepts_underscore_display_session_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_team_alpha",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());
        let mut rx = state.event_tx.subscribe();

        let response = handle_api_session_message_post(
            State(state),
            HeaderMap::new(),
            Path("team_alpha".to_string()),
            Json(
                serde_json::from_value::<SessionMessagePostBody>(serde_json::json!({
                    "content": "underscore display id"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let messages = backend.load("gw_team_alpha");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "underscore display id");

        let event = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("broadcast event")
            .expect("broadcast value");
        assert_eq!(event["session_id"], "team_alpha");
    }

    #[tokio::test]
    async fn session_rename_accepts_full_session_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_operator-1",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend.clone());

        let response = handle_api_session_rename(
            State(state),
            HeaderMap::new(),
            Path("gw_operator-1".to_string()),
            Json(serde_json::json!({ "name": "ops" })),
        )
        .await
        .into_response();

        // Master doubles the prefix (`gw_gw_operator-1`) and returns 404.
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["name"], "ops");
        assert!(
            backend.list_sessions().iter().any(|k| k == "gw_operator-1"),
            "rename must target the real session key, not a doubled gw_ prefix"
        );
    }

    #[tokio::test]
    async fn session_rename_accepts_underscore_display_session_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let backend: Arc<dyn SessionBackend> = Arc::new(SessionStore::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_team_alpha",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        let state = test_state_with_session_backend(config, backend);

        let response = handle_api_session_rename(
            State(state),
            HeaderMap::new(),
            Path("team_alpha".to_string()),
            Json(serde_json::json!({ "name": "alpha desk" })),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["name"], "alpha desk");
    }

    #[tokio::test]
    async fn session_state_accepts_full_session_key_and_underscore_display_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        // File SessionStore does not persist turn state; SQLite does.
        let backend: Arc<dyn SessionBackend> =
            Arc::new(SqliteSessionBackend::new(tmp.path()).unwrap());
        backend
            .append(
                "gw_team_alpha",
                &zeroclaw_providers::ChatMessage::assistant("existing"),
            )
            .unwrap();
        backend
            .set_session_state("gw_team_alpha", "running", Some("turn-1"))
            .unwrap();
        let state = test_state_with_session_backend(config, backend);

        let full_key_response = handle_api_session_state(
            State(state.clone()),
            HeaderMap::new(),
            Path("gw_team_alpha".to_string()),
        )
        .await
        .into_response();
        assert_eq!(full_key_response.status(), StatusCode::OK);
        let full_key_json = response_json(full_key_response).await;
        assert_eq!(full_key_json["state"], "running");
        assert_eq!(full_key_json["turn_id"], "turn-1");

        let display_response = handle_api_session_state(
            State(state),
            HeaderMap::new(),
            Path("team_alpha".to_string()),
        )
        .await
        .into_response();
        assert_eq!(display_response.status(), StatusCode::OK);
        let display_json = response_json(display_response).await;
        assert_eq!(
            display_json["state"], "running",
            "state handler must accept underscore display ids from the sessions list"
        );
        assert_eq!(display_json["turn_id"], "turn-1");
    }

    #[tokio::test]
    async fn cron_add_refuses_alias_during_destructive_cleanup() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = with_test_agent(zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        });
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(config.clone());
        let mut cleanup = state.agent_lifecycle.begin_delete("test-agent").unwrap();
        cleanup.commit_destructive_mutation();
        // Downstream Rust callers can still construct the original public request.
        let body = || {
            Json(CronAddBody {
                agent: "test-agent".into(),
                name: None,
                schedule: "*/5 * * * *".into(),
                tz: None,
                command: Some("echo hello".into()),
                job_type: None,
                prompt: None,
                delivery: None,
                session_target: None,
                model: None,
                allowed_tools: None,
                delete_after_run: None,
                uses_memory: None,
                shell_output_format: None,
            })
        };
        let response = handle_api_cron_add(State(state.clone()), HeaderMap::new(), body())
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(
            zeroclaw_runtime::cron::list_jobs(&config)
                .unwrap()
                .is_empty()
        );
        drop(cleanup);
        let response = handle_api_cron_add(State(state), HeaderMap::new(), body())
            .await
            .into_response();
        let result = response_json(response).await;
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(result["job"]["enabled"], true);
        assert_eq!(zeroclaw_runtime::cron::list_jobs(&config).unwrap().len(), 1);
    }

    fn cron_add_state(tmp: &tempfile::TempDir) -> AppState {
        let config = with_test_agent(Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        });
        std::fs::create_dir_all(&config.data_dir).unwrap();
        test_state(config)
    }

    async fn post_cron_job(state: AppState, body: serde_json::Value) -> axum::response::Response {
        use tower::ServiceExt;

        axum::Router::new()
            .route("/api/cron", cron_add_route())
            .with_state(state)
            .oneshot(
                axum::http::Request::post("/api/cron")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn cron_api_add_persists_initial_enabled_state_for_both_job_types() {
        use zeroclaw_runtime::cron::{due_jobs, get_job_for_agent};

        let tmp = tempfile::TempDir::new().unwrap();
        let state = cron_add_state(&tmp);
        let config = state.config.read().clone();
        for (kind, field, text) in [
            ("agent", "prompt", "summarize"),
            ("shell", "command", "echo hi"),
        ] {
            for enabled in [Some(false), None, Some(true)] {
                let mut body = serde_json::json!({
                    "agent": "test-agent", "schedule": "*/5 * * * *", "job_type": kind,
                    (field): text,
                });
                if let Some(value) = enabled {
                    body["enabled"] = value.into();
                }
                let response = post_cron_job(state.clone(), body).await;
                assert_eq!(response.status(), StatusCode::OK);
                let json = response_json(response).await;
                let expected = enabled.unwrap_or(true);
                assert_eq!(json["job"]["enabled"], expected, "{kind} {enabled:?}");
                let id = json["job"]["id"].as_str().unwrap();
                let job = get_job_for_agent(&config, id, "test-agent").unwrap();
                assert_eq!(job.enabled, expected);
                let due = due_jobs(&config, job.next_run).unwrap();
                assert_eq!(due.iter().any(|candidate| candidate.id == id), expected);
                if !expected {
                    let patch =
                        serde_json::from_value(serde_json::json!({"enabled": true})).unwrap();
                    let response = handle_api_cron_patch(
                        State(state.clone()),
                        HeaderMap::new(),
                        Path(id.into()),
                        Json(patch),
                    )
                    .await
                    .into_response();
                    assert_eq!(response.status(), StatusCode::OK);
                    let resumed = get_job_for_agent(&config, id, "test-agent").unwrap();
                    assert!(resumed.enabled);
                    let due = due_jobs(&config, resumed.next_run).unwrap();
                    assert!(due.iter().any(|candidate| candidate.id == id));
                }
            }
        }
    }

    #[tokio::test]
    async fn cron_api_add_rejects_non_boolean_enabled_without_creating_a_job() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = cron_add_state(&tmp);
        for value in [
            serde_json::json!("false"),
            serde_json::json!(0),
            serde_json::Value::Null,
        ] {
            let body = serde_json::json!({
                "agent": "test-agent", "schedule": "*/5 * * * *", "command": "echo hi",
                "enabled": value,
            });
            let response = post_cron_job(state.clone(), body).await;
            assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert!(
            zeroclaw_runtime::cron::list_jobs(&state.config.read())
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cron_api_add_disabled_shell_job_still_checks_policy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state = cron_add_state(&tmp);
        state.publish_test_config(|config| {
            config
                .risk_profiles
                .get_mut("test-profile")
                .unwrap()
                .allowed_commands = vec!["touch".into()];
        });
        for (command, reason) in [
            ("unlisted-command", "blocked by security policy"),
            ("touch marker", "requires explicit approval"),
        ] {
            let body = serde_json::json!({
                "agent": "test-agent", "schedule": "*/5 * * * *", "command": command,
                "enabled": false,
            });
            let response = post_cron_job(state.clone(), body).await;
            let json = response_json(response).await;
            assert!(
                json["error"].as_str().is_some_and(|e| e.contains(reason)),
                "{json}"
            );
        }
        assert!(
            zeroclaw_runtime::cron::list_jobs(&state.config.read())
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cron_api_shell_roundtrip_includes_delivery() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let add_response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "test-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "command": "echo hello",
                    "delivery": {
                        "mode": "announce",
                        "channel": "discord",
                        "to": "1234567890",
                        "best_effort": true
                    }
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        let add_json = response_json(add_response).await;
        assert_eq!(add_json["status"], "ok");
        assert_eq!(add_json["job"]["delivery"]["mode"], "announce");
        assert_eq!(add_json["job"]["delivery"]["channel"], "discord");
        assert_eq!(add_json["job"]["delivery"]["to"], "1234567890");

        let list_response = handle_api_cron_list(State(state), HeaderMap::new())
            .await
            .into_response();
        let list_json = response_json(list_response).await;
        let jobs = list_json["jobs"].as_array().expect("jobs array");
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["delivery"]["mode"], "announce");
        assert_eq!(jobs[0]["delivery"]["channel"], "discord");
        assert_eq!(jobs[0]["delivery"]["to"], "1234567890");
    }

    #[tokio::test]
    async fn cron_api_accepts_agent_jobs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "agent-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "command": "ignored shell command",
                    "prompt": "summarize the latest logs"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        let json = response_json(response).await;
        assert_eq!(json["status"], "ok");

        let config = state.config.read().clone();
        let jobs = zeroclaw_runtime::cron::list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_type, zeroclaw_runtime::cron::JobType::Agent);
        assert_eq!(jobs[0].prompt.as_deref(), Some("summarize the latest logs"));
        assert_eq!(
            jobs[0].session_target,
            zeroclaw_runtime::cron::SessionTarget::Isolated
        );
    }

    #[tokio::test]
    async fn cron_api_agent_job_persists_session_target_main() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "main-session-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "prompt": "continue in the primary session",
                    "session_target": "main"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let config = state.config.read().clone();
        let jobs = zeroclaw_runtime::cron::list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].session_target,
            zeroclaw_runtime::cron::SessionTarget::Main
        );
    }

    #[tokio::test]
    async fn cron_api_agent_job_accepts_session_target_case_and_whitespace() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "main-session-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "prompt": "continue in the primary session",
                    "session_target": "  MAIN  "
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let jobs = zeroclaw_runtime::cron::list_jobs(&state.config.read().clone()).unwrap();
        assert_eq!(
            jobs[0].session_target,
            zeroclaw_runtime::cron::SessionTarget::Main
        );
    }

    #[tokio::test]
    async fn cron_api_agent_job_rejects_invalid_session_target_as_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "typo-session-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "prompt": "should not be created",
                    "session_target": "shared"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let json = response_json(response).await;
        let error = json["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("session_target"),
            "error should name the field, got {error}"
        );
        assert!(
            zeroclaw_runtime::cron::list_jobs(&state.config.read().clone())
                .unwrap()
                .is_empty(),
            "invalid session_target must not persist a job"
        );
    }

    #[tokio::test]
    async fn cron_api_agent_job_rejects_empty_session_target_as_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "empty-session-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "prompt": "should not be created",
                    "session_target": "   "
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let json = response_json(response).await;
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("session_target")
        );
        assert!(
            zeroclaw_runtime::cron::list_jobs(&state.config.read().clone())
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cron_api_timezone_add_persists_explicit_timezone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "agent": "test-agent",
                    "name": "localized-job",
                    "schedule": "0 9 * * *",
                    "tz": "America/New_York",
                    "command": "echo hello"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let config = state.config.read().clone();
        let jobs = zeroclaw_runtime::cron::list_jobs(&config).unwrap();
        assert_eq!(
            jobs[0].schedule,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: Some("America/New_York".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn cron_api_timezone_add_rejects_invalid_timezone_as_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "agent": "test-agent",
                    "name": "invalid-timezone-job",
                    "schedule": "0 9 * * *",
                    "tz": "Invalid/Zone",
                    "command": "echo hello"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let json = response_json(response).await;
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Invalid IANA timezone")
        );
    }

    #[tokio::test]
    async fn cron_api_timezone_patch_schedule_preserves_existing_timezone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("localized-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: Some("Europe/Berlin".to_string()),
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({
                    "agent": "test-agent",
                    "schedule": "30 9 * * *"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &job.id)
            .expect("updated job");
        assert_eq!(
            updated.schedule,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "30 9 * * *".to_string(),
                tz: Some("Europe/Berlin".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn cron_api_timezone_patch_replaces_timezone_when_provided() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("localized-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: Some("America/New_York".to_string()),
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({
                    "agent": "test-agent",
                    "schedule": "30 9 * * *",
                    "tz": "Asia/Tokyo"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &job.id)
            .expect("updated job");
        assert_eq!(
            updated.schedule,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "30 9 * * *".to_string(),
                tz: Some("Asia/Tokyo".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn cron_api_timezone_patch_sets_timezone_without_schedule_change() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("runtime-local-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: None,
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({
                    "agent": "test-agent",
                    "tz": "America/Chicago"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &job.id)
            .expect("updated job");
        assert_eq!(
            updated.schedule,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: Some("America/Chicago".to_string()),
            }
        );
    }

    #[tokio::test]
    async fn cron_api_timezone_patch_rejects_invalid_timezone_as_bad_request() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("localized-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: Some("America/New_York".to_string()),
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        let response = handle_api_cron_patch(
            State(state),
            HeaderMap::new(),
            Path(job.id),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({
                    "agent": "test-agent",
                    "tz": "Invalid/Zone"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let json = response_json(response).await;
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Invalid IANA timezone")
        );
    }

    #[tokio::test]
    async fn cron_api_timezone_patch_clears_timezone_with_explicit_signal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("workspace"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("localized-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: Some("America/New_York".to_string()),
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({
                    "agent": "test-agent",
                    "clear_tz": true
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &job.id)
            .expect("updated job");
        assert_eq!(
            updated.schedule,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "0 9 * * *".to_string(),
                tz: None,
            }
        );
    }

    #[tokio::test]
    async fn cron_api_patch_enabled_without_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("toggle-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "*/5 * * * *".to_string(),
                tz: None,
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        // No `agent` field at all — pause/resume must not require one.
        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({ "enabled": false }))
                    .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "enable/disable toggle must not require an agent"
        );
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &job.id)
            .expect("updated job");
        assert!(!updated.enabled, "job should be disabled after the patch");
    }

    #[tokio::test]
    async fn cron_api_patch_name_and_schedule_without_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("old-name".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "*/5 * * * *".to_string(),
                tz: None,
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        // Metadata-only patch (no command/prompt) — agent must be optional.
        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({
                    "name": "new-name",
                    "schedule": "30 9 * * *"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "name/schedule patch must not require an agent"
        );
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &job.id)
            .expect("updated job");
        assert_eq!(updated.name.as_deref(), Some("new-name"));
        assert_eq!(
            updated.schedule,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "30 9 * * *".to_string(),
                tz: None,
            }
        );
    }

    #[tokio::test]
    async fn cron_api_patch_shell_command_requires_known_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("shell-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "*/5 * * * *".to_string(),
                tz: None,
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        // Setting a shell `command` still hits the risk gate: a missing agent
        // must be a clean 400, not a fall-through.
        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(
                    serde_json::json!({ "command": "echo bye" }),
                )
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "shell command patch with no agent must be rejected at the risk gate"
        );
        let json = response_json(response).await;
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Unknown agent"),
            "error should name the unknown agent"
        );
    }

    #[tokio::test]
    async fn cron_api_patch_shell_prompt_unknown_agent_is_bad_request_not_500() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("shell-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "*/5 * * * *".to_string(),
                tz: None,
            },
            "echo hello",
            None,
            true,
        )
        .expect("job added");

        // For a shell job a new command can arrive via `prompt`; it still routes
        // through the command-risk gate, so an unknown agent is a 400 — not the
        // 500 that an unguarded path would surface.
        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(serde_json::json!({
                    "agent": "ghost",
                    "prompt": "echo bye"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "shell-job prompt with unknown agent must be 400, not 500"
        );
    }

    #[tokio::test]
    async fn cron_api_patch_agent_prompt_without_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let add_response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "agent-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "command": "ignored",
                    "prompt": "old prompt"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();
        assert_eq!(add_response.status(), StatusCode::OK);
        let id = zeroclaw_runtime::cron::list_jobs(&state.config.read().clone()).unwrap()[0]
            .id
            .clone();

        // For an agent-type job `prompt` is an LLM prompt, not a shell command,
        // so it is not agent-gated and may omit `agent`.
        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(
                    serde_json::json!({ "prompt": "new prompt" }),
                )
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "agent-type prompt patch must not require an agent"
        );
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &id)
            .expect("updated job");
        assert_eq!(updated.prompt.as_deref(), Some("new prompt"));
    }

    #[tokio::test]
    async fn cron_api_patch_updates_imperative_shell_output_format() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            Some("format-job".to_string()),
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "*/5 * * * *".to_string(),
                tz: None,
            },
            "echo hello-raw-patch-run",
            None,
            true,
        )
        .expect("job added");
        assert_eq!(
            job.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            "imperative jobs default to wrapped"
        );
        // The stored alias resolves ownership when `test-agent` is an enabled
        // configured agent; the `cron_jobs` claim is the single-enabled-claimant
        // fallback for rows without one, same as
        // `cron_api_run_executes_shell_job_and_records_run`.
        link_job_to_test_agent(&state, &job.id);

        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(job.id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(
                    serde_json::json!({ "shell_output_format": "raw" }),
                )
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "an imperative job's shell_output_format is a real, storable mutation"
        );
        let updated = zeroclaw_runtime::cron::get_job(&state.config.read().clone(), &job.id)
            .expect("updated job");
        assert_eq!(
            updated.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Raw,
            "get_job must reflect the patched format for an imperative job"
        );

        // The regression this PATCH must actually prove: the persisted
        // value is what execution reads, not just what get_job() reports.
        // A job created wrapped, then PATCHed to raw, must run raw.
        let run_response =
            handle_api_cron_run(State(state.clone()), HeaderMap::new(), Path(job.id.clone()))
                .await
                .into_response();
        assert_eq!(run_response.status(), StatusCode::OK);
        let run_json = response_json(run_response).await;
        assert_eq!(run_json["success"], true);
        let output = run_json["output"].as_str().unwrap_or_default();
        assert!(
            output.contains("hello-raw-patch-run"),
            "expected bare stdout in output, got: {output}"
        );
        assert!(
            !output.contains("status="),
            "a PATCH-to-raw job must run raw (bare stdout), not the wrapped status envelope; got: {output}"
        );
    }

    #[tokio::test]
    async fn cron_api_patch_rejects_shell_output_format_for_declarative_job() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config = with_test_agent(config);
        // `sync_declarative_jobs` only materializes a job for an agent that
        // claims it via `cron_jobs`, exactly like `seed_claiming_agent` in
        // cron::store's own tests.
        config.agents.get_mut("test-agent").unwrap().cron_jobs = vec!["decl-job".to_string()];

        let decl = zeroclaw_config::schema::CronJobDecl {
            name: Some("decl-job".to_string()),
            job_type: "shell".to_string(),
            schedule: zeroclaw_config::schema::CronScheduleDecl::Cron {
                expr: "0 2 * * *".to_string(),
                tz: None,
            },
            command: Some("echo decl-output".to_string()),
            prompt: None,
            enabled: true,
            model: None,
            allowed_tools: None,
            uses_memory: true,
            session_target: None,
            delivery: None,
            shell_output_format: zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
        };
        let mut decls = std::collections::HashMap::new();
        decls.insert("decl-job".to_string(), decl.clone());
        config.cron.insert("decl-job".to_string(), decl);
        zeroclaw_runtime::cron::sync_declarative_jobs(&config, &decls).unwrap();
        let state = test_state(config);

        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path("decl-job".to_string()),
            Json(
                serde_json::from_value::<CronPatchBody>(
                    serde_json::json!({ "shell_output_format": "raw" }),
                )
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "a declarative job's shell_output_format is owned by config.toml, not the API"
        );
        let json = response_json(response).await;
        let error = json["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("declarative"),
            "error should explain the field is config-owned for declarative jobs"
        );
        assert!(
            error.contains("cron.decl-job.shell_output_format"),
            "error should name the exact config key to edit instead: {error}"
        );
        let unchanged =
            zeroclaw_runtime::cron::get_job(&state.config.read().clone(), "decl-job").unwrap();
        assert_eq!(
            unchanged.shell_output_format,
            zeroclaw_config::schema::CronShellOutputFormat::Wrapped,
            "the rejected PATCH must not have changed the resolved format"
        );
    }

    #[tokio::test]
    async fn cron_api_patch_rejects_shell_output_format_for_agent_job() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let add_response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "agent-format-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "prompt": "do something"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();
        assert_eq!(add_response.status(), StatusCode::OK);
        let id = zeroclaw_runtime::cron::list_jobs(&state.config.read().clone()).unwrap()[0]
            .id
            .clone();

        let response = handle_api_cron_patch(
            State(state.clone()),
            HeaderMap::new(),
            Path(id.clone()),
            Json(
                serde_json::from_value::<CronPatchBody>(
                    serde_json::json!({ "shell_output_format": "raw" }),
                )
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "shell_output_format is shell-only and must not be persisted for agent jobs"
        );
        let json = response_json(response).await;
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("agent job"),
            "error should explain the field does not apply to agent jobs"
        );
    }

    #[tokio::test]
    async fn cron_api_add_rejects_shell_output_format_for_agent_job() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "agent-format-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "job_type": "agent",
                    "prompt": "do something",
                    "shell_output_format": "raw"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "shell_output_format must be rejected at creation for agent jobs, matching the PATCH contract, \
             instead of silently discarded"
        );
        let json = response_json(response).await;
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("agent job"),
            "error should explain the field does not apply to agent jobs"
        );
        assert!(
            zeroclaw_runtime::cron::list_jobs(&state.config.read().clone())
                .unwrap()
                .is_empty(),
            "a rejected create must not persist a job"
        );
    }

    #[tokio::test]
    async fn cron_api_rejects_announce_delivery_without_target() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "invalid-delivery-job",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "command": "echo hello",
                    "delivery": {
                        "mode": "announce",
                        "channel": "discord"
                    }
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let json = response_json(response).await;
        assert!(
            json["error"]
                .as_str()
                .unwrap_or_default()
                .contains("delivery.to is required")
        );

        let config = state.config.read().clone();
        assert!(
            zeroclaw_runtime::cron::list_jobs(&config)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn cron_api_run_executes_shell_job_and_records_run() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            None,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "*/5 * * * *".to_string(),
                tz: None,
            },
            "echo hello-from-manual-trigger",
            None,
            true,
        )
        .expect("job added");

        // The stored alias resolves ownership when `test-agent` is an enabled
        // configured agent; the `cron_jobs` claim is the single-enabled-claimant
        // fallback for rows without one.
        link_job_to_test_agent(&state, &job.id);

        let response =
            handle_api_cron_run(State(state.clone()), HeaderMap::new(), Path(job.id.clone()))
                .await
                .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "ok");
        assert_eq!(json["success"], true);
        assert_eq!(json["job_id"], job.id);
        assert!(
            json["output"]
                .as_str()
                .unwrap_or_default()
                .contains("hello-from-manual-trigger")
        );

        let runs = zeroclaw_runtime::cron::list_runs(&state.config.read().clone(), &job.id, 10)
            .expect("runs listed");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "ok");
    }

    #[tokio::test]
    async fn cron_runs_endpoint_serves_retained_history_after_job_deletion() {
        // A successful auto-delete one-shot removes its job row but keeps
        // its run record; the runs endpoint must serve that durable record
        // rather than 404 on the missing job — and still 404 when neither
        // job nor history exists.
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));
        let config = state.config.read().clone();

        let now = chrono::Utc::now();
        zeroclaw_runtime::cron::record_run(
            &config,
            "retained-one-shot",
            now,
            now + chrono::Duration::milliseconds(5),
            "ok",
            zeroclaw_runtime::cron::RunOutcomes {
                execution: "ok",
                delivery: "not_required",
                persistence: "not_bound",
            },
            zeroclaw_runtime::cron::RunProvenance {
                principal: None,
                executing_agent: Some("test-agent"),
                job_source: Some("imperative"),
            },
            Some("done"),
            5,
        )
        .unwrap();

        let response = handle_api_cron_runs(
            State(state.clone()),
            HeaderMap::new(),
            Path("retained-one-shot".to_string()),
            axum::extract::Query(CronRunsQuery { limit: None }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        let runs = json["runs"].as_array().expect("runs array");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["status"], "ok");
        assert_eq!(runs[0]["executing_agent"], "test-agent");

        let response = handle_api_cron_runs(
            State(state.clone()),
            HeaderMap::new(),
            Path("never-existed".to_string()),
            axum::extract::Query(CronRunsQuery { limit: None }),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn cron_api_run_records_best_effort_delivery_failure_as_degraded() {
        zeroclaw_runtime::cron::scheduler::register_delivery_fn(Box::new(
            |_config, channel, _target, _thread_id, _unfurl, _output, _addressing| {
                Box::pin(async move {
                    if channel == "fail-delivery" {
                        anyhow::bail!("synthetic delivery failure");
                    }
                    Ok(())
                })
            },
        ));

        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let job = zeroclaw_runtime::cron::add_shell_job_with_approval(
            &state.config.read().clone(),
            "test-agent",
            None,
            zeroclaw_runtime::cron::Schedule::Cron {
                expr: "*/5 * * * *".to_string(),
                tz: None,
            },
            "echo hello-from-manual-trigger",
            Some(zeroclaw_runtime::cron::DeliveryConfig {
                mode: "announce".into(),
                channel: Some("fail-delivery".into()),
                to: Some("123456".into()),
                thread_id: None,
                best_effort: true,
                unfurl_links: None,
                unfurl_media: None,
            }),
            true,
        )
        .expect("job added");
        link_job_to_test_agent(&state, &job.id);

        let response =
            handle_api_cron_run(State(state.clone()), HeaderMap::new(), Path(job.id.clone()))
                .await
                .into_response();

        assert_eq!(response.status(), StatusCode::OK);
        let json = response_json(response).await;
        assert_eq!(json["status"], "degraded");
        assert_eq!(json["success"], true);
        assert!(
            json["output"]
                .as_str()
                .unwrap_or_default()
                .contains("delivery failed:")
        );

        let config = state.config.read().clone();
        let updated = zeroclaw_runtime::cron::get_job(&config, &job.id).expect("updated job");
        assert_eq!(updated.last_status.as_deref(), Some("degraded"));
        assert!(
            updated
                .last_output
                .as_deref()
                .unwrap_or_default()
                .contains("delivery failed:")
        );

        let runs = zeroclaw_runtime::cron::list_runs(&config, &job.id, 10).expect("runs listed");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "degraded");
        assert!(
            runs[0]
                .output
                .as_deref()
                .unwrap_or_default()
                .contains("delivery failed:")
        );
    }

    #[tokio::test]
    async fn cron_api_run_returns_not_found_for_unknown_job() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        let response = handle_api_cron_run(
            State(state),
            HeaderMap::new(),
            Path("does-not-exist".to_string()),
        )
        .await
        .into_response();

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    use crate::api_pairing::{
        DeviceInfo, DeviceRegistry, revoke_device, rotate_token as rotate_device_token,
        submit_pairing_enhanced,
    };
    use chrono::Utc;

    async fn paired_state_with_device(tmp: &tempfile::TempDir) -> (AppState, String, String) {
        let data_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&data_dir).unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: data_dir.clone(),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };

        let pairing = Arc::new(PairingGuard::new(
            true,
            &[],
            zeroclaw_config::pairing::PairingCodePolicy::default(),
        ));
        let code = pairing.pairing_code().unwrap();
        let token = pairing.try_pair(&code, "test").await.unwrap().unwrap();
        let token_hash = PairingGuard::token_hash(&token);

        let registry = Arc::new(DeviceRegistry::new(&data_dir).unwrap());
        let device_id = "dev-1".to_string();
        registry
            .register(
                token_hash,
                DeviceInfo {
                    id: device_id.clone(),
                    name: None,
                    device_type: None,
                    paired_at: Utc::now(),
                    last_seen: Utc::now(),
                    ip_address: None,
                    capabilities: None,
                },
            )
            .expect("test device registry insert");

        let mut state = test_state(config);
        state.pairing = pairing;
        state.device_registry = Some(registry);
        (state, token, device_id)
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        h
    }

    #[tokio::test]
    async fn reconcile_backfills_orphan_token_hashes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let registry = DeviceRegistry::new(tmp.path()).unwrap();

        // A real, already-registered device with a name.
        let known_hash = "a".repeat(64);
        registry
            .register(
                known_hash.clone(),
                DeviceInfo {
                    id: "known".into(),
                    name: Some("My Laptop".into()),
                    device_type: Some("desktop".into()),
                    paired_at: Utc::now(),
                    last_seen: Utc::now(),
                    ip_address: None,
                    capabilities: None,
                },
            )
            .expect("test device registry insert");

        let orphan_a = "b".repeat(64);
        let orphan_b = "c".repeat(64);
        let inserted = registry
            .reconcile_from_token_hashes(&[known_hash.clone(), orphan_a.clone(), orphan_b.clone()])
            .unwrap();
        assert_eq!(inserted, 2, "only the two orphan hashes should be inserted");
        assert_eq!(registry.device_count(), 3);

        // Existing metadata is preserved, not clobbered.
        let known = registry
            .list()
            .expect("test device registry list")
            .into_iter()
            .find(|d| d.id == "known")
            .expect("known device still present");
        assert_eq!(known.name.as_deref(), Some("My Laptop"));

        // Re-running is a no-op (idempotent).
        let again = registry
            .reconcile_from_token_hashes(&[known_hash, orphan_a, orphan_b])
            .unwrap();
        assert_eq!(again, 0);
        assert_eq!(registry.device_count(), 3);
    }

    #[tokio::test]
    async fn backfilled_orphan_is_revocable_by_its_real_hash() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&data_dir).unwrap();

        let pairing = PairingGuard::new(
            true,
            &[],
            zeroclaw_config::pairing::PairingCodePolicy::default(),
        );
        let code = pairing.pairing_code().unwrap();
        let token = pairing
            .try_pair(&code, "legacy-client")
            .await
            .unwrap()
            .unwrap();
        assert!(pairing.is_authenticated(&token));

        // Simulate the `/pair` orphan: token is paired but never registered.
        let registry = DeviceRegistry::new(&data_dir).unwrap();
        assert_eq!(registry.device_count(), 0);

        let inserted = registry
            .reconcile_from_token_hashes(&pairing.tokens())
            .unwrap();
        assert_eq!(inserted, 1);

        // The backfilled row is keyed by the auth hash, so revoke returns it and
        // revoking that hash from the guard actually de-authenticates the token.
        let device = registry
            .list()
            .expect("test device registry list")
            .into_iter()
            .next()
            .expect("one backfilled device");
        let revoked_hash = registry
            .revoke(&device.id)
            .unwrap()
            .expect("device existed");
        assert_eq!(revoked_hash, PairingGuard::token_hash(&token));
        assert!(pairing.revoke_token_hash(&revoked_hash));
        assert!(
            !pairing.is_authenticated(&token),
            "token must not authenticate after revoke"
        );
    }

    #[tokio::test]
    async fn rotate_token_invalidates_old_bearer_token() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (state, old_token, device_id) = paired_state_with_device(&tmp).await;
        assert!(state.pairing.is_authenticated(&old_token));

        let response = rotate_device_token(
            State(state.clone()),
            None,
            bearer_headers(&old_token),
            Path(device_id.clone()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        assert!(
            !state.pairing.is_authenticated(&old_token),
            "old bearer token must not authenticate after rotate"
        );

        let json = response_json(response).await;
        assert_eq!(json["device_id"], device_id);
        assert!(json["pairing_code"].is_string());
    }

    #[tokio::test]
    async fn rotate_token_persists_revocation_to_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (state, old_token, device_id) = paired_state_with_device(&tmp).await;
        let old_hash = PairingGuard::token_hash(&old_token);

        let response = rotate_device_token(
            State(state.clone()),
            None,
            bearer_headers(&old_token),
            Path(device_id),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let persisted = state.config.read().gateway.paired_tokens.clone();
        assert!(
            !persisted.contains(&old_hash),
            "revoked token hash must not remain in gateway.paired_tokens"
        );
    }

    #[tokio::test]
    async fn submit_pairing_enhanced_persists_new_token() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (state, _old_token, _device_id) = paired_state_with_device(&tmp).await;

        let code = state
            .pairing
            .generate_new_pairing_code(crate::live_pairing_code_policy(&state))
            .expect("require_pairing was enabled");

        let response = submit_pairing_enhanced(
            State(state.clone()),
            axum::extract::ConnectInfo("127.0.0.1:40002".parse().unwrap()),
            HeaderMap::new(),
            Json(serde_json::json!({ "code": code, "device_name": "repaired" })),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        let json = response_json(response).await;
        assert_eq!(json["persisted"], true);
        let new_token = json["token"].as_str().expect("token in response");
        let new_hash = PairingGuard::token_hash(new_token);
        assert!(
            state
                .config
                .read()
                .gateway
                .paired_tokens
                .contains(&new_hash),
            "newly paired token hash must be persisted to gateway.paired_tokens"
        );
    }

    #[tokio::test]
    async fn revoke_device_invalidates_bearer_token() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (state, old_token, device_id) = paired_state_with_device(&tmp).await;

        let response = revoke_device(
            State(state.clone()),
            None,
            bearer_headers(&old_token),
            Path(device_id),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        assert!(
            !state.pairing.is_authenticated(&old_token),
            "bearer token must not authenticate after device delete"
        );
        let old_hash = PairingGuard::token_hash(&old_token);
        assert!(
            !state
                .config
                .read()
                .gateway
                .paired_tokens
                .contains(&old_hash),
            "deleted device's token must be dropped from persisted paired_tokens"
        );
    }

    /// A guarded RPC write holds the config write lock from its credential
    /// check to its commit, so a device revocation or rotation changes the
    /// live token set only once it holds that lock. While another writer
    /// holds it, the handler waits with the token still authenticating, and
    /// the revocation lands once the lock is released.
    #[tokio::test]
    async fn device_revoke_and_rotate_remove_the_live_token_only_under_the_config_write_lock() {
        for rotate in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let (state, old_token, device_id) = paired_state_with_device(&tmp).await;

            let in_flight = state.config_authority.lock_config_writer().await;
            let mut revoke = if rotate {
                Box::pin(async {
                    rotate_device_token(
                        State(state.clone()),
                        None,
                        bearer_headers(&old_token),
                        Path(device_id.clone()),
                    )
                    .await
                    .into_response()
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
            } else {
                Box::pin(async {
                    revoke_device(
                        State(state.clone()),
                        None,
                        bearer_headers(&old_token),
                        Path(device_id.clone()),
                    )
                    .await
                    .into_response()
                })
            };
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(
                std::future::Future::poll(revoke.as_mut(), &mut cx).is_pending(),
                "rotate={rotate}: the revocation must wait for the config write lock"
            );
            assert!(
                state.pairing.is_authenticated(&old_token),
                "rotate={rotate}: the token stays live while the revocation waits"
            );
            assert!(
                device_listed(&state, &device_id),
                "rotate={rotate}: the device stays while the revocation waits"
            );

            drop(in_flight);
            let response = revoke.await;
            assert_eq!(response.status(), StatusCode::OK, "rotate={rotate}");
            assert!(
                !state.pairing.is_authenticated(&old_token),
                "rotate={rotate}: the token is revoked once the lock is released"
            );
            assert!(!device_listed(&state, &device_id), "rotate={rotate}");
        }
    }

    fn device_listed(state: &AppState, device_id: &str) -> bool {
        state
            .device_registry
            .as_ref()
            .expect("the fixture has a device registry")
            .list()
            .expect("the device registry lists")
            .iter()
            .any(|device| device.id == device_id)
    }

    /// Pair one more device on `state` and return its bearer token.
    async fn add_paired_device(state: &AppState, device_id: &str) -> String {
        let code = state
            .pairing
            .generate_new_pairing_code(zeroclaw_config::pairing::PairingCodePolicy::default())
            .expect("pairing is enabled");
        let token = state
            .pairing
            .try_pair(&code, device_id)
            .await
            .unwrap()
            .unwrap();
        state
            .device_registry
            .as_ref()
            .expect("the fixture has a device registry")
            .register(
                PairingGuard::token_hash(&token),
                DeviceInfo {
                    id: device_id.to_string(),
                    name: None,
                    device_type: None,
                    paired_at: Utc::now(),
                    last_seen: Utc::now(),
                    ip_address: None,
                    capabilities: None,
                },
            )
            .expect("test device registry insert");
        token
    }

    /// A device request is authenticated when it arrives, but it acts only
    /// once it holds the config write lock, and a revocation queued ahead of
    /// it can revoke its caller meanwhile. Device B deletes device A while A,
    /// still valid when it asked, waits to rotate or delete B. A must be
    /// refused once the lock is held: B keeps its device and its token, and
    /// A is not handed a new pairing code.
    #[tokio::test]
    async fn a_device_request_queued_behind_its_callers_revocation_is_refused() {
        for rotate in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let (state, token_a, device_a) = paired_state_with_device(&tmp).await;
            let token_b = add_paired_device(&state, "dev-b").await;
            assert!(
                state.pairing.pairing_code().is_none(),
                "the pairing-code slot starts empty"
            );

            let in_flight = state.config_authority.lock_config_writer().await;
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let mut delete_a = Box::pin({
                let state = state.clone();
                let token_b = token_b.clone();
                let device_a = device_a.clone();
                async move {
                    revoke_device(State(state), None, bearer_headers(&token_b), Path(device_a))
                        .await
                        .into_response()
                }
            });
            assert!(std::future::Future::poll(delete_a.as_mut(), &mut cx).is_pending());
            let mut against_b = Box::pin({
                let state = state.clone();
                let token_a = token_a.clone();
                async move {
                    let path = Path("dev-b".to_string());
                    if rotate {
                        rotate_device_token(State(state), None, bearer_headers(&token_a), path)
                            .await
                            .into_response()
                    } else {
                        revoke_device(State(state), None, bearer_headers(&token_a), path)
                            .await
                            .into_response()
                    }
                }
            });
            assert!(
                std::future::Future::poll(against_b.as_mut(), &mut cx).is_pending(),
                "rotate={rotate}: A's request passes its first check and waits"
            );

            drop(in_flight);
            assert_eq!(delete_a.await.status(), StatusCode::OK);
            assert!(!state.pairing.is_authenticated(&token_a));

            let refused = against_b.await;
            assert_eq!(
                refused.status(),
                StatusCode::UNAUTHORIZED,
                "rotate={rotate}: the revoked caller is refused under the lock"
            );
            assert!(device_listed(&state, "dev-b"), "rotate={rotate}");
            assert!(state.pairing.is_authenticated(&token_b), "rotate={rotate}");
            assert!(
                state.pairing.pairing_code().is_none(),
                "rotate={rotate}: no pairing code is issued to the revoked caller"
            );
        }
    }

    /// The gateway's request timeout drops a handler future that is still
    /// waiting. A revoke or rotate dropped while it waits for the config
    /// write lock must leave the device row and its token as they were, so
    /// the same request retried later still finds the device and revokes
    /// both.
    #[tokio::test]
    async fn device_revoke_and_rotate_dropped_while_waiting_can_be_retried() {
        for rotate in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let (state, old_token, device_id) = paired_state_with_device(&tmp).await;
            let call = |state: AppState, token: String, device_id: String| async move {
                if rotate {
                    rotate_device_token(State(state), None, bearer_headers(&token), Path(device_id))
                        .await
                        .into_response()
                } else {
                    revoke_device(State(state), None, bearer_headers(&token), Path(device_id))
                        .await
                        .into_response()
                }
            };

            let in_flight = state.config_authority.lock_config_writer().await;
            let mut waiting = Box::pin(call(state.clone(), old_token.clone(), device_id.clone()));
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(
                std::future::Future::poll(waiting.as_mut(), &mut cx).is_pending(),
                "rotate={rotate}: the revocation must wait for the config write lock"
            );
            drop(waiting);
            drop(in_flight);

            assert!(
                device_listed(&state, &device_id),
                "rotate={rotate}: a dropped revocation must not delete the device"
            );
            assert!(
                state.pairing.is_authenticated(&old_token),
                "rotate={rotate}: a dropped revocation must not strand a half-revoked token"
            );

            let response = call(state.clone(), old_token.clone(), device_id.clone()).await;
            assert_eq!(
                response.status(),
                StatusCode::OK,
                "rotate={rotate}: the retry"
            );
            assert!(!device_listed(&state, &device_id), "rotate={rotate}");
            assert!(
                !state.pairing.is_authenticated(&old_token),
                "rotate={rotate}"
            );
            assert!(
                !state
                    .config
                    .read()
                    .gateway
                    .paired_tokens
                    .contains(&PairingGuard::token_hash(&old_token)),
                "rotate={rotate}: the retry persists the revocation"
            );
        }
    }

    #[tokio::test]
    async fn rotate_unknown_device_returns_not_found() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (state, token, _) = paired_state_with_device(&tmp).await;

        let response = rotate_device_token(
            State(state.clone()),
            None,
            bearer_headers(&token),
            Path("does-not-exist".into()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(
            state.pairing.is_authenticated(&token),
            "unknown-device rotate must not touch existing tokens"
        );
    }

    #[tokio::test]
    async fn rotate_with_pending_code_revokes_but_returns_null_code() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (state, token, device_id) = paired_state_with_device(&tmp).await;

        let pending_code = state
            .pairing
            .generate_new_pairing_code(crate::live_pairing_code_policy(&state))
            .expect("require_pairing was enabled");

        let response = rotate_device_token(
            State(state.clone()),
            None,
            bearer_headers(&token),
            Path(device_id.clone()),
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::OK);

        assert!(
            !state.pairing.is_authenticated(&token),
            "old bearer token must be revoked even when a pairing code is pending"
        );
        assert_eq!(
            state.pairing.pairing_code().as_deref(),
            Some(pending_code.as_str()),
            "pending pairing code must survive rotate",
        );

        let json = response_json(response).await;
        assert!(json["pairing_code"].is_null());
        assert_eq!(json["device_id"], device_id);
    }

    #[tokio::test]
    async fn concurrent_rotates_do_not_both_issue_a_pairing_code() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&data_dir).unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: data_dir.clone(),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };

        let pairing = Arc::new(PairingGuard::new(
            true,
            &[],
            zeroclaw_config::pairing::PairingCodePolicy::default(),
        ));
        let code = pairing.pairing_code().unwrap();
        let admin_token = pairing.try_pair(&code, "admin").await.unwrap().unwrap();

        let registry = Arc::new(DeviceRegistry::new(&data_dir).unwrap());
        for id in ["dev-a", "dev-b"] {
            // Each device needs its own paired token so revoke has a hash.
            let code = pairing
                .generate_new_pairing_code(zeroclaw_config::pairing::PairingCodePolicy::default())
                .expect("pairing enabled");
            let tok = pairing.try_pair(&code, id).await.unwrap().unwrap();
            registry
                .register(
                    PairingGuard::token_hash(&tok),
                    DeviceInfo {
                        id: id.to_string(),
                        name: None,
                        device_type: None,
                        paired_at: Utc::now(),
                        last_seen: Utc::now(),
                        ip_address: None,
                        capabilities: None,
                    },
                )
                .expect("test device registry insert");
        }

        let mut state = test_state(config);
        state.pairing = pairing;
        state.device_registry = Some(registry);

        let s1 = state.clone();
        let s2 = state.clone();
        let h1 = bearer_headers(&admin_token);
        let h2 = bearer_headers(&admin_token);
        let (r1, r2) = tokio::join!(
            async move {
                rotate_device_token(State(s1), None, h1, Path("dev-a".into()))
                    .await
                    .into_response()
            },
            async move {
                rotate_device_token(State(s2), None, h2, Path("dev-b".into()))
                    .await
                    .into_response()
            },
        );

        assert_eq!(r1.status(), StatusCode::OK);
        assert_eq!(r2.status(), StatusCode::OK);
        let j1 = response_json(r1).await;
        let j2 = response_json(r2).await;
        let codes_issued = usize::from(j1["pairing_code"].is_string())
            + usize::from(j2["pairing_code"].is_string());
        assert_eq!(
            codes_issued, 1,
            "exactly one of two racing rotates must win the pairing slot, \
             got {codes_issued} (j1={j1}, j2={j2})"
        );
    }

    /// Regression: a shell cron job created via the gateway API with
    /// `shell_output_format = raw` must persist the format, return raw
    /// stdout when triggered, and not wrap output in the status envelope.
    #[tokio::test]
    async fn cron_api_shell_raw_output_roundtrip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        let state = test_state(with_test_agent(config));

        // 1. Create a shell job with shell_output_format = raw via the API.
        let add_response = handle_api_cron_add(
            State(state.clone()),
            HeaderMap::new(),
            Json(
                serde_json::from_value::<CronAddBody>(serde_json::json!({
                    "name": "raw-echo",
                    "agent": "test-agent",
                    "schedule": "*/5 * * * *",
                    "command": "echo hello-raw",
                    "shell_output_format": "raw"
                }))
                .expect("body should deserialize"),
            ),
        )
        .await
        .into_response();
        assert_eq!(add_response.status(), StatusCode::OK);
        let add_json = response_json(add_response).await;
        assert_eq!(add_json["status"], "ok");
        let job_id = add_json["job"]["id"].as_str().expect("job id").to_string();

        // 2. Read the job back via list and verify shell_output_format persisted.
        let list_response = handle_api_cron_list(State(state.clone()), HeaderMap::new())
            .await
            .into_response();
        let list_json = response_json(list_response).await;
        let jobs = list_json["jobs"].as_array().expect("jobs array");
        let listed = jobs
            .iter()
            .find(|j| j["id"].as_str() == Some(&job_id))
            .expect("job in list");
        assert_eq!(
            listed["shell_output_format"].as_str(),
            Some("raw"),
            "shell_output_format must persist through the API store path"
        );

        // 3. Link to test-agent so the scheduler can resolve the owner.
        link_job_to_test_agent(&state, &job_id);

        // 4. Trigger the job manually and verify raw output.
        let run_response =
            handle_api_cron_run(State(state.clone()), HeaderMap::new(), Path(job_id.clone()))
                .await
                .into_response();
        assert_eq!(run_response.status(), StatusCode::OK);
        let run_json = response_json(run_response).await;
        assert_eq!(run_json["status"], "ok", "job should succeed: {run_json}");
        assert_eq!(run_json["success"], true);

        let output = run_json["output"].as_str().expect("output string");
        assert_eq!(
            output, "hello-raw",
            "raw mode must return trimmed stdout, not the wrapped envelope: {output}"
        );
        assert!(
            !output.contains("status="),
            "raw output must not contain the status envelope: {output}"
        );
        assert!(
            !output.contains("stdout:"),
            "raw output must not contain the stdout header: {output}"
        );
    }

    mod failed_memory_endpoint {
        //! A failed-to-build backend must surface as an error on the write
        //! endpoints, never as a no-op success that acknowledges unpersisted
        //! data.

        use super::*;
        use zeroclaw_memory::FailedMemory;

        fn state_with_failed_memory() -> AppState {
            let mut state = test_state(zeroclaw_config::schema::Config::default());
            state.mem = Arc::new(FailedMemory::new(
                "sqilte",
                &anyhow::Error::msg("unknown memory backend \"sqilte\""),
            ));
            state
        }

        async fn store_status_and_body(
            state: AppState,
        ) -> (axum::http::StatusCode, serde_json::Value) {
            let response = handle_api_memory_store(
                State(state),
                HeaderMap::new(),
                Json(MemoryStoreBody {
                    key: "upgrade-check".into(),
                    content: "must survive restart".into(),
                    category: None,
                    agent: None,
                }),
            )
            .await
            .into_response();
            let status = response.status();
            let body = response_json(response).await;
            (status, body)
        }

        #[tokio::test]
        async fn store_returns_error_not_ok_when_backend_failed() {
            let (status, body) = store_status_and_body(state_with_failed_memory()).await;
            assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
            assert!(
                body["error"]
                    .as_str()
                    .map(|m| m.contains("sqilte") && m.contains("failed to construct"))
                    .unwrap_or(false),
                "error must name the failed backend: {body}"
            );
        }

        #[tokio::test]
        async fn store_returns_ok_when_backend_is_healthy() {
            // Control: healthy backends keep the 200-ok contract.
            let (status, body) = store_status_and_body(test_state_with_memory(
                zeroclaw_config::schema::Config::default(),
                Vec::new(),
            ))
            .await;
            assert_eq!(status, axum::http::StatusCode::OK);
            assert_eq!(body["status"], "ok");
        }
    }

    #[cfg(feature = "a2a")]
    mod a2a_auth {
        use super::*;
        use tower::ServiceExt;

        const TOKEN: &str = "a2a-test-token";

        fn paired_state() -> AppState {
            let mut config = zeroclaw_config::schema::Config::default();
            config.a2a.server.enabled = true;
            let agent = zeroclaw_config::schema::AliasedAgentConfig {
                a2a: zeroclaw_config::multi_agent::AgentA2aConfig {
                    published: true,
                    exposed_skills: Vec::new(),
                },
                ..Default::default()
            };
            config.agents.insert("maker".to_string(), agent);
            let mut state = test_state(config);
            state.pairing = Arc::new(PairingGuard::new(
                true,
                &[TOKEN.to_string()],
                zeroclaw_config::pairing::PairingCodePolicy::default(),
            ));
            state
        }

        async fn status_of(
            router: axum::Router,
            req: axum::http::Request<axum::body::Body>,
        ) -> StatusCode {
            router.oneshot(req).await.expect("router response").status()
        }

        #[tokio::test]
        async fn task_endpoint_rejects_unauthenticated_request() {
            let router = crate::a2a::a2a_task_route().with_state(paired_state());
            let req = axum::http::Request::builder()
                .method("POST")
                .uri("/a2a/maker")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"message/send","params":{"message":{"parts":[{"kind":"text","text":"hi"}]}}}"#,
                ))
                .unwrap();
            assert_eq!(status_of(router, req).await, StatusCode::UNAUTHORIZED);
        }

        #[tokio::test]
        async fn catalog_card_serves_unauthenticated_request() {
            let router = crate::a2a::a2a_routes().with_state(paired_state());
            let req = axum::http::Request::builder()
                .method("GET")
                .uri("/.well-known/agents-card.json")
                .body(axum::body::Body::empty())
                .unwrap();
            assert_eq!(status_of(router, req).await, StatusCode::OK);
        }

        #[tokio::test]
        async fn alias_card_serves_unauthenticated_request() {
            let router = crate::a2a::a2a_routes().with_state(paired_state());
            let req = axum::http::Request::builder()
                .method("GET")
                .uri("/a2a/maker/.well-known/agent-card.json")
                .body(axum::body::Body::empty())
                .unwrap();
            assert_eq!(status_of(router, req).await, StatusCode::OK);
        }

        #[tokio::test]
        async fn alias_card_serves_with_valid_token() {
            let router = crate::a2a::a2a_routes().with_state(paired_state());
            let req = axum::http::Request::builder()
                .method("GET")
                .uri("/a2a/maker/.well-known/agent-card.json")
                .header("authorization", format!("Bearer {TOKEN}"))
                .body(axum::body::Body::empty())
                .unwrap();
            assert_eq!(status_of(router, req).await, StatusCode::OK);
        }
    }
}

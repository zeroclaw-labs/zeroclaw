//! HTTP routes for the Quickstart flow.

use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use serde::{Deserialize, Serialize};
use zeroclaw_config::presets::BuilderSubmission;
use zeroclaw_runtime::quickstart::{
    AppliedAgent, QuickstartError, QuickstartStep, Surface, record_dismissed, stage_apply_checked,
    validate_only_with_surface,
};

use super::AppState;

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ValidateResult {
    Ok,
    Errors { errors: Vec<QuickstartError> },
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApplyResult {
    Applied {
        agent: AppliedAgent,
        daemon_restarted: bool,
    },
    Errors {
        errors: Vec<QuickstartError>,
    },
}

pub async fn handle_state(State(state): State<AppState>) -> impl IntoResponse {
    let cfg = state.config.read().clone();
    let body = zeroclaw_runtime::quickstart::snapshot_state(
        &cfg,
        zeroclaw_channels::listing::is_channel_type_compiled,
    );
    (StatusCode::OK, Json(body)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct FieldsRequest {
    pub section: zeroclaw_runtime::quickstart::FieldSection,
    pub type_key: String,
}

#[derive(Debug, Serialize)]
pub struct FieldsResult {
    pub fields: Vec<zeroclaw_runtime::quickstart::FieldDescriptor>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub supports_catalog_uri: bool,
}

pub async fn handle_fields(
    State(_state): State<AppState>,
    Json(req): Json<FieldsRequest>,
) -> impl IntoResponse {
    let fields = zeroclaw_runtime::quickstart::field_shape(req.section, &req.type_key);
    let body = FieldsResult {
        supports_catalog_uri: req.section
            == zeroclaw_runtime::quickstart::FieldSection::ModelProvider
            && super::api_sections::supports_draft_catalog_uri(&req.type_key, &fields),
        fields,
    };
    (StatusCode::OK, Json(body)).into_response()
}

pub async fn handle_validate(
    State(state): State<AppState>,
    Json(submission): Json<BuilderSubmission>,
) -> impl IntoResponse {
    let cfg = state.config.read().clone();
    let body = match validate_only_with_surface(
        &submission,
        &cfg,
        Surface::Web,
        zeroclaw_channels::listing::is_channel_type_compiled,
    ) {
        Ok(()) => ValidateResult::Ok,
        Err(errors) => ValidateResult::Errors { errors },
    };
    (StatusCode::OK, Json(body)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct DismissRequest {
    pub run_id: String,
    pub surface: Surface,
    /// Furthest step the user reached. `None` = didn't progress past
    /// the first selector.
    #[serde(default)]
    pub last_step: Option<QuickstartStep>,
}

pub async fn handle_dismiss(
    State(_state): State<AppState>,
    Json(req): Json<DismissRequest>,
) -> impl IntoResponse {
    record_dismissed(&req.run_id, req.surface, req.last_step);
    (StatusCode::NO_CONTENT, ()).into_response()
}

pub async fn handle_apply(
    State(state): State<AppState>,
    principal: crate::principal_gate::RequestPrincipal,
    Json(submission): Json<BuilderSubmission>,
) -> axum::response::Response {
    let cfg_guard = match state.begin_config_commit().await {
        Ok(commit) => commit,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApplyResult::Errors {
                    errors: vec![QuickstartError {
                        step: QuickstartStep::Agent,
                        field: String::new(),
                        message: format!(
                            "daemon generation is closing; config write refused without any change: {e}"
                        ),
                    }],
                }),
            )
                .into_response();
        }
    };
    // Quickstart can write an open-ended set of config paths. Refuse a
    // principal without whole-config authority before reserving the alias.
    let authorization = match crate::principal_gate::authorize_whole_config_write(
        &principal,
        &[
            zeroclaw_api::grants::Verb::Create,
            zeroclaw_api::grants::Verb::Update,
        ],
        &cfg_guard,
    ) {
        Ok(authorization) => authorization,
        Err(denied) => return denied.into_response(),
    };
    let reservation = match state
        .agent_lifecycle
        .reserve_config_mutation(&submission.agent.name)
    {
        Ok(reservation) => reservation,
        Err(error) => {
            return (
                StatusCode::OK,
                Json(ApplyResult::Errors {
                    errors: vec![QuickstartError {
                        step: QuickstartStep::Agent,
                        field: "agent.name".into(),
                        message: error.to_string(),
                    }],
                }),
            )
                .into_response();
        }
    };
    // Keep admission and save/publication together if the request disconnects.
    let task =
        zeroclaw_runtime::live_config_authority::spawn_agent_lifecycle_job(Box::pin(async move {
            let _reservation = reservation;
            apply_reserved(state, submission, authorization, cfg_guard).await
        }));
    match task.await {
        Ok(response) => response,
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({
                "error": format!("Quickstart completion failed: {error}")
            })),
        )
            .into_response(),
    }
}

async fn apply_reserved(
    state: AppState,
    submission: BuilderSubmission,
    authorization: crate::principal_gate::ConfigWriteAuthorization,
    commit: crate::ConfigWriteGuard,
) -> axum::response::Response {
    let mut working = commit.current_config();
    // Staging writes only temporary personality files. Check the resulting
    // authorization policy before dispatching irreversible persistence.
    let staged = match stage_apply_checked(
        submission,
        &mut working,
        Surface::Web,
        zeroclaw_channels::listing::is_channel_type_compiled,
        &|staged| {
            zeroclaw_runtime::rpc::auth::validate_accepted_auth_config(staged)
                .map_err(|error| error.to_string())
        },
    ) {
        Ok(staged) => staged,
        Err(errors) => {
            return (StatusCode::OK, Json(ApplyResult::Errors { errors })).into_response();
        }
    };
    // Allocate the checked revision before the irreversible save.
    let revision = match commit.next_revision() {
        Ok(revision) => revision,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApplyResult::Errors {
                    errors: vec![QuickstartError {
                        step: QuickstartStep::Agent,
                        field: String::new(),
                        message: format!("config revision unavailable: {e}"),
                    }],
                }),
            )
                .into_response();
        }
    };
    // The completion (save, publish, personality install) runs retained:
    // the task owns the commit, so a cancelled requester cannot strand a
    // committed config without its publication, and a post-commit
    // personality failure still publishes the committed config while the
    // truthful errors reach the caller below.
    let task = zeroclaw_runtime::live_config_authority::spawn_agent_lifecycle_job(Box::pin(
        async move {
            let refresh_fence = authorization
                .prepare_device_refresh_fence(&working)
                .map_err(|error| {
                    vec![QuickstartError {
                        step: QuickstartStep::Agent,
                        field: String::new(),
                        message: format!(
                            "provider binding change refused; device refresh grants could not be fenced: {error:#}"
                        ),
                    }]
                })?;
            let result = zeroclaw_runtime::quickstart::complete_staged_apply_as_commit(
                staged, &commit, revision,
            )
            .await;
            if matches!(
                &result,
                Ok(zeroclaw_runtime::quickstart::QuickstartApplyOutcome::Applied(_))
                    | Ok(
                        zeroclaw_runtime::quickstart::QuickstartApplyOutcome::CommittedWithSideEffectErrors {
                            ..
                        }
                    )
            ) {
                let accepted = commit.current_config();
                let published = authorization.publish_persisted_result(&accepted);
                if published.is_ok()
                    && let Some(fence) = refresh_fence
                    && let Err(error) =
                        authorization.finalize_device_refresh_fence(fence, &accepted)
                {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({ "error": format!("{error:#}") })),
                        "device refresh fence could not be finalized; affected refresh stays unavailable"
                    );
                }
            }
            result
        },
    ));
    let result = match task.await {
        Ok(result) => result,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApplyResult::Errors {
                    errors: vec![QuickstartError {
                        step: QuickstartStep::Agent,
                        field: String::new(),
                        message: format!("quickstart commit task failed: {e}"),
                    }],
                }),
            )
                .into_response();
        }
    };
    let body = match result {
        Ok(zeroclaw_runtime::quickstart::QuickstartApplyOutcome::Applied(agent)) => {
            state
                .pending_reload
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let reload_signalled = signal_daemon_reload(&state);
            ApplyResult::Applied {
                agent,
                daemon_restarted: reload_signalled,
            }
        }
        Ok(
            zeroclaw_runtime::quickstart::QuickstartApplyOutcome::CommittedWithSideEffectErrors {
                errors,
                ..
            },
        ) => {
            // The config is committed AND published; mark the reload
            // pending and signal it exactly like a fully successful apply,
            // and return the truthful personality errors.
            state
                .pending_reload
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = signal_daemon_reload(&state);
            ApplyResult::Errors { errors }
        }
        Err(errors) => ApplyResult::Errors { errors },
    };
    (StatusCode::OK, Json(body)).into_response()
}

fn signal_daemon_reload(state: &AppState) -> bool {
    let Some(reload_tx) = state.reload_tx.clone() else {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "reason": "no_supervisor",
                })),
            "quickstart: daemon reload not available (standalone gateway)"
        );
        return false;
    };
    ::zeroclaw_log::record!(
        INFO,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Start),
        "quickstart: daemon reload signalled"
    );
    let shutdown_tx = state.shutdown_tx.clone();
    state
        .pending_reload
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let started = std::time::Instant::now();
    zeroclaw_spawn::spawn!(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let _ = shutdown_tx.send(true);
        let _ = reload_tx.send(true);
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                .with_outcome(::zeroclaw_log::EventOutcome::Success)
                .with_attrs(::serde_json::json!({
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                })),
            "quickstart: daemon reload dispatched"
        );
    });
    true
}

// Per-family alias collection lives in
// `zeroclaw_runtime::quickstart::snapshot_state` so both transports
// share one implementation.

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use std::sync::Arc;
    use tower::ServiceExt as _;
    use zeroclaw_config::presets::{
        AgentIdentity, ChannelQuickStart, MemoryChoice, ModelProviderChoice, SelectorChoice,
    };
    use zeroclaw_config::secrets::SecretStore;

    #[tokio::test]
    async fn quickstart_http_rejects_unavailable_matrix_before_commit() {
        if zeroclaw_channels::listing::is_channel_type_compiled("matrix") {
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.save().await.unwrap();
        let disk_before = std::fs::read(&config.config_path).unwrap();
        let state = crate::api::tests::test_state(config);
        let revision = state.config.revision();
        let submission = BuilderSubmission {
            model_provider: SelectorChoice::Fresh(ModelProviderChoice {
                provider_type: "anthropic".into(),
                alias: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                fields: Default::default(),
            }),
            risk_profile: SelectorChoice::Fresh("balanced".into()),
            runtime_profile: SelectorChoice::Fresh("balanced".into()),
            memory: SelectorChoice::Fresh(MemoryChoice::Sqlite),
            channels: vec![SelectorChoice::Fresh(
                zeroclaw_config::presets::ChannelQuickStart {
                    channel_type: "matrix".into(),
                    alias: "room".into(),
                    fields: Default::default(),
                },
            )],
            peer_groups: vec![],
            agent: AgentIdentity {
                name: "bot".into(),
                system_prompt: "You are helpful.".into(),
                personality_file: None,
                personality_files: vec![],
            },
        };
        let validation = handle_validate(State(state.clone()), Json(submission.clone()))
            .await
            .into_response();
        let apply = handle_apply(State(state.clone()), None, Json(submission)).await;
        for response in [validation, apply] {
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let result: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(result["errors"][0]["field"], "channels[0].channel_type");
        }
        assert_eq!(state.config.revision(), revision);
        assert_eq!(
            std::fs::read(&state.config.read().config_path).unwrap(),
            disk_before
        );
    }

    #[tokio::test]
    async fn quickstart_creation_waits_for_destructive_cleanup() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config.save().await.unwrap();
        let disk_before = std::fs::read(&config.config_path).unwrap();
        let workspace = config.agent_workspace_dir("recreated");
        let state = crate::api::tests::test_state(config);
        let mut cleanup = state.agent_lifecycle.begin_delete("recreated").unwrap();
        cleanup.commit_destructive_mutation();
        let submission = || BuilderSubmission {
            model_provider: SelectorChoice::Fresh(ModelProviderChoice {
                provider_type: "anthropic".into(),
                alias: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                fields: std::collections::HashMap::from([("api_key".into(), "sk-test".into())]),
            }),
            risk_profile: SelectorChoice::Fresh("balanced".into()),
            runtime_profile: SelectorChoice::Fresh("balanced".into()),
            memory: SelectorChoice::Fresh(MemoryChoice::Sqlite),
            channels: vec![],
            peer_groups: vec![],
            agent: AgentIdentity {
                name: "recreated".into(),
                system_prompt: "You are helpful.".into(),
                personality_file: None,
                personality_files: vec![],
            },
        };
        let response = handle_apply(State(state.clone()), None, Json(submission()))
            .await
            .into_response();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["kind"], "errors");
        assert!(
            result["errors"][0]["message"]
                .as_str()
                .unwrap()
                .contains("recreated")
        );
        assert!(!state.config.read().agents.contains_key("recreated"));
        assert_eq!(
            std::fs::read(&state.config.read().config_path).unwrap(),
            disk_before
        );
        assert!(!workspace.exists());

        drop(cleanup);
        let response = handle_apply(State(state.clone()), None, Json(submission()))
            .await
            .into_response();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["kind"], "applied", "{result}");
        assert!(state.config.read().agents.contains_key("recreated"));
    }

    /// The HTTP adapter is a first-run surface of its own: a POST to
    /// `/api/quickstart/apply` must persist the same provider, webhook, and
    /// agent bindings the shared apply core writes.
    #[tokio::test]
    async fn first_run_http_apply_persists_provider_webhook_and_agent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.gateway.require_pairing = false;
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config.save().await.unwrap();

        let state = crate::api::tests::test_state(config.clone());
        let auth = Arc::new(
            crate::principal_gate::GatewayInboundAuth::from_config(
                &config,
                Arc::clone(&state.pairing),
            )
            .unwrap(),
        );
        let router = crate::config_admin_router(crate::principal_gate::ConfigRouteAuth::new(
            &auth,
            &state.config,
        ))
        .with_state(state);

        let submission = BuilderSubmission {
            model_provider: SelectorChoice::Fresh(ModelProviderChoice {
                provider_type: "anthropic".into(),
                alias: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
                fields: std::collections::HashMap::from([(
                    "api_key".into(),
                    "placeholder-api-key".into(),
                )]),
            }),
            risk_profile: SelectorChoice::Fresh("balanced".into()),
            runtime_profile: SelectorChoice::Fresh("balanced".into()),
            memory: SelectorChoice::Fresh(MemoryChoice::Sqlite),
            channels: vec![SelectorChoice::Fresh(ChannelQuickStart {
                channel_type: "webhook".into(),
                alias: "hooks".into(),
                fields: std::collections::HashMap::from([
                    ("port".into(), "9137".into()),
                    ("secret".into(), "placeholder-webhook-secret".into()),
                ]),
            })],
            peer_groups: vec![],
            agent: AgentIdentity {
                name: "bot".into(),
                system_prompt: "You are helpful.".into(),
                personality_file: None,
                personality_files: vec![],
            },
        };

        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/quickstart/apply")
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&submission).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["kind"], "applied", "{result}");

        let raw_text = std::fs::read_to_string(tmp.path().join("config.toml")).unwrap();
        let raw: toml::Value = toml::from_str(&raw_text).unwrap();
        let reloaded = zeroclaw_config::migration::migrate_to_current(&raw_text).unwrap();
        reloaded
            .validate()
            .expect("HTTP first-run config must validate");

        let agent = reloaded.agents.get("bot").expect("agent persisted");
        assert_eq!(
            agent
                .channels
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            vec!["webhook.hooks".to_string()],
        );
        assert_eq!(agent.model_provider.as_str(), "anthropic.anthropic");

        let webhook = reloaded
            .channels
            .webhook
            .get("hooks")
            .expect("webhook block persisted");
        assert_eq!(webhook.port, 9137);
        assert!(webhook.enabled);
        let store = SecretStore::new(tmp.path(), true);
        assert_eq!(
            store
                .decrypt(webhook.secret.as_deref().expect("secret persisted"))
                .unwrap(),
            "placeholder-webhook-secret"
        );
        assert_eq!(
            raw["providers"]["models"]["anthropic"]["anthropic"]["model"].as_str(),
            Some("claude-sonnet-4-5")
        );
        assert_eq!(
            store
                .decrypt(
                    raw["providers"]["models"]["anthropic"]["anthropic"]["api_key"]
                        .as_str()
                        .expect("api_key persisted")
                )
                .unwrap(),
            "placeholder-api-key"
        );
    }
}

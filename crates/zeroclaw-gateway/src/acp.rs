//! ACP-over-WebSocket gateway endpoint.

use super::AppState;
use axum::{
    extract::{
        Extension, Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::HeaderMap,
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::sync::Arc;
use tokio::sync::mpsc;
use zeroclaw_channels::orchestrator::acp_server::{
    AcpServer, AcpServerConfig, OperatorRouteMeta, OperatorRouteProbe,
};

const ACP_WS_PROTOCOL: &str = "zeroclaw.acp.v1";

#[derive(Debug, Deserialize)]
pub struct AcpQuery {
    token: Option<String>,
    /// Connection-scoped default agent alias. Used when `session/new` omits
    /// `agentAlias`, so spec-vanilla one-agent-per-endpoint ACP clients can
    /// address each configured agent via its own URL. Validated exactly like
    /// an explicit `agentAlias` at `session/new`; ignored by session restore.
    agent: Option<String>,
}

pub async fn handle_ws_acp(
    State(state): State<AppState>,
    dashboard: Option<Extension<Arc<crate::dashboard_session::DashboardAuth>>>,
    dashboard_caller: Option<Extension<crate::dashboard_session::DashboardCaller>>,
    dashboard_session: Option<Extension<Arc<crate::dashboard_session::SessionAuth>>>,
    codex_usage_lookup: Option<Extension<Arc<dyn crate::api_codex_usage::CodexUsageLookup>>>,
    Query(params): Query<AcpQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    // Dashboard WebSocket clients authenticate with the signed-in session
    // cookie, while native ACP clients use the pairing token. Keep both
    // entrances on the same ACP handler so browser sessions do not need to
    // expose or retain a pairing token.
    // Prefer the request extension installed by the dashboard layer. The
    // task-local remains a fallback for direct in-process callers, while the
    // extension survives the WebSocket upgrade boundary explicitly.
    let caller = dashboard_caller
        .map(|Extension(caller)| caller)
        .or_else(crate::dashboard_session::current_caller);
    let dashboard_session = dashboard_session.map(|Extension(session)| session);
    let session = dashboard_session.clone().or_else(|| match caller.as_ref() {
        Some(crate::dashboard_session::DashboardCaller::Session(session)) => Some(session.clone()),
        _ => None,
    });
    // The request layer admitted the cookie before the upgrade, but the
    // upgrade can be queued behind a policy change. Re-resolve the same
    // session against the current authority before deciding whether this
    // socket may receive operator-only route metadata.
    let caller = match (dashboard.as_ref(), session.as_ref()) {
        (Some(Extension(auth)), Some(session)) => Some(auth.recheck(&state, session).await),
        _ => caller,
    };
    // Use the rechecked session as the sole authority snapshot. Keeping the
    // request-time `SessionAuth` here would make operator metadata depend on
    // a stale grant set when policy changed while the upgrade was queued.
    let session = match caller.as_ref() {
        Some(crate::dashboard_session::DashboardCaller::Session(session)) => Some(session.clone()),
        _ => None,
    };
    let dashboard_subject = session
        .as_ref()
        .map(|session| session.principal().id.0.clone());
    // The raw session was admitted by the dashboard layer for this upgrade;
    // keep its operator grant with the socket. A later policy change is
    // handled by the dashboard session watch, while the request-time grant is
    // what determines the metadata contract for this connection.
    let session_watch = match (
        dashboard.as_ref().map(|Extension(auth)| Arc::clone(auth)),
        session.clone(),
    ) {
        (Some(auth), Some(session)) => Some(crate::dashboard_session::SessionWatch::new(
            auth, session, true, &state,
        )),
        _ => None,
    };
    let dashboard_operator = session.as_ref().is_some_and(|session| session.is_admin());
    if state.pairing.require_pairing() {
        let token = extract_ws_token(&headers, params.token.as_deref()).unwrap_or("");
        if !state.pairing.is_authenticated(token) && dashboard_subject.is_none() {
            return (
                axum::http::StatusCode::UNAUTHORIZED,
                "Unauthorized - provide Authorization header, Sec-WebSocket-Protocol bearer, or ?token= query param",
            )
                .into_response();
        }
    }

    let ws = if headers
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|protos| protos.split(',').any(|p| p.trim() == ACP_WS_PROTOCOL))
    {
        ws.protocols([ACP_WS_PROTOCOL])
    } else {
        ws
    };

    let subject = extract_ws_token(&headers, params.token.as_deref())
        .and_then(|token| state.pairing.authenticate_and_hash(token))
        .or(dashboard_subject);
    let pairing_subject = extract_ws_token(&headers, params.token.as_deref())
        .and_then(|token| state.pairing.authenticate_and_hash(token));
    ws.on_upgrade(move |socket| {
        handle_socket(
            socket,
            state,
            params.agent,
            subject,
            pairing_subject,
            session_watch,
            dashboard_operator,
            codex_usage_lookup.map(|Extension(lookup)| lookup),
        )
    })
    .into_response()
}

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    default_agent: Option<String>,
    subject: Option<String>,
    pairing_subject: Option<String>,
    mut session_watch: Option<crate::dashboard_session::SessionWatch>,
    dashboard_operator: bool,
    codex_usage_lookup: Option<Arc<dyn crate::api_codex_usage::CodexUsageLookup>>,
) {
    let (mut sender, mut receiver) = socket.split();
    let (input_tx, input_rx) = mpsc::channel::<String>(256);
    let (output_tx, mut output_rx) = mpsc::channel::<String>(256);
    let codex_usage_lookup: Arc<dyn crate::api_codex_usage::CodexUsageLookup> =
        codex_usage_lookup.unwrap_or_else(|| Arc::new(crate::api_codex_usage::NativeCodexUsage));

    let config = state.config.read().clone();
    let acp_config = AcpServerConfig {
        max_sessions: config.acp.max_sessions,
        session_timeout_secs: config.acp.session_timeout_secs,
    };
    let store =
        tokio::task::spawn_blocking(move || zeroclaw_session_host::open_repository(&config))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|result| result)
            .map(Arc::new)
            .inspect_err(|e| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": e.to_string()})),
                    "Failed to open ACP session store"
                );
            })
            .ok();
    let canvas_store = state.canvas_store.clone();
    let operator_check = session_watch
        .as_ref()
        .map(crate::dashboard_session::SessionWatch::operator_check)
        .map(Arc::new);
    let operator_route_probe: Option<OperatorRouteProbe> =
        (operator_check.is_some() || pairing_subject.is_some()).then(|| {
            let pairing = Arc::clone(&state.pairing);
            let operator_check = operator_check.clone();
            let pairing_subject = pairing_subject.clone();
            Arc::new(move |agent: &zeroclaw_runtime::agent::Agent| {
                crate::api_codex_usage::operator(
                    &pairing,
                    pairing_subject.as_deref(),
                    operator_check
                        .as_ref()
                        .map_or(dashboard_operator, |check| check()),
                )
                .then(|| {
                    let route = crate::codex_usage_route::active_route_installed_for_session(agent);
                    OperatorRouteMeta {
                        codex_usage_available:
                            crate::codex_usage_route::supports_installed_for_session(agent),
                        active_route: serde_json::json!({
                            "primaryProviderRef": route.primary_provider_ref,
                            "primaryModel": route.primary_model,
                            "promptRouted": route.prompt_routed,
                        }),
                    }
                })
            }) as OperatorRouteProbe
        });
    let server = if let Some(store) = store {
        AcpServer::new_with_live_config_and_writer_and_store(
            state.config.clone(),
            state.agent_lifecycle.clone(),
            acp_config,
            output_tx.clone(),
            store,
        )
        .with_canvas_store(canvas_store)
        .with_sop_engine(state.sop_engine.clone(), state.sop_audit.clone())
        .with_cost_tracker(state.cost_tracker.clone())
        .with_allow_webchat_policy(true)
        .with_operator_route_probe(operator_route_probe.clone())
        .with_connection_default_agent(default_agent)
    } else {
        AcpServer::new_with_live_config_and_writer(
            state.config.clone(),
            state.agent_lifecycle.clone(),
            acp_config,
            output_tx.clone(),
        )
        .with_canvas_store(canvas_store)
        .with_sop_engine(state.sop_engine.clone(), state.sop_audit.clone())
        .with_cost_tracker(state.cost_tracker.clone())
        .with_allow_webchat_policy(true)
        .with_operator_route_probe(operator_route_probe)
        .with_connection_default_agent(default_agent)
    };
    let subject_for_history = subject.clone();
    let server = server.with_principal_id(subject);
    let server = if let Some(source) = state.native_sessions.clone() {
        let authorized_state = state.clone();
        server.with_session_history(
            source,
            Arc::new(move |alias, stream| {
                crate::session_history::authority(
                    &authorized_state,
                    stream,
                    alias,
                    subject_for_history.as_deref(),
                )
            }),
        )
    } else {
        server
    };
    let server = Arc::new(server);
    let custom_output_tx = output_tx.clone();

    let server_for_task = Arc::clone(&server);
    let server_task = zeroclaw_spawn::spawn!(server_for_task.run_messages(input_rx));

    let output_task = zeroclaw_spawn::spawn!(async move {
        while let Some(line) = output_rx.recv().await {
            if sender.send(Message::Text(line.into())).await.is_err() {
                break;
            }
        }
    });

    loop {
        let message = tokio::select! {
            biased;
            code = crate::dashboard_session::session_lost(&mut session_watch, &state) => {
                let _ = code;
                // The output bridge owns the sink. Dropping the input side
                // and aborting that bridge closes the socket without leaving
                // a second concurrent writer or moving the sink twice.
                output_task.abort();
                break;
            }
            message = receiver.next() => message,
        };
        let Some(message) = message else { break };
        match message {
            Ok(Message::Text(text)) => {
                let text = text.to_string();
                if let Some(watch) = session_watch.as_mut()
                    && let Err(code) = watch.admits_now(&state).await
                {
                    let _ = sender
                        .send(Message::Close(Some(CloseFrame {
                            code: code.into(),
                            reason: "session access lost".into(),
                        })))
                        .await;
                    break;
                }
                if handle_codex_usage_request(
                    &text,
                    &state,
                    &server,
                    &session_watch,
                    pairing_subject.as_deref(),
                    Arc::clone(&codex_usage_lookup),
                    &custom_output_tx,
                )
                .await
                {
                    continue;
                }
                if input_tx.send(text).await.is_err() {
                    break;
                }
            }
            Ok(Message::Binary(bytes)) => match String::from_utf8(bytes.to_vec()) {
                Ok(text) => {
                    if let Some(watch) = session_watch.as_mut()
                        && let Err(code) = watch.admits_now(&state).await
                    {
                        let _ = sender
                            .send(Message::Close(Some(CloseFrame {
                                code: code.into(),
                                reason: "session access lost".into(),
                            })))
                            .await;
                        break;
                    }
                    if handle_codex_usage_request(
                        &text,
                        &state,
                        &server,
                        &session_watch,
                        pairing_subject.as_deref(),
                        Arc::clone(&codex_usage_lookup),
                        &custom_output_tx,
                    )
                    .await
                    {
                        continue;
                    }
                    if input_tx.send(text).await.is_err() {
                        break;
                    }
                }
                Err(e) => ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "ACP WebSocket received non-UTF-8 binary frame"
                ),
            },
            Ok(Message::Close(_)) => break,
            Ok(Message::Ping(_) | Message::Pong(_)) => {}
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("Connection reset without closing handshake")
                    || msg.contains("Connection closed normally")
                {
                    ::zeroclaw_log::record!(
                        DEBUG,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
                        "ACP WebSocket closed without handshake"
                    );
                } else {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                        "ACP WebSocket receive error"
                    );
                }
                break;
            }
        }
    }

    drop(input_tx);

    if let Err(e) = server_task.await {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
            "ACP WebSocket server task panicked"
        );
    }
    output_task.abort();
    ::zeroclaw_log::record!(
        DEBUG,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
        "ACP WebSocket disconnected"
    );
}

async fn handle_codex_usage_request(
    text: &str,
    state: &AppState,
    server: &Arc<AcpServer>,
    session_watch: &Option<crate::dashboard_session::SessionWatch>,
    pairing_subject: Option<&str>,
    lookup: Arc<dyn crate::api_codex_usage::CodexUsageLookup>,
    output: &mpsc::Sender<String>,
) -> bool {
    let Ok(request) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    if request.get("method").and_then(serde_json::Value::as_str)
        != Some("_zeroclaw/session/codex_usage")
    {
        return false;
    }
    let id = request
        .get("id")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let request_id = id.as_u64().unwrap_or(1);
    let operator_check = session_watch
        .as_ref()
        .map(crate::dashboard_session::SessionWatch::operator_check)
        .map(Arc::new);
    let is_operator = || operator_check.as_ref().is_some_and(|check| check());
    let permitted =
        crate::api_codex_usage::operator(&state.pairing, pairing_subject, is_operator());
    let result = if !permitted {
        crate::api_codex_usage::unavailable(request_id, "not_permitted")
    } else {
        let Some(session_id) = request
            .get("params")
            .and_then(|params| params.get("sessionId").or_else(|| params.get("session_id")))
            .and_then(serde_json::Value::as_str)
        else {
            return send_codex_usage_reply(
                output,
                id,
                crate::api_codex_usage::unavailable(request_id, "route_unavailable"),
            )
            .await;
        };
        let snapshot = server
            .inspect_idle_gateway_session(session_id, |agent, alias, revision, generation| {
                crate::codex_usage_route::installed_for_session(agent).map(|(config, route)| {
                    (
                        config.clone(),
                        route.to_owned(),
                        alias.to_owned(),
                        revision,
                        generation,
                    )
                })
            })
            .await
            .flatten();
        let Some((config, route, alias, revision, generation)) = snapshot else {
            return send_codex_usage_reply(
                output,
                id,
                crate::api_codex_usage::unavailable(request_id, "route_unavailable"),
            )
            .await;
        };
        let result = crate::api_codex_usage::check(
            request_id,
            || crate::api_codex_usage::operator(&state.pairing, pairing_subject, is_operator()),
            || Some((&config, route.as_str())),
            lookup.as_ref(),
        )
        .await;
        let still_current = server
            .inspect_idle_gateway_session(
                session_id,
                |agent, current_alias, current_revision, current_generation| {
                    let live_config = state.config.read();
                    let live_route =
                        crate::codex_usage_route::configured(&live_config, current_alias);
                    current_alias == alias
                        && Some(live_config.revision()) == revision
                        && current_revision == revision
                        && current_generation == generation
                        && live_route == Some(route.as_str())
                        && crate::codex_usage_route::installed_for_session(agent)
                            .is_some_and(|(_, current_route)| current_route == route)
                },
            )
            .await
            .unwrap_or(false);
        if still_current {
            result
        } else {
            crate::api_codex_usage::unavailable(request_id, "route_unavailable")
        }
    };
    send_codex_usage_reply(output, id, result).await
}

async fn send_codex_usage_reply(
    output: &mpsc::Sender<String>,
    id: serde_json::Value,
    result: serde_json::Value,
) -> bool {
    output
        .send(serde_json::json!({"jsonrpc":"2.0", "id": id, "result": result}).to_string())
        .await
        .is_ok()
}

fn extract_ws_token<'a>(headers: &'a HeaderMap, query_token: Option<&'a str>) -> Option<&'a str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|auth| auth.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .or_else(|| {
            headers
                .get(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|v| v.to_str().ok())
                .and_then(|protocols| {
                    protocols
                        .split(',')
                        .map(str::trim)
                        .find_map(|p| p.strip_prefix("bearer."))
                })
                .filter(|token| !token.is_empty())
        })
        .or_else(|| query_token.filter(|token| !token.is_empty()))
}

#[cfg(test)]
mod tests {
    //! Front-door proof for the gateway ACP surface.
    //!
    //! The `session/new` unit tests in `zeroclaw-channels` call
    //! `handle_session_new` directly; they prove the shared handler but cross
    //! neither user boundary. This test drives the *real* `/acp` WebSocket
    //! route: it boots the full gateway via `run_gateway` (so the request
    //! passes through the axum router, the pairing/subprotocol middleware in
    //! `handle_ws_acp`, the `on_upgrade` bridge, and `run_messages`), then
    //! connects a real WebSocket client and issues `session/new` with an
    //! omitted `cwd`. It asserts the returned `workspaceDir` is exactly the
    //! per-agent workspace — the behavior this PR introduces — rather than the
    //! daemon process CWD.

    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    /// On-disk-equivalent of the channels-crate `make_test_config`: a fake
    /// `anthropic.default` provider (model name only, no key — agent
    /// construction is offline) and one dispatchable agent `test-agent`, with
    /// `config_path` pinned so `agent_workspace_dir` resolves under the temp
    /// install root. Pairing is disabled so the WS client needs no token.
    fn front_door_config(install_root: &std::path::Path) -> zeroclaw_config::schema::Config {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, AnthropicModelProviderConfig, Config, ModelProviderConfig,
            RiskProfileConfig, RuntimeProfileConfig,
        };

        let mut cfg = Config {
            data_dir: install_root.join("data"),
            config_path: install_root.join("config.toml"),
            ..Config::default()
        };
        cfg.gateway.require_pairing = false;
        cfg.providers.models.anthropic.insert(
            "default".to_string(),
            AnthropicModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("claude-haiku-4-5".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        cfg.risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        cfg.runtime_profiles
            .insert("default".to_string(), RuntimeProfileConfig::default());
        cfg.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "anthropic.default".into(),
                risk_profile: "default".into(),
                runtime_profile: "default".into(),
                ..Default::default()
            },
        );
        cfg
    }

    #[tokio::test]
    async fn acp_ws_front_door_omitted_cwd_uses_agent_workspace() {
        // `run_gateway` binds the process-global pricing config handle.
        let _pricing_binding = crate::PRICING_BINDING_TEST_LOCK.lock().await;
        let tmp = tempfile::tempdir().unwrap();
        let install_root = tmp.path();
        let cfg = front_door_config(install_root);
        std::fs::create_dir_all(&cfg.data_dir).unwrap();
        let expected_ws = cfg
            .agent_workspace_dir("test-agent")
            .to_string_lossy()
            .into_owned();

        // Reserve an ephemeral port, then hand it to the gateway.
        let probe = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
        let (reload_tx, _reload_rx) = tokio::sync::watch::channel(false);
        let reload_controls = zeroclaw_runtime::daemon::GatewayReloadControls::standalone(
            shutdown_tx.clone(),
            reload_tx,
        );

        let server = zeroclaw_spawn::spawn!(crate::run_gateway(
            "127.0.0.1",
            port,
            cfg,
            None,
            Some(reload_controls),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));

        // Wait until the gateway is accepting TCP connections.
        let addr = format!("127.0.0.1:{port}");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("gateway should accept connections");

        let url = format!("ws://127.0.0.1:{port}/acp");
        let (mut ws, _resp) = tokio_tungstenite::connect_async(&url)
            .await
            .expect("WebSocket upgrade on /acp should succeed");

        ws.send(Message::Text(
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
        ws.send(Message::Text(
            serde_json::json!({
                "jsonrpc":"2.0","id":2,"method":"session/new",
                "params":{"agentAlias":"test-agent"}
            })
            .to_string()
            .into(),
        ))
        .await
        .unwrap();

        let workspace_dir = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while let Some(msg) = ws.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(_) => continue,
                    Err(e) => panic!("WebSocket read error: {e}"),
                };
                let value: serde_json::Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                if value.get("id").and_then(|i| i.as_i64()) == Some(2) {
                    if let Some(err) = value.get("error") {
                        panic!("session/new returned an error: {err}");
                    }
                    assert!(value.get("result").is_some());
                    // Without pairing no caller is the operator.
                    for field in ["codexUsageAvailable", "activeRoute"] {
                        assert!(
                            value["result"]["_meta"]["zeroclaw"].get(field).is_none(),
                            "{value}"
                        );
                    }
                    return value["result"]["workspaceDir"].as_str().map(String::from);
                }
            }
            None
        })
        .await
        .expect("session/new response should arrive before timeout");

        shutdown_tx.send(true).ok();
        server.abort();

        assert_eq!(
            workspace_dir.as_deref(),
            Some(expected_ws.as_str()),
            "omitted-cwd session/new over the real /acp WebSocket route must \
             return the per-agent workspace, not the daemon CWD"
        );
    }
}

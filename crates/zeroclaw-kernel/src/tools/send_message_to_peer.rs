//! Agent-loop tool that sends a message to a configured peer on a
//! shared channel.

use crate::agent::cost::{
    TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE, ToolLoopCostTrackingContext, TurnUsage,
    tool_loop_cost_tracking_context_for_agent,
};
use crate::announcement::deliver_announcement_addressed;
use crate::control_plane::task_registry::OwnedTask;
use crate::control_plane::{
    ControlPlaneHandle, TaskKind, TaskRecord, TaskRegistry, TaskStatus,
    control_plane as global_control_plane,
};
use crate::live_config_authority::{AgentExecutionAdmission, AgentExecutionCapability};
use crate::peers::resolve_peer_set;
use crate::security::SecurityPolicy;
use crate::security::policy::ToolOperation;
use anyhow::Result;
use async_trait::async_trait;
use chrono::Utc;
use futures_util::FutureExt;
use parking_lot::Mutex;
use serde_json::json;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::channel::{PeerAddressing, PeerRouteError};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::multi_agent::{PeerRouteLookup, lookup_peer_route};
use zeroclaw_config::schema::Config;
use zeroclaw_tools::send_via::routed_peer;

const PEER_CANCEL_ERROR: &str = "cancelled by sender request";

fn peer_inbox_cancels() -> &'static Mutex<HashMap<String, CancellationToken>> {
    static CANCELS: std::sync::OnceLock<Mutex<HashMap<String, CancellationToken>>> =
        std::sync::OnceLock::new();
    CANCELS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_peer_inbox_cancel(task_id: &str) -> CancellationToken {
    let token = CancellationToken::new();
    peer_inbox_cancels()
        .lock()
        .insert(task_id.to_string(), token.clone());
    token
}

fn take_peer_inbox_cancel(task_id: &str) -> Option<CancellationToken> {
    peer_inbox_cancels().lock().remove(task_id)
}

fn peer_inbox_visible_to_sender(task: &TaskRecord, sender_alias: &str) -> bool {
    task.kind == TaskKind::PeerInbox
        && task.principal_id.as_deref() == Some(sender_alias)
        && task
            .originator_route
            .as_deref()
            .is_none_or(|route| !route.starts_with("plugin:"))
}

/// Send a message to a peer on a shared channel. Bound to a single
/// calling agent's alias; the tool validates every send against that
/// agent's resolved peer set.
pub struct SendMessageToPeerTool {
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    sender_alias: String,
    description: String,
    /// The capabilities and principal the sending turn was built from. When
    /// bound, the recipient's in-process turn runs through them, so it uses
    /// the sender's sources and resolves for the same principal. Empty only
    /// for a registry no capability entry point bound.
    capabilities: crate::composition::CapabilitySlot,
    task_control_plane: Option<ControlPlaneHandle>,
    execution_capability: Option<AgentExecutionCapability>,
    security: Arc<SecurityPolicy>,
}

impl SendMessageToPeerTool {
    /// Derive the sender's policy, propagating profile and workspace errors.
    pub fn new(config: Arc<Config>, sender_alias: impl Into<String>) -> Result<Self> {
        Self::new_with_capability(config, sender_alias, None)
    }

    /// Derive the sender's policy before binding recipient admission capability.
    pub fn new_with_capability(
        config: Arc<Config>,
        sender_alias: impl Into<String>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Result<Self> {
        let sender_alias = sender_alias.into();
        let security = Arc::new(SecurityPolicy::for_agent(config.as_ref(), &sender_alias)?);
        Ok(Self::new_with_live_config_security_and_capability(
            config,
            sender_alias,
            None,
            security,
            execution_capability,
        ))
    }

    /// The config one send is resolved against: the live view when the tool
    /// has one, so peer membership, channel bindings, and peer routes
    /// reflect the latest reload, and all checks in a send agree.
    fn current_config(&self) -> Arc<Config> {
        self.live_config.as_ref().map_or_else(
            || Arc::clone(&self.config),
            |live| Arc::new(live.snapshot()),
        )
    }

    pub fn new_with_security(
        config: Arc<Config>,
        sender_alias: impl Into<String>,
        security: Arc<SecurityPolicy>,
    ) -> Self {
        Self::new_with_live_config_security_and_capability(
            config,
            sender_alias,
            None,
            security,
            None,
        )
    }

    pub(crate) fn new_with_live_config_security_and_capability(
        config: Arc<Config>,
        sender_alias: impl Into<String>,
        live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
        security: Arc<SecurityPolicy>,
        execution_capability: Option<AgentExecutionCapability>,
    ) -> Self {
        let sender_alias = sender_alias.into();
        let description = build_description();
        Self {
            config,
            live_config,
            sender_alias,
            description,
            capabilities: Arc::new(std::sync::OnceLock::new()),
            task_control_plane: None,
            execution_capability,
            security,
        }
    }

    /// The slot this tool reads its capabilities from, for the registry that
    /// builds it to hand to the owning entry point.
    pub(crate) fn capabilities_slot(&self) -> crate::composition::CapabilitySlot {
        Arc::clone(&self.capabilities)
    }

    pub fn with_control_plane(mut self, handle: ControlPlaneHandle) -> Self {
        self.task_control_plane = Some(handle);
        self
    }

    async fn cancel_peer_inbox_task(&self, args: &serde_json::Value) -> Result<ToolResult> {
        let task_id = args
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                anyhow::Error::msg(crate::i18n::get_required_cli_string(
                    "peer-delivery-cancel-missing-task-id",
                ))
            })?;
        if uuid::Uuid::parse_str(task_id).is_err() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string_with_args(
                    "peer-delivery-cancel-invalid-task-id",
                    &[("task_id", task_id)],
                )),
            });
        }

        let control_plane = match self
            .task_control_plane
            .clone()
            .or_else(|| global_control_plane().cloned())
        {
            Some(handle) => handle,
            None => {
                let config = self.current_config();
                match crate::control_plane::non_daemon_control_plane(&config.data_dir).await {
                    Ok(handle) => handle,
                    Err(error) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(crate::i18n::get_required_cli_string_with_args(
                                "peer-delivery-control-plane-unavailable",
                                &[("error", &format!("{error:#}"))],
                            )),
                        });
                    }
                }
            }
        };

        let Some(snapshot) = control_plane.store.get_snapshot(task_id).await? else {
            return Ok(peer_cancel_not_found(task_id));
        };
        if !peer_inbox_visible_to_sender(&snapshot.task, &self.sender_alias) {
            return Ok(peer_cancel_not_found(task_id));
        }
        if snapshot.task.status != TaskStatus::Running {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string_with_args(
                    "peer-delivery-cancel-not-running",
                    &[
                        ("task_id", task_id),
                        ("status", &format!("{:?}", snapshot.task.status)),
                    ],
                )),
            });
        }

        // A standalone caller can read the daemon's store, but only the
        // process running this turn can signal it. Keep the token registered
        // until the worker exits, including if the store write fails.
        let Some(token) = peer_inbox_cancels().lock().get(task_id).cloned() else {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string_with_args(
                    "peer-delivery-cancel-not-local",
                    &[("task_id", task_id)],
                )),
            });
        };
        let won = control_plane
            .store
            .transition_terminal_if_owner(
                task_id,
                std::process::id(),
                &control_plane.boot_id,
                TaskStatus::Cancelled,
                None,
                Some(PEER_CANCEL_ERROR.into()),
            )
            .await?;
        if !won {
            let status = control_plane
                .store
                .get(task_id)
                .await?
                .map(|task| format!("{:?}", task.status))
                .unwrap_or_else(|| "missing".into());
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(crate::i18n::get_required_cli_string_with_args(
                    "peer-delivery-cancel-not-running",
                    &[("task_id", task_id), ("status", &status)],
                )),
            });
        }

        token.cancel();
        Ok(ToolResult {
            success: true,
            output: crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-cancelled",
                &[("task_id", task_id)],
            )
            .into(),
            error: None,
        })
    }
}

fn peer_cancel_not_found(task_id: &str) -> ToolResult {
    ToolResult {
        success: false,
        output: ToolOutput::default(),
        error: Some(crate::i18n::get_required_cli_string_with_args(
            "peer-delivery-cancel-not-found",
            &[("task_id", task_id)],
        )),
    }
}

#[async_trait]
impl Tool for SendMessageToPeerTool {
    fn requires_unrestricted_principal(&self) -> bool {
        // This path uses agent authority without carrying the session owner.
        true
    }

    fn name(&self) -> &str {
        "send_message_to_peer"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "description": "Optional. `send` (default) delivers a message. `cancel` stops one in-process peer turn this agent started, using the task_id returned at acceptance."
                },
                "channel": {
                    "type": "string",
                    "description": "Channel ref to deliver on (e.g. 'telegram.prod'). Must be one of the agent's configured channels and a channel the target peer also listens on."
                },
                "target": {
                    "type": "string",
                    "description": "Recipient identifier — a peer agent's alias or an external peer's username (e.g. '@operator')."
                },
                "message": {
                    "type": "string",
                    "description": "The message body to deliver."
                },
                "task_id": {
                    "type": "string",
                    "description": "Durable peer-inbox task ID returned by an accepted in-process send. Required for `cancel`."
                }
            },
            "required": []
        })
    }

    fn param_domains(&self) -> Vec<(&'static str, zeroclaw_api::tool::OptionDomain)> {
        use zeroclaw_api::tool::OptionDomain;
        vec![
            ("channel", OptionDomain::ChannelRefs),
            ("target", OptionDomain::PeerTargets),
        ]
    }

    async fn execute(&self, args: serde_json::Value) -> Result<ToolResult> {
        // Peer messaging starts another agent's turn or posts externally —
        // treat it as Act, matching a2a_send / spawn_subagent / delegate.
        if let Err(error) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "send_message_to_peer")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(error),
            });
        }

        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or("send");
        match action {
            "send" => {}
            "cancel" => return self.cancel_peer_inbox_task(&args).await,
            other => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(crate::i18n::get_required_cli_string_with_args(
                        "peer-delivery-unknown-action",
                        &[("action", other)],
                    )),
                });
            }
        }

        let channel = args
            .get("channel")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "channel"})),
                    "tool argument validation failed"
                );

                anyhow::Error::msg("Missing or empty 'channel' parameter")
            })?
            .to_string();
        let target = args
            .get("target")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "target"})),
                    "tool argument validation failed"
                );

                anyhow::Error::msg("Missing or empty 'target' parameter")
            })?
            .to_string();
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"param": "message"})),
                    "tool argument validation failed"
                );

                anyhow::Error::msg("Missing or empty 'message' parameter")
            })?
            .to_string();

        // Resolve admission and routing from the same live snapshot. A dotted
        // channel already inherits type-wide grants and honors instance ignores.
        let config = self.current_config();
        let resolved = resolve_peer_set(&config, &self.sender_alias);

        if !resolved.is_known_peer(&channel, &target) {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "target {target:?} is not on agent {alias:?}'s resolved peer set for channel {channel:?}; \
                     add a [peer_groups.<name>] entry that lists both this agent and the target before sending",
                    alias = self.sender_alias,
                )),
            });
        }

        // The agent must itself listen on the channel — the target may
        // be reachable on it via a peer group, but a sender can't
        // dispatch on a channel it isn't configured for.
        let agent_listens_on_channel = config
            .agents
            .get(&self.sender_alias)
            .map(|a| a.channels.iter().any(|c| c.as_str() == channel.as_str()))
            .unwrap_or(false);
        if !agent_listens_on_channel {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!(
                    "agent {alias:?} does not list channel {channel:?} on its `channels`; \
                     add the channel ref to [agents.{alias}.channels] before sending",
                    alias = self.sender_alias,
                )),
            });
        }

        let target_norm = target.trim_start_matches('@').to_ascii_lowercase();
        let target_is_agent = config
            .agents
            .keys()
            .any(|alias| alias.to_ascii_lowercase() == target_norm);

        if target_is_agent {
            // The target's resolved alias may differ in case from the
            // raw input ("@Beta" -> "beta"). Look up the canonical
            // alias once so the agent loop's `agent_alias` field
            // matches the [agents.<alias>] config key.
            let canonical = config
                .agents
                .keys()
                .find(|alias| alias.to_ascii_lowercase() == target_norm)
                .cloned()
                .unwrap_or_else(|| target.clone());

            let admission = self
                .execution_capability
                .as_ref()
                .map(|capability| capability.resolve_and_admit(&canonical))
                .transpose()?;
            let cfg = admission
                .as_ref()
                .map(AgentExecutionAdmission::config)
                .unwrap_or_else(|| Arc::clone(&config));
            let sender = self.sender_alias.clone();
            let recipient_alias = canonical.clone();
            let turn_recipient_alias = recipient_alias.clone();
            let body = message.clone();
            let live_config = self.live_config.clone();
            let control_plane = self
                .task_control_plane
                .clone()
                .or_else(|| global_control_plane().cloned());
            let control_plane = match control_plane {
                Some(handle) => handle,
                None => match crate::control_plane::non_daemon_control_plane(&cfg.data_dir).await {
                    Ok(handle) => handle,
                    Err(error) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::default(),
                            error: Some(crate::i18n::get_required_cli_string_with_args(
                                "peer-delivery-control-plane-unavailable",
                                &[("error", &format!("{error:#}"))],
                            )),
                        });
                    }
                },
            };
            let task_store = Arc::clone(&control_plane.store);
            let task = match admit_peer_inbox_task(
                Some(task_store.as_ref()),
                &control_plane.boot_id,
                &sender,
                &recipient_alias,
                &channel,
                || {},
            )
            .await
            {
                Ok(task) => task,
                Err(error) => {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "sender": sender,
                                "recipient": recipient_alias,
                                "channel": channel,
                                "error": format!("{error:#}"),
                            })),
                        "peer-message durable registration failed"
                    );
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::default(),
                        error: Some(crate::i18n::get_required_cli_string_with_args(
                            "peer-delivery-registration-failed",
                            &[("error", &format!("{error:#}"))],
                        )),
                    });
                }
            };
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(::serde_json::json!({
                        "task_id": &task.id,
                        "sender": &sender,
                        "recipient": &recipient_alias,
                        "channel": &channel,
                    })),
                "peer-message accepted for in-process delivery"
            );
            // Build the recipient's cost-tracking context from `&cfg` before
            // `cfg` moves into the recipient turn below — a detached
            // `zeroclaw_spawn::spawn!` task does not inherit the caller's
            // task-locals, so the recipient's turn would otherwise run with
            // no cost context and its spend would go unrecorded.
            let cost_ctx = tool_loop_cost_tracking_context_for_agent(&cfg, &recipient_alias);
            let turn_usage = cost_ctx
                .as_ref()
                .map(|_| Arc::new(Mutex::new(TurnUsage::default())));
            let bound = self.capabilities.get().cloned();
            let task_id = task.id.clone();
            // Captured here and restored inside the task: a detached spawn does
            // not inherit task-locals, so the recipient would otherwise rebuild
            // its full tool surface and escape the headless step's boundary.
            // Sibling tools (`delegate`, `spawn_subagent`) already carry the
            // active step scope across the same spawn edge.
            let parent_step_scope = crate::ports::sop::active_step_scope();
            let recipient_task_id = task.id.clone();
            let cancel_token = register_peer_inbox_cancel(&task.id);
            zeroclaw_spawn::spawn!(async move {
                let cancelled = cancel_token.clone();
                let result = zeroclaw_spawn::scope_durable_task_id(
                    Some(recipient_task_id),
                    crate::ports::sop::with_inherited_step_scope(
                        parent_step_scope,
                        async {
                            let internal_principal =
                                Some(zeroclaw_api::ingress::InternalPrincipal::PeerAgent {
                                    sender_alias: sender.clone(),
                                });
                            let turn: Pin<Box<dyn Future<Output = Result<String>> + Send + '_>> =
                                match bound {
                                Some(bound) => Box::pin(
                                    crate::agent::loop_::process_message_shared_with_capabilities(
                                        cfg,
                                        live_config,
                                        bound.capabilities,
                                        bound.principal,
                                        &turn_recipient_alias,
                                        &body,
                                        None,
                                        zeroclaw_api::ingress::TurnOrigin::AgentDirect,
                                        admission,
                                        internal_principal,
                                        Some(cancelled.clone()),
                                    ),
                                ),
                                None => Box::pin(
                                    crate::agent::loop_::process_message_shared_with_live_config_and_admission_and_principal(
                                        cfg,
                                        live_config,
                                        &turn_recipient_alias,
                                        &body,
                                        None,
                                        zeroclaw_api::ingress::TurnOrigin::AgentDirect,
                                        admission,
                                        internal_principal,
                                        Some(cancelled.clone()),
                                    ),
                                ),
                            };
                            tokio::select! {
                                () = cancelled.cancelled() => {
                                    Err(anyhow::Error::msg(PEER_CANCEL_ERROR))
                                }
                                result = run_peer_turn_with_panic_recovery(cost_ctx, turn_usage, turn) => {
                                    result
                                }
                            }
                        },
                    ),
                )
                .await;
                if cancel_token.is_cancelled() {
                    task.settle(
                        task_store.as_ref(),
                        TaskStatus::Cancelled,
                        None,
                        Some(PEER_CANCEL_ERROR.into()),
                        None,
                    )
                    .await;
                } else {
                    settle_peer_inbox_task(task_store.as_ref(), &task, result).await;
                }
                take_peer_inbox_cancel(&task.id);
            });

            return Ok(ToolResult {
                success: true,
                output: peer_acceptance_output(&canonical, &task_id).into(),
                error: None,
            });
        }

        // An external peer is the recipient, unless the operator routed it: a
        // route in one of the sender's own groups names where messages to the
        // peer are posted instead. Whether the channel needs (or accepts) a
        // route is the channel's own declaration, checked by the delivery
        // layer before anything is sent.
        let sender_groups = config
            .peer_groups
            .iter()
            .filter(|(_, group)| group.agents.iter().any(|a| a.as_str() == self.sender_alias))
            .map(|(name, group)| (name.as_str(), group));
        let route = match lookup_peer_route(sender_groups, &channel, &target) {
            PeerRouteLookup::Routed(route) => Some(route),
            PeerRouteLookup::Unrouted => None,
            PeerRouteLookup::Conflict(groups) => {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::default(),
                    error: Some(crate::i18n::get_required_cli_string_with_args(
                        "peer-delivery-route-conflict",
                        &[
                            ("target", &format!("{target:?}")),
                            ("channel", &channel),
                            ("groups", &groups.join(", ")),
                        ],
                    )),
                });
            }
        };
        let (recipient, addressing) = match &route {
            Some(route) => (
                route.destination.as_str(),
                PeerAddressing::Routed(routed_peer(route)),
            ),
            None => (target.as_str(), PeerAddressing::Peer),
        };
        let delivered = deliver_announcement_addressed(
            &config,
            &channel,
            recipient,
            None,
            zeroclaw_api::channel::LinkUnfurl::default(),
            &message,
            addressing,
        )
        .await;
        Ok(external_peer_delivery_result(
            &target,
            &channel,
            route.as_ref().map(|route| route.destination.as_str()),
            delivered,
        ))
    }
}

/// The tool result for a send to external peer `target` on `channel`, posted
/// in `destination` when a route supplied one.
fn external_peer_delivery_result(
    target: &str,
    channel: &str,
    destination: Option<&str>,
    delivered: Result<()>,
) -> ToolResult {
    let target = format!("{target:?}");
    let failure = |error: String| ToolResult {
        success: false,
        output: ToolOutput::default(),
        error: Some(error),
    };
    match (delivered, destination) {
        (Ok(()), None) => ToolResult {
            success: true,
            output: format!("delivered to external peer {target} on {channel}").into(),
            error: None,
        },
        (Ok(()), Some(destination)) => ToolResult {
            success: true,
            output: crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-routed",
                &[
                    ("target", &target),
                    ("channel", channel),
                    ("destination", destination),
                ],
            )
            .into(),
            error: None,
        },
        (Err(e), destination) => match (e.downcast_ref::<PeerRouteError>(), destination) {
            (Some(PeerRouteError::RouteRequired), _) => {
                failure(crate::i18n::get_required_cli_string_with_args(
                    "peer-delivery-route-required",
                    &[("target", &target), ("channel", channel)],
                ))
            }
            (Some(PeerRouteError::RoutesUnsupported), _) => {
                failure(crate::i18n::get_required_cli_string_with_args(
                    "peer-delivery-routes-unsupported",
                    &[("target", &target), ("channel", channel)],
                ))
            }
            (None, Some(destination)) => failure(crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-routed-failed",
                &[
                    ("target", &target),
                    ("channel", channel),
                    ("destination", destination),
                    ("error", &format!("{e:#}")),
                ],
            )),
            (None, None) => failure(format!("delivery failed: {e:#}")),
        },
    }
}

fn peer_acceptance_output(recipient_alias: &str, task_id: &str) -> String {
    crate::i18n::get_required_cli_string_with_args(
        "peer-delivery-accepted",
        &[("recipient", recipient_alias), ("task_id", task_id)],
    )
}

fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| (*message).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_string())
}

async fn run_peer_turn_with_panic_recovery<F>(
    cost_ctx: Option<ToolLoopCostTrackingContext>,
    turn_usage: Option<Arc<Mutex<TurnUsage>>>,
    inner: F,
) -> Result<String>
where
    F: std::future::Future<Output = Result<String>>,
{
    match AssertUnwindSafe(deliver_peer_turn_with_cost_scope(
        cost_ctx, turn_usage, inner,
    ))
    .catch_unwind()
    .await
    {
        Ok(result) => result,
        Err(payload) => Err(anyhow::Error::msg(format!(
            "peer recipient turn panicked: {}",
            panic_payload_message(payload.as_ref())
        ))),
    }
}

async fn admit_peer_inbox_task<F>(
    registry: Option<&dyn TaskRegistry>,
    owner_boot_id: &str,
    sender_alias: &str,
    recipient_alias: &str,
    channel: &str,
    dispatch: F,
) -> Result<OwnedTask>
where
    F: FnOnce(),
{
    let registry = registry.ok_or_else(|| {
        anyhow::Error::msg("in-process peer delivery requires an available durable task store")
    })?;
    let task = OwnedTask {
        id: uuid::Uuid::new_v4().to_string(),
        owner_pid: std::process::id(),
        owner_boot_id: owner_boot_id.to_string(),
    };
    let (parent_id, depth) = crate::control_plane::current_parent_link(registry).await;
    registry
        .create(TaskRecord {
            id: task.id.clone(),
            kind: TaskKind::PeerInbox,
            agent: recipient_alias.to_string(),
            status: TaskStatus::Running,
            owner_pid: task.owner_pid,
            owner_boot_id: task.owner_boot_id.clone(),
            heartbeat_at: None,
            depth,
            parent_id,
            originator_route: Some(channel.to_string()),
            originator_chain: Vec::new(),
            delivered: false,
            idem_key: None,
            principal_id: Some(sender_alias.to_string()),
            session_id: None,
            execution_epoch: 0,
            started_at: Utc::now().to_rfc3339(),
            finished_at: None,
        })
        .await?;
    dispatch();
    Ok(task)
}

async fn settle_peer_inbox_task(
    registry: &dyn TaskRegistry,
    task: &OwnedTask,
    result: Result<String>,
) -> bool {
    let (status, output, error) = match result {
        Ok(response) => (TaskStatus::Completed, Some(response), None),
        Err(error) => (TaskStatus::Failed, None, Some(format!("{error:#}"))),
    };
    task.settle(registry, status, output, error, None).await
}

/// Run `inner` under the recipient's cost-tracking task-locals so its usage
/// is recorded with recipient attribution and its provider calls participate
/// in the process-wide budget, mirroring the scope the gateway chat path
/// installs around `process_message` in
/// `zeroclaw-gateway/src/lib.rs`. Split out from `execute` so the
/// scope-install itself can be exercised directly in tests, independent of
/// the detached-spawn plumbing around it.
async fn deliver_peer_turn_with_cost_scope<F, T>(
    cost_ctx: Option<ToolLoopCostTrackingContext>,
    turn_usage: Option<Arc<Mutex<TurnUsage>>>,
    inner: F,
) -> T
where
    F: std::future::Future<Output = T>,
{
    TOOL_LOOP_TURN_USAGE
        .scope(
            turn_usage,
            TOOL_LOOP_COST_TRACKING_CONTEXT.scope(cost_ctx, inner),
        )
        .await
}

fn build_description() -> String {
    String::from(
        "Send a message to a peer agent or external peer (human, external bot) \
         on a shared channel. The target must be a member of a peer group both \
         this agent and the target agree on (or an external peer listed on the \
         shared group's `external_peers`). Cross-agent sends to non-peers are \
         rejected at the tool boundary; the channel send only happens after \
         the peer-set check passes. Use the current channel ref unless the user \
         explicitly names another allowed channel. Do not pass peer group names \
         as the `channel` parameter. An accepted in-process send returns a \
         task_id; pass action=cancel with that task_id to stop the recipient \
         turn this agent started.",
    )
}

const MAX_PEER_MAP_CHANNELS: usize = 6;
const MAX_PEER_MAP_ITEMS: usize = 8;
const MAX_PEER_MAP_CHARS: usize = 4_000;
const MAX_PROMPT_VALUE_CHARS: usize = 80;

#[must_use]
pub fn render_sender_peer_map_for_channel(
    config: &Config,
    sender_alias: &str,
    current_channel_ref: &str,
) -> String {
    let Some(agent) = config.agents.get(sender_alias) else {
        return String::new();
    };

    let resolved = resolve_peer_set(config, sender_alias);
    let agent_channels: Vec<&str> = agent.channels.iter().map(|c| c.as_str()).collect();
    let channel_keys: std::collections::BTreeSet<String> = resolved
        .agent_peers
        .keys()
        .chain(resolved.external_peers.keys())
        .filter(|channel_key| channel_matches_group(current_channel_ref, channel_key))
        .cloned()
        .collect();
    if channel_keys.is_empty() {
        return String::new();
    }

    let total_channels = channel_keys.len();
    let shown_channels: Vec<String> = channel_keys
        .iter()
        .take(MAX_PEER_MAP_CHANNELS)
        .cloned()
        .collect();

    let mut rows = Vec::new();
    for channel_key in shown_channels {
        let channel_refs =
            matching_current_channel_refs(&agent_channels, &channel_key, current_channel_ref);
        let channel_hint = if channel_refs.is_empty() {
            format!(
                "current channel ref {} is not listed in this agent's configured channels",
                prompt_value(current_channel_ref)
            )
        } else {
            format!("use channel ref {}", format_prompt_list(&channel_refs))
        };

        let group_names = group_names_for_channel(config, sender_alias, &channel_key);
        let agent_peers: Vec<String> = agent_peers_for_current_channel(
            config,
            resolved.agent_peers.get(&channel_key),
            current_channel_ref,
        )
        .into_iter()
        .filter(|peer| {
            !resolved.is_ignored(&channel_key, peer)
                && !resolved.is_ignored(current_channel_ref, peer)
        })
        .collect();
        let external_peers: Vec<String> = set_values(resolved.external_peers.get(&channel_key))
            .into_iter()
            .filter(|peer| {
                !resolved.is_ignored(&channel_key, peer)
                    && !resolved.is_ignored(current_channel_ref, peer)
            })
            .collect();

        rows.push(format!(
            "- Channel scope {}: {channel_hint}; peer groups: {}; agent peers: {}; external peers: {}.",
            prompt_value(&channel_key),
            format_prompt_list(&group_names),
            format_prompt_list(&agent_peers),
            format_prompt_list(&external_peers)
        ));
    }

    let mut omitted_channels = total_channels.saturating_sub(MAX_PEER_MAP_CHANNELS);
    let mut peer_map = format_peer_map(sender_alias, &rows, omitted_channels);
    while peer_map.len() > MAX_PEER_MAP_CHARS && !rows.is_empty() {
        rows.pop();
        omitted_channels += 1;
        peer_map = format_peer_map(sender_alias, &rows, omitted_channels);
    }

    peer_map
}

fn format_peer_map(sender_alias: &str, rows: &[String], omitted_channels: usize) -> String {
    let mut row_text = rows.join("\n");
    if omitted_channels > 0 {
        if !row_text.is_empty() {
            row_text.push('\n');
        }
        row_text.push_str(&format!(
            "- {omitted_channels} more channel scopes omitted from this prompt map."
        ));
    }

    format!(
        "Current-channel peer map for agent {}:\n{}\n\
         For collective wording like \"the whole team\" or a peer group name, send only to the listed agent peers unless the user explicitly names external peers. \
         Do not pass peer group names as the `channel` parameter; pass one of the listed channel refs.",
        prompt_value(sender_alias),
        row_text
    )
}

fn group_names_for_channel(config: &Config, sender_alias: &str, channel_key: &str) -> Vec<String> {
    let mut names: Vec<String> = config
        .peer_groups
        .iter()
        .filter(|(_, group)| {
            group.channel == channel_key
                && group
                    .agents
                    .iter()
                    .any(|member| member.as_str() == sender_alias)
        })
        .map(|(name, _)| name.clone())
        .collect();
    names.sort();
    names
}

fn set_values(set: Option<&std::collections::BTreeSet<String>>) -> Vec<String> {
    set.map(|set| set.iter().cloned().collect())
        .unwrap_or_default()
}

fn agent_peers_for_current_channel(
    config: &Config,
    set: Option<&std::collections::BTreeSet<String>>,
    current_channel_ref: &str,
) -> Vec<String> {
    set.map(|set| {
        set.iter()
            .filter(|alias| agent_listens_on_channel_ref(config, alias, current_channel_ref))
            .cloned()
            .collect()
    })
    .unwrap_or_default()
}

fn agent_listens_on_channel_ref(config: &Config, alias: &str, channel_ref: &str) -> bool {
    config
        .agents
        .iter()
        .find(|(configured_alias, _)| configured_alias.eq_ignore_ascii_case(alias))
        .is_some_and(|(_, agent)| agent.channels.iter().any(|channel| channel == channel_ref))
}

fn matching_current_channel_refs(
    agent_channels: &[&str],
    group_channel: &str,
    current_channel_ref: &str,
) -> Vec<String> {
    if !channel_matches_group(current_channel_ref, group_channel) {
        return Vec::new();
    }

    if agent_channels.contains(&current_channel_ref) {
        return vec![current_channel_ref.to_string()];
    }

    Vec::new()
}

fn channel_matches_group(channel_ref: &str, group_channel: &str) -> bool {
    if group_channel.contains('.') {
        return channel_ref == group_channel;
    }
    channel_ref == group_channel
        || channel_ref
            .split_once('.')
            .map(|(channel_type, _)| channel_type == group_channel)
            .unwrap_or(false)
}

fn prompt_value(value: &str) -> String {
    let mut chars = value.chars();
    let mut value: String = chars.by_ref().take(MAX_PROMPT_VALUE_CHARS).collect();
    if chars.next().is_some() {
        value.push_str("...");
    }
    serde_json::to_string(&value).unwrap_or_else(|_| "\"<invalid>\"".to_string())
}

fn format_prompt_list(values: &[String]) -> String {
    if values.is_empty() {
        return "none".to_string();
    }

    let mut parts: Vec<String> = values
        .iter()
        .take(MAX_PEER_MAP_ITEMS)
        .map(|value| prompt_value(value))
        .collect();
    if values.len() > MAX_PEER_MAP_ITEMS {
        parts.push(format!("and {} more", values.len() - MAX_PEER_MAP_ITEMS));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use crate::control_plane::{SqliteTaskStore, TaskSnapshot};
    use zeroclaw_config::multi_agent::{AgentAlias, PeerGroupConfig, PeerUsername};
    use zeroclaw_config::schema::{AliasedAgentConfig, RiskProfileConfig};

    struct MockRegistry {
        create_error: bool,
        created: Mutex<Vec<TaskRecord>>,
        terminal_failures: Mutex<usize>,
        terminal_winner: bool,
        terminal_calls: AtomicUsize,
    }

    impl MockRegistry {
        fn accepting() -> Self {
            Self {
                create_error: false,
                created: Mutex::new(Vec::new()),
                terminal_failures: Mutex::new(0),
                terminal_winner: true,
                terminal_calls: AtomicUsize::new(0),
            }
        }

        fn rejecting() -> Self {
            Self {
                create_error: true,
                ..Self::accepting()
            }
        }

        fn retrying_terminal_settlement(failures: usize) -> Self {
            Self {
                terminal_failures: Mutex::new(failures),
                ..Self::accepting()
            }
        }
    }

    #[async_trait::async_trait]
    impl TaskRegistry for MockRegistry {
        async fn create(&self, rec: TaskRecord) -> anyhow::Result<()> {
            if self.create_error {
                anyhow::bail!("mock registration failure");
            }
            self.created.lock().push(rec);
            Ok(())
        }

        async fn heartbeat(&self, _id: &str, _owner_boot_id: &str) -> anyhow::Result<()> {
            Ok(())
        }

        async fn update_status(
            &self,
            _id: &str,
            _status: TaskStatus,
            _output: Option<String>,
            _error: Option<String>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn transition_terminal_if_owner(
            &self,
            _id: &str,
            _owner_pid: u32,
            _owner_boot_id: &str,
            _status: TaskStatus,
            _output: Option<String>,
            _error: Option<String>,
        ) -> anyhow::Result<bool> {
            self.terminal_calls.fetch_add(1, Ordering::SeqCst);
            let mut failures = self.terminal_failures.lock();
            if *failures > 0 {
                *failures -= 1;
                anyhow::bail!("mock transient settlement failure");
            }
            Ok(self.terminal_winner)
        }

        async fn claim_owner(
            &self,
            _id: &str,
            _owner_pid: u32,
            _owner_boot_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn get(&self, id: &str) -> anyhow::Result<Option<TaskRecord>> {
            Ok(self
                .created
                .lock()
                .iter()
                .find(|task| task.id == id)
                .cloned())
        }

        async fn list_running(&self) -> anyhow::Result<Vec<TaskRecord>> {
            Ok(Vec::new())
        }

        async fn list_by_agent(&self, _agent: &str) -> anyhow::Result<Vec<TaskRecord>> {
            Ok(Vec::new())
        }

        async fn reconcile_lost(&self, _id: &str, _now_boot_id: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
    }

    fn task_for_settlement(task_id: &str) -> OwnedTask {
        OwnedTask {
            id: task_id.to_string(),
            owner_pid: 7,
            owner_boot_id: "boot-test".to_string(),
        }
    }

    fn snapshot_status(snapshot: TaskSnapshot) -> (TaskStatus, Option<String>, Option<String>) {
        (snapshot.task.status, snapshot.output, snapshot.error)
    }

    #[tokio::test]
    async fn peer_inbox_admission_fails_closed_before_dispatch() {
        let dispatches = Arc::new(AtomicUsize::new(0));
        let dispatches_for_unavailable = Arc::clone(&dispatches);
        let error = admit_peer_inbox_task(
            None,
            "boot-test",
            "sender",
            "recipient",
            "telegram.prod",
            move || {
                dispatches_for_unavailable.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .expect_err("missing control plane must reject delivery");
        assert!(error.to_string().contains("available durable task store"));
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);

        let registry = MockRegistry::rejecting();
        let dispatches_for_failure = Arc::clone(&dispatches);
        let error = admit_peer_inbox_task(
            Some(&registry),
            "boot-test",
            "sender",
            "recipient",
            "telegram.prod",
            move || {
                dispatches_for_failure.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .expect_err("registration failure must reject delivery");
        assert!(error.to_string().contains("mock registration failure"));
        assert_eq!(dispatches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn peer_inbox_registration_precedes_dispatch_and_stamps_minimal_identity() {
        let registry = MockRegistry::accepting();
        let dispatches = Arc::new(AtomicUsize::new(0));
        let dispatches_for_callback = Arc::clone(&dispatches);
        let task = admit_peer_inbox_task(
            Some(&registry),
            "boot-test",
            "sender",
            "recipient",
            "telegram.prod",
            || {
                assert_eq!(registry.created.lock().len(), 1);
                dispatches_for_callback.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .expect("registration should succeed");

        let created = registry.created.lock();
        let record = created.first().expect("registration record");
        assert_eq!(record.id, task.id);
        assert_eq!(record.kind, TaskKind::PeerInbox);
        assert_eq!(record.status, TaskStatus::Running);
        assert_eq!(record.agent, "recipient");
        assert_eq!(record.principal_id.as_deref(), Some("sender"));
        assert_eq!(record.originator_route.as_deref(), Some("telegram.prod"));
        assert!(record.parent_id.is_none());
        assert_eq!(record.depth, 0);
        assert!(record.idem_key.is_none());
        assert!(record.session_id.is_none());
        assert_eq!(record.execution_epoch, 0);
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn peer_inbox_registration_links_the_sending_durable_task() {
        let registry = MockRegistry::accepting();
        registry
            .create(TaskRecord {
                id: "parent-peer".into(),
                kind: TaskKind::PeerInbox,
                agent: "sender".into(),
                status: TaskStatus::Running,
                owner_pid: 7,
                owner_boot_id: "boot-test".into(),
                heartbeat_at: None,
                depth: 2,
                parent_id: None,
                originator_route: Some("telegram.prod".into()),
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: Some("root".into()),
                session_id: None,
                execution_epoch: 0,
                started_at: "2026-06-18T00:00:00Z".into(),
                finished_at: None,
            })
            .await
            .expect("parent row");

        let task = zeroclaw_spawn::scope_durable_task_id(Some("parent-peer".into()), async {
            admit_peer_inbox_task(
                Some(&registry),
                "boot-test",
                "sender",
                "recipient",
                "telegram.prod",
                || {},
            )
            .await
        })
        .await
        .expect("registration should succeed");

        let created = registry.created.lock();
        let record = created
            .iter()
            .find(|row| row.id == task.id)
            .expect("child registration record");
        assert_eq!(record.parent_id.as_deref(), Some("parent-peer"));
        assert_eq!(record.depth, 3);
        assert_eq!(record.principal_id.as_deref(), Some("sender"));
    }

    #[tokio::test]
    async fn peer_inbox_parent_link_ignores_missing_parent_row_but_keeps_the_id() {
        let registry = MockRegistry::accepting();
        let task = zeroclaw_spawn::scope_durable_task_id(Some("missing-parent".into()), async {
            admit_peer_inbox_task(
                Some(&registry),
                "boot-test",
                "sender",
                "recipient",
                "telegram.prod",
                || {},
            )
            .await
        })
        .await
        .expect("registration should succeed");

        let created = registry.created.lock();
        let record = created.first().expect("registration record");
        assert_eq!(record.id, task.id);
        assert_eq!(record.parent_id.as_deref(), Some("missing-parent"));
        assert_eq!(record.depth, 1);
    }

    #[tokio::test]
    async fn peer_inbox_terminal_success_and_failure_are_canonical() {
        let store = SqliteTaskStore::new_in_memory().expect("store");
        let success_task = admit_peer_inbox_task(
            Some(&store),
            "boot-test",
            "sender",
            "recipient",
            "telegram.prod",
            || {},
        )
        .await
        .expect("registration");
        assert!(settle_peer_inbox_task(&store, &success_task, Ok("response".into())).await);
        let success = store
            .get_snapshot(&success_task.id)
            .await
            .expect("snapshot")
            .expect("task");
        assert_eq!(
            snapshot_status(success),
            (TaskStatus::Completed, Some("response".into()), None)
        );

        let failure_task = admit_peer_inbox_task(
            Some(&store),
            "boot-test",
            "sender",
            "recipient",
            "telegram.prod",
            || {},
        )
        .await
        .expect("registration");
        assert!(
            settle_peer_inbox_task(
                &store,
                &failure_task,
                Err(anyhow::Error::msg("recipient failed")),
            )
            .await
        );
        let failure = store
            .get_snapshot(&failure_task.id)
            .await
            .expect("snapshot")
            .expect("task");
        assert_eq!(
            snapshot_status(failure),
            (TaskStatus::Failed, None, Some("recipient failed".into()))
        );
    }

    #[tokio::test]
    async fn peer_recipient_panic_settles_failed() {
        let store = SqliteTaskStore::new_in_memory().expect("store");
        let task = admit_peer_inbox_task(
            Some(&store),
            "boot-test",
            "sender",
            "recipient",
            "telegram.prod",
            || {},
        )
        .await
        .expect("registration");
        let result = run_peer_turn_with_panic_recovery(None, None, async {
            panic!("synthetic recipient panic");
        })
        .await;
        assert!(result.is_err(), "panic must become a failed turn result");

        assert!(settle_peer_inbox_task(&store, &task, result).await);
        let snapshot = store
            .get_snapshot(&task.id)
            .await
            .expect("snapshot")
            .expect("task");
        assert_eq!(snapshot.task.status, TaskStatus::Failed);
        assert!(snapshot.output.is_none());
        assert!(snapshot.error.as_deref().is_some_and(|error| {
            error.contains("peer recipient turn panicked: synthetic recipient panic")
        }));
    }

    #[tokio::test]
    async fn peer_inbox_cancel_wins_over_later_completion() {
        let store = SqliteTaskStore::new_in_memory().expect("store");
        let task = admit_peer_inbox_task(
            Some(&store),
            "boot-test",
            "sender",
            "recipient",
            "telegram.prod",
            || {},
        )
        .await
        .expect("registration");
        assert!(
            store
                .transition_terminal(
                    &task.id,
                    TaskStatus::Cancelled,
                    None,
                    Some(PEER_CANCEL_ERROR.into()),
                )
                .await
                .expect("cancel transition")
        );
        assert!(!settle_peer_inbox_task(&store, &task, Ok("late completion".into())).await);
        let snapshot = store
            .get_snapshot(&task.id)
            .await
            .expect("snapshot")
            .expect("task");
        assert_eq!(snapshot.task.status, TaskStatus::Cancelled);
        assert!(snapshot.output.is_none());
    }

    #[tokio::test]
    async fn peer_inbox_terminal_settlement_retries_transient_store_errors() {
        let registry = MockRegistry::retrying_terminal_settlement(4);
        let settled = settle_peer_inbox_task(
            &registry,
            &task_for_settlement("task-retry"),
            Ok("response".into()),
        )
        .await;
        assert!(settled);
        assert_eq!(registry.terminal_calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn foreground_settlement_releases_caller_before_background_retry() {
        let registry = Arc::new(MockRegistry::retrying_terminal_settlement(1));
        let store = registry.clone();
        let (attempted, ready) = tokio::sync::oneshot::channel();
        let writer = zeroclaw_spawn::spawn!(async move {
            task_for_settlement("foreground")
                .settle(
                    store.as_ref(),
                    TaskStatus::Completed,
                    Some("done".into()),
                    None,
                    Some(attempted),
                )
                .await
        });
        ready.await.unwrap();
        assert_eq!(registry.terminal_calls.load(Ordering::SeqCst), 1);
        assert!(!writer.is_finished());
        assert!(writer.await.unwrap());
        assert_eq!(registry.terminal_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn peer_inbox_terminal_winner_is_preserved_when_cas_loses() {
        let mut registry = MockRegistry::accepting();
        registry.terminal_winner = false;
        let settled = settle_peer_inbox_task(
            &registry,
            &task_for_settlement("task-winner"),
            Err(anyhow::Error::msg("recipient failed")),
        )
        .await;
        assert!(!settled);
        assert_eq!(registry.terminal_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn peer_acceptance_output_exposes_the_registered_task_id() {
        let task_id = "task-123";
        assert_eq!(
            peer_acceptance_output("recipient", task_id),
            "accepted for in-process delivery to peer agent \"recipient\" (task_id=task-123)"
        );
    }

    const ROUTED_PEER: &str = "123456789012345678";
    /// Channels the emulated delivery below treats as declaring peer routes
    /// (`routes.*`) or not (`plain.*`); `routes.fail` declares them and then
    /// fails to deliver.
    const ROUTES: &str = "routes.prod";
    const PLAIN: &str = "plain.prod";
    const FAILING: &str = "routes.fail";

    /// A test peer group: `(name, channel, agents, ignore, route destination)`.
    type RouteGroupSpec<'a> = (
        &'a str,
        &'a str,
        &'a [&'a str],
        &'a [&'a str],
        Option<&'a str>,
    );

    /// One group on `channel` whose only external peer is `key`, routed to
    /// `destination` with `mention`. The route lookup is identity-based, so an
    /// `'@'`-prefixed `key` still names `ROUTED_PEER`.
    fn route_config_keyed(
        install: &std::path::Path,
        channel: &str,
        key: &str,
        destination: &str,
        mention: bool,
    ) -> Config {
        let mut config = route_config(install, &[("bots", channel, &["aa", "bb"], &[], None)]);
        let group = config.peer_groups.get_mut("bots").unwrap();
        group.external_peers = vec![PeerUsername::new(key)];
        group.routes = std::iter::once((
            key.to_string(),
            zeroclaw_config::multi_agent::PeerRouteConfig {
                destination: destination.to_string(),
                mention,
            },
        ))
        .collect();
        config
    }

    /// Agents `aa` and `bb` on every test channel; each group in `groups`
    /// lists `ROUTED_PEER`, routed with `mention` when a destination is given.
    fn route_config(install: &std::path::Path, groups: &[RouteGroupSpec<'_>]) -> Config {
        let mut config = peer_policy_config(install);
        config.peer_groups.clear();
        for alias in ["aa", "bb"] {
            config.agents.insert(
                alias.to_string(),
                AliasedAgentConfig {
                    channels: vec![ROUTES.into(), PLAIN.into(), FAILING.into()],
                    risk_profile: "default".into(),
                    ..AliasedAgentConfig::default()
                },
            );
        }
        for (name, channel, agents, ignore, destination) in groups {
            config.peer_groups.insert(
                (*name).to_string(),
                PeerGroupConfig {
                    channel: (*channel).into(),
                    agents: agents.iter().map(|a| AgentAlias::new(*a)).collect(),
                    external_peers: vec![PeerUsername::new(ROUTED_PEER)],
                    ignore: ignore.iter().map(|p| PeerUsername::new(*p)).collect(),
                    routes: destination
                        .iter()
                        .map(|d| {
                            (
                                ROUTED_PEER.to_string(),
                                zeroclaw_config::multi_agent::PeerRouteConfig {
                                    destination: (*d).to_string(),
                                    mention: true,
                                },
                            )
                        })
                        .collect(),
                    ..PeerGroupConfig::default()
                },
            );
        }
        config
    }

    fn route_tool(groups: &[RouteGroupSpec<'_>]) -> (tempfile::TempDir, SendMessageToPeerTool) {
        let install = tempfile::TempDir::new().expect("isolated install");
        let config = route_config(install.path(), groups);
        let tool = SendMessageToPeerTool::new(Arc::new(config), "aa").expect("sender policy");
        (install, tool)
    }

    async fn send_to_peer_on(tool: &SendMessageToPeerTool, channel: &str) -> ToolResult {
        tool.execute(json!({
            "channel": channel,
            "target": ROUTED_PEER,
            "message": "hello",
        }))
        .await
        .expect("delivery outcomes are reported as a ToolResult")
    }

    /// `(channel, recipient, body, addressing)` for each delivery that went out.
    type Delivered = (String, String, String, PeerAddressing);
    static DELIVERED: std::sync::Mutex<Vec<Delivered>> = std::sync::Mutex::new(Vec::new());

    fn delivered() -> Vec<Delivered> {
        DELIVERED.lock().unwrap().clone()
    }

    /// Stand-in for channel delivery that checks the addressing the way the
    /// orchestrator does, against a declaration taken from the channel name.
    fn install_emulated_delivery() {
        crate::announcement::register_delivery_fn(Box::new(
            |_config, channel, target, _thread, _unfurl, output, addressing| {
                Box::pin(async move {
                    addressing.check(channel.starts_with("routes."))?;
                    if channel == FAILING {
                        anyhow::bail!("synthetic delivery failure");
                    }
                    DELIVERED
                        .lock()
                        .unwrap()
                        .push((channel, target, output, addressing));
                    Ok(())
                })
            },
        ));
    }

    /// `DELIVERY_FN` is process-global and other tests install their own
    /// handler, so the route tests run again in an isolated child test
    /// process that installs the emulated delivery. Returns `true` in the
    /// parent once the child passed, and `false` in the child.
    async fn reran_in_child(test: &str) -> bool {
        const CHILD_ENV: &str = "ZEROCLAW_PEER_ROUTE_TEST_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            install_emulated_delivery();
            return false;
        }
        let output = tokio::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!("tools::send_message_to_peer::tests::{test}"))
            .arg("--exact")
            .arg("--test-threads=1")
            .env(CHILD_ENV, "1")
            .output()
            .await
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        // libtest exits 0 when `--exact` matched nothing, so assert it ran.
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated test {test} did not run and pass: {stdout}"
        );
        true
    }

    /// On a channel that identifies external peers by user, an unrouted peer
    /// is refused with guidance instead of reaching the platform's opaque
    /// "unknown channel" error.
    #[tokio::test]
    async fn unrouted_peer_on_a_route_only_channel_is_rejected_with_guidance() {
        if reran_in_child("unrouted_peer_on_a_route_only_channel_is_rejected_with_guidance").await {
            return;
        }
        let (_install, tool) = route_tool(&[("bots", ROUTES, &["aa"], &[], None)]);
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(!result.success, "an unrouted peer must not report delivery");
        let error = result.error.expect("rejection must carry an error");
        assert_eq!(
            error,
            crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-route-required",
                &[("target", &format!("{ROUTED_PEER:?}")), ("channel", ROUTES)],
            ),
            "the rejection must come from the Fluent catalogue"
        );
        assert!(error.contains("with no route"), "{error}");
        assert!(!error.contains("delivery failed"), "{error}");
        assert!(delivered().is_empty(), "nothing may be sent");
    }

    /// On a channel without peer routes the peer itself is the recipient, as
    /// before routes existed.
    #[tokio::test]
    async fn peer_on_a_channel_without_routes_is_delivered_directly() {
        if reran_in_child("peer_on_a_channel_without_routes_is_delivered_directly").await {
            return;
        }
        let (_install, tool) = route_tool(&[("friends", PLAIN, &["aa"], &[], None)]);
        let result = send_to_peer_on(&tool, PLAIN).await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            result.output.to_string(),
            format!("delivered to external peer {ROUTED_PEER:?} on {PLAIN}")
        );
        assert_eq!(
            delivered(),
            vec![(
                PLAIN.to_string(),
                ROUTED_PEER.to_string(),
                "hello".to_string(),
                PeerAddressing::Peer,
            )]
        );
    }

    /// A routed peer's message goes to the route's destination, posted for the
    /// peer: the body is unchanged (the channel renders the mention), and the
    /// result names the destination so the agent does not think it sent a
    /// direct message.
    #[tokio::test]
    async fn routed_peer_is_delivered_to_its_destination() {
        if reran_in_child("routed_peer_is_delivered_to_its_destination").await {
            return;
        }
        let (_install, tool) =
            route_tool(&[("bots", ROUTES, &["aa"], &[], Some("444444444444444444"))]);
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            result.output.to_string(),
            crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-routed",
                &[
                    ("target", &format!("{ROUTED_PEER:?}")),
                    ("channel", ROUTES),
                    ("destination", "444444444444444444"),
                ],
            )
        );
        assert_eq!(
            delivered(),
            vec![(
                ROUTES.to_string(),
                "444444444444444444".to_string(),
                "hello".to_string(),
                PeerAddressing::Routed(zeroclaw_api::channel::RoutedPeer {
                    peer: ROUTED_PEER.to_string(),
                    mention: true,
                }),
            )]
        );
    }

    /// A route without `mention` posts for the peer but pings nobody, and the
    /// peer reaches the channel as written in the route key (the channel, not
    /// the tool, applies its own ID format).
    #[tokio::test]
    async fn a_route_without_mention_stays_silent_and_keeps_the_key_as_written() {
        if reran_in_child("a_route_without_mention_stays_silent_and_keeps_the_key_as_written").await
        {
            return;
        }
        let install = tempfile::TempDir::new().expect("isolated install");
        let tool = SendMessageToPeerTool::new(
            Arc::new(route_config_keyed(
                install.path(),
                ROUTES,
                "@123456789012345678",
                "444444444444444444",
                false,
            )),
            "aa",
        )
        .expect("sender policy");
        let result = tool
            .execute(json!({
                "channel": ROUTES,
                "target": "@123456789012345678",
                "message": "hello",
            }))
            .await
            .expect("delivery outcomes are reported as a ToolResult");
        assert!(result.success, "{:?}", result.error);
        assert_eq!(
            delivered(),
            vec![(
                ROUTES.to_string(),
                "444444444444444444".to_string(),
                "hello".to_string(),
                PeerAddressing::Routed(zeroclaw_api::channel::RoutedPeer {
                    peer: "@123456789012345678".to_string(),
                    mention: false,
                }),
            )]
        );
    }

    /// A route on a channel that does not support routes is refused, never
    /// silently ignored.
    #[tokio::test]
    async fn route_on_a_channel_without_routes_is_refused() {
        if reran_in_child("route_on_a_channel_without_routes_is_refused").await {
            return;
        }
        let (_install, tool) =
            route_tool(&[("friends", PLAIN, &["aa"], &[], Some("444444444444444444"))]);
        let result = send_to_peer_on(&tool, PLAIN).await;
        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some(
                crate::i18n::get_required_cli_string_with_args(
                    "peer-delivery-routes-unsupported",
                    &[("target", &format!("{ROUTED_PEER:?}")), ("channel", PLAIN)],
                )
                .as_str()
            )
        );
        assert!(delivered().is_empty(), "nothing may be sent");
    }

    /// Routes are read from the live config at send time: a route changed by
    /// a reload after the tool was built is used, not the startup snapshot's.
    #[tokio::test]
    async fn route_is_read_from_the_live_config() {
        if reran_in_child("route_is_read_from_the_live_config").await {
            return;
        }
        let install = tempfile::TempDir::new().expect("isolated install");
        let startup = route_config(
            install.path(),
            &[("bots", ROUTES, &["aa"], &[], Some("444444444444444444"))],
        );
        let reloaded = route_config(
            install.path(),
            &[("bots", ROUTES, &["aa"], &[], Some("555555555555555555"))],
        );
        let live = zeroclaw_config::live::LiveConfig::new(reloaded);
        let security = Arc::new(SecurityPolicy::for_agent(&startup, "aa").expect("sender policy"));
        let tool = SendMessageToPeerTool::new_with_live_config_security_and_capability(
            Arc::new(startup),
            "aa",
            Some(live.handle()),
            security,
            None,
        );
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(result.success, "{:?}", result.error);
        let output = result.output.to_string();
        assert!(output.contains("555555555555555555"), "{output}");
        assert!(!output.contains("444444444444444444"), "{output}");
        assert_eq!(delivered()[0].1, "555555555555555555");
    }

    /// Only the sender's own peer groups are searched: a route configured in a
    /// group the sender does not belong to does not apply.
    #[tokio::test]
    async fn route_in_a_group_without_the_sender_is_not_used() {
        if reran_in_child("route_in_a_group_without_the_sender_is_not_used").await {
            return;
        }
        let (_install, tool) = route_tool(&[
            ("mine", ROUTES, &["aa"], &[], None),
            ("theirs", ROUTES, &["bb"], &[], Some("444444444444444444")),
        ]);
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(!result.success);
        let error = result.error.expect("an unrouted peer is rejected");
        assert!(error.contains("with no route"), "{error}");
        assert!(delivered().is_empty());
    }

    /// A route on the bare type cannot defeat an ignore on the selected alias.
    #[tokio::test]
    async fn instance_ignore_rejects_a_type_wide_route_at_admission() {
        if reran_in_child("instance_ignore_rejects_a_type_wide_route_at_admission").await {
            return;
        }
        let (_install, tool) = route_tool(&[
            ("bots", "routes", &["aa"], &[], Some("444444444444444444")),
            ("deny", ROUTES, &["aa"], &[ROUTED_PEER], None),
        ]);
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(!result.success);
        let error = result.error.expect("an ignored peer is rejected");
        assert!(
            error.contains("is not on agent \"aa\"'s resolved peer set"),
            "{error}"
        );
        assert!(delivered().is_empty());
    }

    /// A route does not let an ignored peer through.
    #[tokio::test]
    async fn route_does_not_make_an_ignored_peer_reachable() {
        if reran_in_child("route_does_not_make_an_ignored_peer_reachable").await {
            return;
        }
        let (_install, tool) = route_tool(&[
            ("bots", ROUTES, &["aa"], &[], Some("444444444444444444")),
            ("deny", ROUTES, &["aa"], &[ROUTED_PEER], None),
        ]);
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(!result.success, "an ignored peer must not be delivered to");
        assert!(result.output.to_string().is_empty());
        let error = result.error.expect("an ignored peer is rejected");
        assert!(
            error.contains("is not on agent \"aa\"'s resolved peer set"),
            "{error}"
        );
        assert!(delivered().is_empty());
    }

    /// A type-wide ignore denies a dotted channel before route selection.
    #[tokio::test]
    async fn type_wide_ignore_rejects_a_routed_peer_at_admission() {
        if reran_in_child("type_wide_ignore_rejects_a_routed_peer_at_admission").await {
            return;
        }
        let (_install, tool) = route_tool(&[
            ("bots", ROUTES, &["aa"], &[], Some("444444444444444444")),
            ("deny", "routes", &["aa"], &[ROUTED_PEER], None),
        ]);
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(!result.success, "an ignored peer must not be delivered to");
        let error = result.error.expect("an ignored peer is rejected");
        assert!(
            error.contains("is not on agent \"aa\"'s resolved peer set"),
            "{error}"
        );
        assert!(delivered().is_empty());
    }

    /// A routed send whose channel delivery fails reports the failure through
    /// the localized message, naming the peer, channel and destination and
    /// carrying the delivery error.
    #[tokio::test]
    async fn routed_delivery_failure_is_localized() {
        if reran_in_child("routed_delivery_failure_is_localized").await {
            return;
        }
        let (_install, tool) =
            route_tool(&[("bots", FAILING, &["aa"], &[], Some("444444444444444444"))]);
        let result = send_to_peer_on(&tool, FAILING).await;
        assert!(!result.success);
        let error = result.error.unwrap_or_default();
        assert_eq!(
            error,
            crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-routed-failed",
                &[
                    ("target", &format!("{ROUTED_PEER:?}")),
                    ("channel", FAILING),
                    ("destination", "444444444444444444"),
                    ("error", "synthetic delivery failure"),
                ],
            )
        );
        assert!(!error.contains("delivery failed:"), "{error}");
    }

    /// Groups covering the channel by bare type and by dotted alias that route
    /// the peer differently fail closed, before delivery, and are both named.
    #[tokio::test]
    async fn conflicting_routes_fail_closed_naming_both_groups() {
        let (_install, tool) = route_tool(&[
            ("typed", "routes", &["aa"], &[], Some("444444444444444444")),
            ("dotted", ROUTES, &["aa"], &[], Some("555555555555555555")),
        ]);
        let result = send_to_peer_on(&tool, ROUTES).await;
        assert!(!result.success);
        let error = result.error.expect("conflicting routes are rejected");
        assert_eq!(
            error,
            crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-route-conflict",
                &[
                    ("target", &format!("{ROUTED_PEER:?}")),
                    ("channel", ROUTES),
                    ("groups", "dotted, typed"),
                ],
            )
        );
    }

    #[test]
    fn description_stays_channel_agnostic() {
        let install = tempfile::TempDir::new().expect("isolated install");
        let mut config = Config {
            data_dir: install.path().join("data"),
            config_path: install.path().join("config.toml"),
            ..Config::default()
        };
        config
            .risk_profiles
            .insert("default".into(), RiskProfileConfig::default());
        config.agents.insert(
            "aa".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "beta".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "gamma".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.peer_groups.insert(
            "research".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                agents: vec![AgentAlias::new("aa"), AgentAlias::new("beta")],
                external_peers: vec![PeerUsername::new("@Operator")],
                ..PeerGroupConfig::default()
            },
        );

        let tool = SendMessageToPeerTool::new(Arc::new(config), "aa").expect("sender policy");
        assert!(crate::i18n::get_tool_description(tool.name()).is_none());
        let spec = tool.spec();
        let description = spec.description.as_str();

        assert!(!description.contains("Configured peer map for agent \"aa\""));
        assert!(!description.contains("Current-channel peer map for agent \"aa\""));
        assert!(!description.contains("peer groups: \"research\""));
        assert!(!description.contains("use channel ref \"telegram.prod\""));
        assert!(!description.contains("agent peers: \"beta\""));
        assert!(!description.contains("external peers: \"operator\""));
        assert!(!description.contains("\"@Operator\""));
        assert!(!description.contains("\"gamma\""));
        assert!(description.contains("Do not pass peer group names as the `channel` parameter"));
    }

    #[tokio::test]
    async fn execute_rejects_a_peer_ignored_on_the_dotted_alias() {
        // A type-wide grant on `discord` plus an instance ignore on
        // `discord.main` must fail the send gate. Looking the bare type
        // up again would wrongly allow the ignored peer through.
        let mut config = Config::default();
        config
            .risk_profiles
            .insert("default".into(), RiskProfileConfig::default());
        config.agents.insert(
            "assistant".to_string(),
            AliasedAgentConfig {
                channels: vec!["discord.main".into()],
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.peer_groups.insert(
            "allow".to_string(),
            PeerGroupConfig {
                channel: "discord".into(),
                agents: vec![AgentAlias::new("assistant")],
                external_peers: vec![PeerUsername::new("alice")],
                ..PeerGroupConfig::default()
            },
        );
        config.peer_groups.insert(
            "deny".to_string(),
            PeerGroupConfig {
                channel: "discord.main".into(),
                agents: vec![AgentAlias::new("assistant")],
                ignore: vec![PeerUsername::new("alice")],
                ..PeerGroupConfig::default()
            },
        );

        let tool =
            SendMessageToPeerTool::new(Arc::new(config), "assistant").expect("sender policy");
        let result = tool
            .execute(json!({
                "channel": "discord.main",
                "target": "alice",
                "message": "hello"
            }))
            .await
            .expect("ignored peers fail closed as a tool error, not a panic");

        assert!(
            !result.success,
            "instance ignore must reject the send: {result:?}"
        );
        let error = result.error.expect("rejected send should carry an error");
        assert!(
            error.contains("not on agent") && error.contains("discord.main"),
            "error should name the unresolved peer and channel, got {error:?}"
        );
    }

    #[test]
    fn peer_map_for_channel_filters_to_current_channel_ref() {
        let mut config = Config::default();
        config.agents.insert(
            "aa".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into(), "telegram.dev".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "beta".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "gamma".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.dev".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.peer_groups.insert(
            "prod_ops".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                agents: vec![AgentAlias::new("aa"), AgentAlias::new("beta")],
                external_peers: vec![PeerUsername::new("@Operator")],
                ..PeerGroupConfig::default()
            },
        );
        config.peer_groups.insert(
            "dev_ops".to_string(),
            PeerGroupConfig {
                channel: "telegram.dev".into(),
                agents: vec![AgentAlias::new("aa"), AgentAlias::new("gamma")],
                ..PeerGroupConfig::default()
            },
        );

        let peer_map = render_sender_peer_map_for_channel(&config, "aa", "telegram.prod");

        assert!(peer_map.contains("Current-channel peer map for agent \"aa\""));
        assert!(peer_map.contains("peer groups: \"prod_ops\""));
        assert!(peer_map.contains("use channel ref \"telegram.prod\""));
        assert!(peer_map.contains("agent peers: \"beta\""));
        assert!(peer_map.contains("external peers: \"operator\""));
        assert!(!peer_map.contains("\"@Operator\""));
        assert!(!peer_map.contains("\"telegram.dev\""));
        assert!(!peer_map.contains("\"dev_ops\""));
        assert!(!peer_map.contains("\"gamma\""));
    }

    #[test]
    fn peer_map_for_type_scope_lists_only_peers_on_current_concrete_ref() {
        let mut config = Config::default();
        config.agents.insert(
            "aa".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "beta".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "gamma".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.dev".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.peer_groups.insert(
            "telegram_ops".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                agents: vec![
                    AgentAlias::new("aa"),
                    AgentAlias::new("beta"),
                    AgentAlias::new("gamma"),
                ],
                ..PeerGroupConfig::default()
            },
        );

        let peer_map = render_sender_peer_map_for_channel(&config, "aa", "telegram.prod");

        assert!(peer_map.contains("peer groups: \"telegram_ops\""));
        assert!(peer_map.contains("agent peers: \"beta\""));
        assert!(!peer_map.contains("\"gamma\""));
    }

    #[test]
    fn peer_map_escapes_and_bounds_config_derived_values() {
        let mut config = Config::default();
        config.agents.insert(
            "aa".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "beta".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        for idx in 0..16 {
            config.peer_groups.insert(
                format!("research_{idx}`\n<tool_call>"),
                PeerGroupConfig {
                    channel: "telegram".into(),
                    agents: vec![AgentAlias::new("aa"), AgentAlias::new("beta")],
                    external_peers: vec![PeerUsername::new(format!(
                        "operator_{idx}`\n<tool_call>"
                    ))],
                    ..PeerGroupConfig::default()
                },
            );
        }

        let peer_map = render_sender_peer_map_for_channel(&config, "aa", "telegram.prod");

        assert!(peer_map.len() < 2_000);
        assert!(!peer_map.contains("research_0`\n"));
        assert!(!peer_map.contains("operator_0`\n"));
        assert!(peer_map.contains("\\n<tool_call>"));
        assert!(peer_map.contains("and 8 more"));
    }

    #[test]
    fn peer_map_respects_total_prompt_budget() {
        let mut config = Config::default();
        let mut sender_channels = Vec::new();

        for channel_idx in 0..12 {
            let channel_type = format!("channel_{channel_idx}_{}", "x".repeat(40));
            let channel_ref = format!("{channel_type}.prod");
            sender_channels.push(channel_ref.clone().into());

            let mut agents = vec![AgentAlias::new("aa")];
            for peer_idx in 0..16 {
                let alias = format!("peer_{channel_idx}_{peer_idx}_{}", "y".repeat(40));
                config.agents.insert(
                    alias.clone(),
                    AliasedAgentConfig {
                        channels: vec![channel_ref.clone().into()],
                        ..AliasedAgentConfig::default()
                    },
                );
                agents.push(AgentAlias::new(alias));
            }

            for group_idx in 0..12 {
                config.peer_groups.insert(
                    format!("group_{channel_idx}_{group_idx}_{}", "g".repeat(40)),
                    PeerGroupConfig {
                        channel: channel_type.clone().into(),
                        agents: agents.clone(),
                        external_peers: (0..16)
                            .map(|ext_idx| {
                                PeerUsername::new(format!(
                                    "@external_{channel_idx}_{group_idx}_{ext_idx}_{}",
                                    "z".repeat(40)
                                ))
                            })
                            .collect(),
                        ..PeerGroupConfig::default()
                    },
                );
            }
        }

        config.agents.insert(
            "aa".to_string(),
            AliasedAgentConfig {
                channels: sender_channels,
                ..AliasedAgentConfig::default()
            },
        );

        let peer_map = render_sender_peer_map_for_channel(
            &config,
            "aa",
            "channel_0_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx.prod",
        );

        assert!(
            peer_map.len() <= MAX_PEER_MAP_CHARS,
            "peer map length {} exceeded budget {}",
            peer_map.len(),
            MAX_PEER_MAP_CHARS
        );
    }

    #[tokio::test]
    async fn peer_turn_cost_scope_records_recipient_usage_and_enforces_shared_budget() {
        use crate::agent::cost::record_tool_loop_cost_usage;
        use crate::agent::turn::provider_call::enforce_tool_loop_budget;
        use crate::cost::CostTracker;
        use std::collections::HashMap;
        use zeroclaw_config::schema::CostConfig;
        use zeroclaw_providers::traits::TokenUsage;

        let workspace = tempfile::TempDir::new().expect("temp dir");
        let tracker = Arc::new(
            CostTracker::new(
                CostConfig {
                    enabled: true,
                    track_per_agent: true,
                    ..CostConfig::default()
                },
                workspace.path(),
            )
            .expect("cost tracker should initialize"),
        );
        let pricing = Arc::new(HashMap::from([(
            "mock-provider".to_string(),
            HashMap::from([
                ("test-model.input".to_string(), 3.0),
                ("test-model.output".to_string(), 15.0),
            ]),
        )]));
        let usage = TokenUsage {
            input_tokens: Some(1_000),
            cached_input_tokens: None,
            cache_creation_input_tokens: None,
            output_tokens: Some(200),
            ..Default::default()
        };

        // Vacuity control: outside of any scope (as the detached spawn body
        // ran before this fix), the real consumer must be a no-op — this
        // proves the scope-install below is load-bearing, not incidental.
        let unscoped = record_tool_loop_cost_usage("mock-provider", "test-model", &usage);
        assert!(
            unscoped.is_none(),
            "record_tool_loop_cost_usage must be a no-op with no cost context scoped"
        );
        assert_eq!(
            tracker.get_summary().expect("cost summary").request_count,
            0,
            "vacuity control must not have persisted a record"
        );

        // Same two task-locals `deliver_peer_turn_with_cost_scope` installs,
        // aliased to the RECIPIENT (not the sender) — exercising the real
        // production consumer (`record_tool_loop_cost_usage`) and the real
        // budget gate (`enforce_tool_loop_budget`) through it.
        let cost_ctx = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing)
            .with_agent_alias("recipient");
        let turn_usage = Arc::new(Mutex::new(TurnUsage::default()));

        let recorded = deliver_peer_turn_with_cost_scope(
            Some(cost_ctx),
            Some(Arc::clone(&turn_usage)),
            async { record_tool_loop_cost_usage("mock-provider", "test-model", &usage) },
        )
        .await;

        let (total_tokens, cost_usd) =
            recorded.expect("scoped consumer must record the recipient's usage");
        let expected_cost = (1_000.0 * 3.0 / 1_000_000.0) + (200.0 * 15.0 / 1_000_000.0);
        assert_eq!(total_tokens, 1_200);
        assert!((cost_usd - expected_cost).abs() < 1e-12);

        let summary = tracker.get_summary().expect("cost summary");
        assert_eq!(
            summary.request_count, 1,
            "the recipient's turn usage must be persisted to the shared tracker"
        );

        let recipient_summary = tracker
            .get_summary_for_agent("recipient")
            .expect("recipient summary");
        assert_eq!(
            recipient_summary.request_count, 1,
            "spend must be attributed to the recipient alias, not left unattributed"
        );
        assert!((recipient_summary.session_cost_usd - expected_cost).abs() < 1e-9);

        let sender_summary = tracker
            .get_summary_for_agent("sender")
            .expect("sender summary");
        assert_eq!(
            sender_summary.request_count, 0,
            "spend must not bleed onto an unrelated (sender) alias"
        );

        let snapshot = *turn_usage.lock();
        assert_eq!(snapshot.input_tokens, 1_000);
        assert_eq!(snapshot.output_tokens, 200);

        // Budget enforcement is process-wide, unlike the per-agent ledger
        // attribution above. Record spend as an unrelated sender, then prove
        // a recipient call scoped through this helper observes the shared
        // daily ceiling instead of bypassing it.
        let capped_workspace = tempfile::TempDir::new().expect("second temp dir");
        let capped_tracker = Arc::new(
            CostTracker::new(
                CostConfig {
                    enabled: true,
                    track_per_agent: true,
                    daily_limit_usd: expected_cost / 2.0,
                    ..CostConfig::default()
                },
                capped_workspace.path(),
            )
            .expect("capped cost tracker should initialize"),
        );
        let capped_pricing = Arc::new(HashMap::from([(
            "mock-provider".to_string(),
            HashMap::from([
                ("test-model.input".to_string(), 3.0),
                ("test-model.output".to_string(), 15.0),
            ]),
        )]));
        let capped_ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&capped_tracker),
            Arc::clone(&capped_pricing),
        )
        .with_agent_alias("recipient");
        let capped_turn_usage = Arc::new(Mutex::new(TurnUsage::default()));

        let sender_ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&capped_tracker),
            Arc::clone(&capped_pricing),
        )
        .with_agent_alias("sender");
        let sender_usage = deliver_peer_turn_with_cost_scope(
            Some(sender_ctx),
            Some(Arc::new(Mutex::new(TurnUsage::default()))),
            async { record_tool_loop_cost_usage("mock-provider", "test-model", &usage) },
        )
        .await;
        assert!(
            sender_usage.is_some(),
            "setup spend must be recorded against the unrelated sender"
        );

        let budget_result =
            deliver_peer_turn_with_cost_scope(Some(capped_ctx), Some(capped_turn_usage), async {
                enforce_tool_loop_budget()
            })
            .await;

        assert!(
            budget_result.is_err(),
            "a recipient turn must observe the process-wide daily budget even \
             when unrelated sender spend exhausted it"
        );
    }

    /// The test above exercises `deliver_peer_turn_with_cost_scope` directly
    /// with isolated trackers. This test drives the REAL tool boundary:
    /// `execute()` -> canonical-recipient resolution -> cost-context
    /// builder -> detached-spawn -> `process_message` -> a real (mocked at
    /// the HTTP layer) provider dispatch -> `record_tool_loop_cost_usage`.
    /// A local Ollama-shaped HTTP server stands in for the network so the
    /// recipient's turn completes deterministically without a real model
    /// provider dependency.
    #[tokio::test]
    async fn peer_turn_cost_scope_through_execute_boundary_attributes_recipient_and_shares_budget()
    {
        use crate::agent::turn::provider_call::enforce_tool_loop_budget;
        use crate::control_plane::ControlPlaneHandle;
        use crate::cost::CostTracker;
        use axum::{Json, Router, extract::State, routing::post};
        use std::collections::HashMap;
        use zeroclaw_config::schema::{
            CostConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        // `[providers.models.ollama.*]` dispatches through the shared
        // OpenAI-compatible client (`factory::build_ollama_compat_provider`),
        // not the native `/api/chat` wire format, so the fake stands in at
        // the OpenAI-compatible `/v1/chat/completions` boundary.
        #[derive(Clone)]
        struct RequestState {
            count: Arc<Mutex<u32>>,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }
        async fn capture_chat(
            State(state): State<RequestState>,
            Json(_body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            *state.count.lock() += 1;
            state.entered.notify_one();
            state.release.notified().await;
            Json(serde_json::json!({
                "choices": [{"message": {"content": "peer turn complete"}}],
                "usage": {"prompt_tokens": 1_000, "completion_tokens": 200}
            }))
        }

        let request_count = Arc::new(Mutex::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock provider listener should bind");
        let mock_addr = listener.local_addr().expect("mock provider addr");
        let app = Router::new()
            .route("/v1/chat/completions", post(capture_chat))
            .with_state(RequestState {
                count: request_count.clone(),
                entered: entered.clone(),
                release: release.clone(),
            });
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("mock provider server should run");
        });

        // Isolated data_dir: `Config::default()` points at the real
        // `~/.zeroclaw/data`, and `execute()` resolves cost tracking off the
        // process-global `CostTracker` singleton, so an isolated, unique
        // ledger path is required to avoid touching real user state and to
        // give this test a clean-slate budget.
        let workspace = tempfile::TempDir::new().expect("temp data dir");
        let mut config = Config {
            data_dir: workspace.path().to_path_buf(),
            config_path: workspace.path().join("config.toml"),
            ..Config::default()
        };
        config.cost = CostConfig {
            enabled: true,
            track_per_agent: true,
            ..CostConfig::default()
        };
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("mock-model".to_string()),
                    uri: Some(format!("http://{mock_addr}")),
                    timeout_secs: Some(5),
                    pricing: HashMap::from([
                        ("mock-model.input".to_string(), 3.0),
                        ("mock-model.output".to_string(), 15.0),
                    ]),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        config.agents.insert(
            "sender".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "recipient".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.peer_groups.insert(
            "ops".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                agents: vec![AgentAlias::new("sender"), AgentAlias::new("recipient")],
                ..PeerGroupConfig::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let control_plane = ControlPlaneHandle::open(workspace.path())
            .expect("isolated control plane should initialize");
        let task_store = Arc::clone(&control_plane.store);
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let lifecycle = authority.agent_lifecycle();
        let tool = SendMessageToPeerTool::new_with_capability(
            Arc::new(config.clone()),
            "sender",
            Some(authority.execution_capability()),
        )
        .expect("sender policy")
        .with_control_plane(control_plane);
        let result = tool
            .execute(json!({
                "channel": "telegram.prod",
                "target": "recipient",
                "message": "produce a one-line status update for the on-call rotation"
            }))
            .await
            .expect("execute should accept the peer send for detached delivery");
        assert!(
            result.success,
            "execute should accept the send for in-process delivery: {result:?}"
        );
        assert!(
            result.output.contains("task_id="),
            "accepted in-process delivery must expose its durable task id: {result:?}"
        );
        let task_id = result
            .output
            .split_once("task_id=")
            .and_then(|(_, value)| value.strip_suffix(')'))
            .map(str::to_string)
            .expect("accepted output must contain a durable task id");
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("recipient reaches paused provider");
        drop(tool);
        drop(authority);
        assert!(
            matches!(
                lifecycle.begin_delete("recipient"),
                Err(crate::live_config_authority::AgentDeleteBlocker::ActiveTurns { .. })
            ),
            "detached peer retains admission after its caller is dropped"
        );
        release.notify_one();

        // `execute()` already resolved the recipient's cost context off the
        // process-global tracker (synchronously, before the detached spawn).
        // Fetch the SAME Arc: same data_dir means same ledger path, so
        // `CostTracker::resolve_global` reuses it rather than building a
        // second one, to observe what the detached turn records.
        let tracker = CostTracker::get_or_init_global(config.cost.clone(), &config.data_dir)
            .expect("execute() must have resolved a process-global cost tracker for an enabled cost config");

        // The recipient's turn runs inside a detached `zeroclaw_spawn::spawn!`
        // task that `execute()` does not join. Poll for its completion with a
        // bounded, sleep-free yield loop (the same pattern already used for
        // detached-task synchronization in `rpc/dispatch.rs`), never a fixed
        // sleep.
        let mut recipient_summary = None;
        for _ in 0..20_000 {
            let summary = tracker
                .get_summary_for_agent("recipient")
                .expect("recipient cost summary should be queryable");
            if summary.request_count >= 1 {
                recipient_summary = Some(summary);
                break;
            }
            tokio::task::yield_now().await;
        }
        let recipient_summary = recipient_summary.expect(
            "the detached recipient turn must complete and record usage against the \
             recipient alias; if this fires, execute() is no longer threading the \
             cost-tracking scope into the spawned process_message future",
        );

        let terminal_snapshot = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = task_store
                    .get_snapshot(&task_id)
                    .await
                    .expect("peer task snapshot should be queryable")
                    .expect("accepted task should remain in the control plane");
                if snapshot.task.status.is_terminal() {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("peer task should reach a terminal state");
        assert_eq!(terminal_snapshot.task.status, TaskStatus::Completed);
        assert_eq!(
            terminal_snapshot.output.as_deref(),
            Some("peer turn complete")
        );
        assert!(terminal_snapshot.error.is_none());

        // (1) Usage lands on the recipient alias in the per-agent ledger,
        // through the REAL tool boundary end to end - not just the helper.
        assert_eq!(recipient_summary.request_count, 1);
        assert_eq!(recipient_summary.total_tokens, 1_200);
        let expected_cost = (1_000.0 * 3.0 / 1_000_000.0) + (200.0 * 15.0 / 1_000_000.0);
        assert!(
            (recipient_summary.session_cost_usd - expected_cost).abs() < 1e-9,
            "unexpected recipient cost: {} vs expected {expected_cost}",
            recipient_summary.session_cost_usd
        );

        let sender_summary = tracker
            .get_summary_for_agent("sender")
            .expect("sender cost summary should be queryable");
        assert_eq!(
            sender_summary.request_count, 0,
            "spend must not bleed onto the sending agent's alias"
        );

        assert_eq!(
            *request_count.lock(),
            1,
            "the recipient turn must have made exactly one real provider call \
             through the mock endpoint"
        );

        // (2) The recipient turn's provider call participates in the
        // shared, process-wide budget: lower the daily cap below what the
        // recipient just spent, then prove an UNRELATED agent's subsequent
        // budget check - through the same tracker Arc `execute()` resolved
        // - now observes it as exceeded. This proves the recipient's real,
        // execute()-triggered spend landed in the one ledger every agent's
        // budget check consults, not a silo the recipient alias owns
        // exclusively.
        tracker.update_config(CostConfig {
            enabled: true,
            track_per_agent: true,
            daily_limit_usd: recipient_summary.session_cost_usd / 2.0,
            ..CostConfig::default()
        });
        let unrelated_ctx =
            ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(HashMap::new()))
                .with_agent_alias("unrelated-agent");
        let budget_result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(unrelated_ctx), async { enforce_tool_loop_budget() })
            .await;
        assert!(
            budget_result.is_err(),
            "the recipient turn's real spend must count against the shared \
             process-wide daily budget, blocking an unrelated agent's next call"
        );

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while lifecycle.active_turn_count("recipient") != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("recipient finishes persistence and releases admission");
        assert!(lifecycle.begin_delete("recipient").is_ok());
        server.abort();
    }

    /// A headless SOP step that calls `send_message_to_peer` must keep the
    /// recipient's turn inside the step's tool scope. Detached spawn drops
    /// task-locals, so without restoring the scope the recipient rebuilds its
    /// full surface (sibling tools `delegate` / `spawn_subagent` already carry
    /// it).
    #[tokio::test]
    async fn peer_turn_started_inside_headless_step_keeps_step_tool_scope() {
        use crate::control_plane::ControlPlaneHandle;
        use axum::{Json, Router, extract::State, routing::post};
        use std::collections::HashMap;
        use zeroclaw_config::schema::{
            ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        type Bodies = Arc<Mutex<Vec<serde_json::Value>>>;
        async fn capture(
            State(bodies): State<Bodies>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            bodies.lock().push(body);
            Json(json!({
                "choices": [{"message": {"content": "ok"}}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1}
            }))
        }

        let bodies: Bodies = Arc::new(Mutex::new(Vec::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let app = Router::new()
            .route("/v1/chat/completions", post(capture))
            .with_state(bodies.clone());
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.expect("serve");
        });

        let workspace = tempfile::TempDir::new().expect("temp data dir");
        let mut config = Config {
            data_dir: workspace.path().to_path_buf(),
            config_path: workspace.path().join("config.toml"),
            ..Config::default()
        };
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("mock-model".to_string()),
                    uri: Some(format!("http://{addr}")),
                    timeout_secs: Some(5),
                    pricing: HashMap::new(),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        config.agents.insert(
            "sender".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "recipient".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.peer_groups.insert(
            "ops".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                agents: vec![AgentAlias::new("sender"), AgentAlias::new("recipient")],
                ..PeerGroupConfig::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        // The step may only message a peer; everything else is scoped out.
        let scope =
            crate::ports::sop::TestStepScope::allowing("run-1", 1, &["send_message_to_peer"]);

        let control_plane = ControlPlaneHandle::open(workspace.path())
            .expect("isolated control plane should initialize");
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let tool = SendMessageToPeerTool::new_with_capability(
            Arc::new(config.clone()),
            "sender",
            Some(authority.execution_capability()),
        )
        .expect("sender policy")
        .with_control_plane(control_plane);

        let result = crate::ports::sop::with_active_step_scope(
            scope,
            tool.execute(json!({
                "channel": "telegram.prod",
                "target": "recipient",
                "message": "status?"
            })),
        )
        .await
        .expect("execute should accept the peer send");
        assert!(result.success, "{result:?}");

        let mut first = None;
        for _ in 0..200_000 {
            if let Some(body) = bodies.lock().first().cloned() {
                first = Some(body);
                break;
            }
            tokio::task::yield_now().await;
        }
        let body = first.expect("the detached recipient turn must reach the provider");

        let offered: Vec<String> = body["tools"]
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|t| t["function"]["name"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            !offered.is_empty(),
            "precondition: the recipient request carried no native tool specs; body = {body}"
        );
        let outside: Vec<&String> = offered
            .iter()
            .filter(|name| name.as_str() != "send_message_to_peer")
            .collect();
        assert!(
            outside.is_empty(),
            "a peer turn started from inside a scoped headless SOP step was offered tools \
             outside the step scope: {outside:?}"
        );

        server.abort();
    }

    fn peer_policy_config(install: &std::path::Path) -> Config {
        let mut config = Config {
            data_dir: install.join("data"),
            config_path: install.join("config.toml"),
            ..Config::default()
        };
        config
            .risk_profiles
            .insert("default".into(), RiskProfileConfig::default());
        for alias in ["sender", "recipient"] {
            config.agents.insert(
                alias.to_string(),
                AliasedAgentConfig {
                    channels: vec!["telegram.prod".into()],
                    risk_profile: "default".into(),
                    ..AliasedAgentConfig::default()
                },
            );
        }
        config.peer_groups.insert(
            "ops".into(),
            PeerGroupConfig {
                channel: "telegram".into(),
                agents: vec![AgentAlias::new("sender"), AgentAlias::new("recipient")],
                external_peers: vec![PeerUsername::new("operator")],
                ..PeerGroupConfig::default()
            },
        );
        config
    }

    #[test]
    fn peer_constructors_propagate_missing_risk_profile() {
        let install = tempfile::TempDir::new().expect("isolated install");
        let mut config = peer_policy_config(install.path());
        config.agents.get_mut("sender").unwrap().risk_profile = "missing".into();
        let config = Arc::new(config);

        for with_capability in [false, true] {
            let result = if with_capability {
                SendMessageToPeerTool::new_with_capability(Arc::clone(&config), "sender", None)
            } else {
                SendMessageToPeerTool::new(Arc::clone(&config), "sender")
            };
            let error = result
                .err()
                .expect("invalid sender policy must refuse construction");
            assert!(error.to_string().contains("no resolvable risk_profile"));
            assert!(!config.agent_workspace_dir("sender").exists());
            assert!(
                !config.data_dir.exists(),
                "construction must not create a task store"
            );
        }
    }

    #[test]
    fn peer_constructors_propagate_workspace_creation_failure() {
        let install = tempfile::TempDir::new().expect("isolated install");
        let config = Arc::new(peer_policy_config(install.path()));
        let workspace = config.agent_workspace_dir("sender");
        std::fs::create_dir_all(workspace.parent().unwrap()).expect("workspace parent");
        std::fs::write(&workspace, b"keep this file").expect("block workspace creation");

        for with_capability in [false, true] {
            let result = if with_capability {
                SendMessageToPeerTool::new_with_capability(Arc::clone(&config), "sender", None)
            } else {
                SendMessageToPeerTool::new(Arc::clone(&config), "sender")
            };
            let error = result
                .err()
                .expect("workspace error must refuse construction");
            assert!(
                error
                    .to_string()
                    .contains("failed to create agent workspace dir")
            );
            assert_eq!(std::fs::read(&workspace).unwrap(), b"keep this file");
            assert!(
                !config.data_dir.exists(),
                "construction must not create a task store"
            );
        }
    }

    #[tokio::test]
    async fn send_message_to_peer_denied_in_readonly_autonomy() {
        // Sibling contract of a2a_send_denied_in_readonly_autonomy:
        // peer messaging is an Act and must refuse before any delivery.
        use crate::security::{AutonomyLevel, SecurityPolicy};

        let security = Arc::new(SecurityPolicy {
            autonomy: AutonomyLevel::ReadOnly,
            max_actions_per_hour: 1,
            ..SecurityPolicy::default()
        });
        let install = tempfile::TempDir::new().expect("isolated install");
        let config = peer_policy_config(install.path());
        let control_plane = ControlPlaneHandle::open(&config.data_dir).expect("task store");
        let task_store = Arc::clone(&control_plane.store);
        let tool = SendMessageToPeerTool::new_with_security(
            Arc::new(config),
            "sender",
            Arc::clone(&security),
        )
        .with_control_plane(control_plane);
        for target in ["recipient", "@operator"] {
            let result = tool
                .execute(json!({
                    "channel": "telegram.prod",
                    "target": target,
                    "message": "hola"
                }))
                .await
                .expect("execute returns a ToolResult");
            assert!(
                !result.success,
                "read-only sender must be refused; got {result:?}"
            );
            assert!(
                result
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("read-only")),
                "error must mention read-only; got {result:?}"
            );
        }
        assert!(
            !security.is_rate_limited(),
            "read-only refusals must not charge an action"
        );
        assert!(
            task_store
                .list_by_agent("recipient")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn send_message_to_peer_readonly_for_agent_creates_no_peer_inbox() {
        // Profile-based path: SecurityPolicy::for_agent(ReadOnly) must refuse
        // before admit_peer_inbox_task runs.
        use crate::control_plane::ControlPlaneHandle;
        use crate::security::{AutonomyLevel, SecurityPolicy};
        use zeroclaw_config::schema::RiskProfileConfig;

        let workspace = tempfile::TempDir::new().expect("temp data dir");
        let mut config = Config {
            data_dir: workspace.path().to_path_buf(),
            config_path: workspace.path().join("config.toml"),
            ..Config::default()
        };
        config.agents.insert(
            "sender".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                risk_profile: "ro".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config.agents.insert(
            "recipient".to_string(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                ..AliasedAgentConfig::default()
            },
        );
        config.peer_groups.insert(
            "ops".to_string(),
            PeerGroupConfig {
                channel: "telegram".into(),
                agents: vec![AgentAlias::new("sender"), AgentAlias::new("recipient")],
                ..PeerGroupConfig::default()
            },
        );
        config.risk_profiles.insert(
            "ro".to_string(),
            RiskProfileConfig {
                level: AutonomyLevel::ReadOnly,
                ..RiskProfileConfig::default()
            },
        );

        let policy = SecurityPolicy::for_agent(&config, "sender").expect("sender policy");
        assert!(!policy.can_act(), "readonly profile must disable can_act");

        let control_plane = ControlPlaneHandle::open(workspace.path())
            .expect("isolated control plane should initialize");
        let task_store = Arc::clone(&control_plane.store);
        let tool = SendMessageToPeerTool::new(Arc::new(config), "sender")
            .expect("sender policy")
            .with_control_plane(control_plane);

        let result = tool
            .execute(json!({
                "channel": "telegram.prod",
                "target": "recipient",
                "message": "hola"
            }))
            .await
            .expect("execute returns a ToolResult");
        assert!(
            !result.success,
            "read-only sender must be refused; got {result:?}"
        );
        assert!(
            result
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("read-only"),
            "error must mention read-only; got {result:?}"
        );

        let tasks = task_store
            .list_by_agent("recipient")
            .await
            .expect("recipient tasks");
        assert!(
            tasks.is_empty(),
            "readonly denial must not create a PeerInbox task in any state; got {tasks:?}"
        );
    }

    #[tokio::test]
    async fn send_message_to_peer_records_runtime_parent_and_ignores_model_parent_arg() {
        use crate::control_plane::ControlPlaneHandle;

        let workspace = tempfile::TempDir::new().expect("temp data dir");
        let config = peer_policy_config(workspace.path());
        let control_plane = ControlPlaneHandle::open(&config.data_dir).expect("task store");
        let task_store = Arc::clone(&control_plane.store);
        task_store
            .create(TaskRecord {
                id: "sending-turn".into(),
                kind: TaskKind::PeerInbox,
                agent: "sender".into(),
                status: TaskStatus::Running,
                owner_pid: std::process::id(),
                owner_boot_id: control_plane.boot_id.clone(),
                heartbeat_at: None,
                depth: 0,
                parent_id: None,
                originator_route: Some("telegram.prod".into()),
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: Some("root".into()),
                session_id: None,
                execution_epoch: 0,
                started_at: Utc::now().to_rfc3339(),
                finished_at: None,
            })
            .await
            .expect("parent row");

        let tool = SendMessageToPeerTool::new(Arc::new(config), "sender")
            .expect("sender policy")
            .with_control_plane(control_plane);
        let result = zeroclaw_spawn::scope_durable_task_id(Some("sending-turn".into()), async {
            tool.execute(json!({
                "channel": "telegram.prod",
                "target": "recipient",
                "message": "hola",
                "parent_id": "model-supplied-parent"
            }))
            .await
        })
        .await
        .expect("execute returns a ToolResult");
        assert!(result.success, "peer send rejected: {result:?}");

        let tasks = task_store
            .list_by_agent("recipient")
            .await
            .expect("recipient tasks");
        assert_eq!(tasks.len(), 1, "one durable peer task: {tasks:?}");
        assert_eq!(tasks[0].parent_id.as_deref(), Some("sending-turn"));
        assert_eq!(tasks[0].depth, 1);
        assert_ne!(
            tasks[0].parent_id.as_deref(),
            Some("model-supplied-parent"),
            "the model must not supply the parent link"
        );
    }

    #[tokio::test]
    async fn send_message_to_peer_consumes_action_budget() {
        use axum::{Json, Router, extract::State, routing::post};
        use zeroclaw_config::schema::{
            ModelProviderConfig, OllamaModelProviderConfig, RuntimeProfileConfig,
        };

        async fn respond(State(requests): State<Arc<AtomicUsize>>) -> Json<serde_json::Value> {
            requests.fetch_add(1, Ordering::SeqCst);
            Json(json!({"choices": [{"message": {"content": "peer received"}}]}))
        }
        let requests = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/v1/chat/completions", post(respond))
            .with_state(Arc::clone(&requests));
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, router).await.expect("local provider");
        });
        let install = tempfile::TempDir::new().expect("isolated install");
        let mut config = peer_policy_config(install.path());
        config.agents.get_mut("sender").unwrap().runtime_profile = "one-action".into();
        config.runtime_profiles.insert(
            "one-action".into(),
            RuntimeProfileConfig {
                max_actions_per_hour: 1,
                ..RuntimeProfileConfig::default()
            },
        );
        config.agents.get_mut("recipient").unwrap().model_provider = "ollama.test".into();
        config.providers.models.ollama.insert(
            "test".into(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("mock-model".into()),
                    uri: Some(format!("http://{address}")),
                    timeout_secs: Some(5),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );
        let control_plane = ControlPlaneHandle::open(&config.data_dir).expect("task store");
        let task_store = Arc::clone(&control_plane.store);
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let config = Arc::new(config);
        let tool = SendMessageToPeerTool::new_with_capability(
            Arc::clone(&config),
            "sender",
            Some(authority.execution_capability()),
        )
        .expect("sender policy")
        .with_control_plane(control_plane.clone());
        let security = Arc::clone(&tool.security);
        assert_eq!(security.max_actions_per_hour, 1);
        assert!(!security.is_rate_limited());
        let args = json!({
            "channel": "telegram.prod",
            "target": "recipient",
            "message": "hola"
        });
        let first = tool
            .execute(args.clone())
            .await
            .expect("first execute returns a ToolResult");
        assert!(
            first.success,
            "the admitted peer send must succeed: {first:?}"
        );
        assert!(
            security.is_rate_limited(),
            "the successful Act must consume the slot"
        );
        let task_id = first
            .output
            .split_once("task_id=")
            .unwrap()
            .1
            .trim_end_matches(')');
        let terminal = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = task_store.get_snapshot(task_id).await.unwrap().unwrap();
                if snapshot.task.status.is_terminal() {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("recipient completes through the local provider");
        assert_eq!(terminal.task.status, TaskStatus::Completed);
        assert_eq!(terminal.output.as_deref(), Some("peer received"));
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        let second_tool =
            SendMessageToPeerTool::new_with_security(config, "sender", Arc::clone(&security))
                .with_control_plane(control_plane);
        let second = second_tool
            .execute(args)
            .await
            .expect("second execute returns a ToolResult");
        assert!(
            !second.success,
            "second send must be refused; got {second:?}"
        );
        assert_eq!(
            second.error.as_deref(),
            Some("Rate limit exceeded: action budget exhausted")
        );
        assert_eq!(
            task_store.list_by_agent("recipient").await.unwrap().len(),
            1
        );
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "refused send must not reach the provider"
        );
        server.abort();
    }

    #[tokio::test]
    async fn peer_inbox_cancel_without_a_local_token_preserves_the_running_task() {
        let install = tempfile::TempDir::new().unwrap();
        let config = peer_policy_config(install.path());
        let cp = ControlPlaneHandle::open(&config.data_dir).unwrap();
        let task = admit_peer_inbox_task(
            Some(cp.store.as_ref()),
            &cp.boot_id,
            "sender",
            "recipient",
            "telegram.prod",
            || {},
        )
        .await
        .unwrap();
        let sender = SendMessageToPeerTool::new(Arc::new(config), "sender")
            .unwrap()
            .with_control_plane(cp.clone());
        let result = sender
            .execute(json!({"action": "cancel", "task_id": task.id}))
            .await
            .unwrap();
        assert!(!result.success);
        assert_eq!(
            result.error.unwrap(),
            crate::i18n::get_required_cli_string_with_args(
                "peer-delivery-cancel-not-local",
                &[("task_id", &task.id)],
            )
        );
        assert_eq!(
            cp.store.get(&task.id).await.unwrap().unwrap().status,
            TaskStatus::Running
        );
        assert!(settle_peer_inbox_task(cp.store.as_ref(), &task, Ok("finished".into())).await);
    }

    #[tokio::test]
    async fn send_message_to_peer_cancels_only_the_senders_running_recipient_turn() {
        assert_recipient_cancellation(false).await;
    }

    #[tokio::test]
    async fn peer_inbox_cancel_settles_a_pending_subagent() {
        // Daemon installation is process-global and cannot be reset between tests.
        const CHILD: &str = "ZEROCLAW_PEER_SUBAGENT_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tools::send_message_to_peer::tests::peer_inbox_cancel_settles_a_pending_subagent"])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        assert_recipient_cancellation(true).await;
    }

    async fn assert_recipient_cancellation(with_subagent: bool) {
        use axum::{Json, Router, extract::State, routing::post};
        use zeroclaw_config::schema::{ModelProviderConfig, OllamaModelProviderConfig};

        #[derive(Clone)]
        struct RequestState {
            with_subagent: bool,
            requests: Arc<AtomicUsize>,
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            request_dropped: Arc<AtomicBool>,
        }
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        async fn pause_provider_call(
            State(state): State<RequestState>,
            Json(_body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            let request = state.requests.fetch_add(1, Ordering::SeqCst);
            if state.with_subagent && request == 0 {
                return Json(json!({"choices": [{"message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{"id": "child", "type": "function", "function": {
                        "name": "spawn_subagent",
                        "arguments": r#"{"prompt":"wait for cancellation"}"#
                    }}]
                }, "finish_reason": "tool_calls"}]}));
            }
            if request == usize::from(state.with_subagent) {
                let _dropped = DropFlag(Arc::clone(&state.request_dropped));
                state.entered.notify_one();
                state.release.notified().await;
            }
            Json(json!({"choices": [{"message": {"content": "peer received"}}]}))
        }

        let requests = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let request_dropped = Arc::new(AtomicBool::new(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/v1/chat/completions", post(pause_provider_call))
            .with_state(RequestState {
                with_subagent,
                requests: Arc::clone(&requests),
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
                request_dropped: Arc::clone(&request_dropped),
            });
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, router).await.expect("local provider");
        });

        let install = tempfile::TempDir::new().expect("isolated install");
        let mut config = peer_policy_config(install.path());
        config.agents.insert(
            "other".into(),
            AliasedAgentConfig {
                channels: vec!["telegram.prod".into()],
                risk_profile: "default".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config
            .peer_groups
            .get_mut("ops")
            .expect("ops group")
            .agents
            .push(AgentAlias::new("other"));
        config.agents.get_mut("recipient").unwrap().model_provider = "ollama.test".into();
        config.providers.models.ollama.insert(
            "test".into(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("mock-model".into()),
                    uri: Some(format!("http://{address}")),
                    timeout_secs: Some(30),
                    ..ModelProviderConfig::default()
                },
                ..OllamaModelProviderConfig::default()
            },
        );

        if with_subagent {
            config
                .risk_profiles
                .get_mut("default")
                .unwrap()
                .auto_approve
                .push("spawn_subagent".into());
            let owner = crate::control_plane::ControlPlaneRecoveryOwner::start(&config.data_dir)
                .await
                .unwrap();
            assert!(crate::control_plane::init_control_plane(owner));
        }
        let control_plane = ControlPlaneHandle::open(&config.data_dir).expect("task store");
        let task_store = Arc::clone(&control_plane.store);
        let authority = crate::LiveConfigAuthority::new(config.clone());
        let config = Arc::new(config);
        let sender = SendMessageToPeerTool::new_with_capability(
            Arc::clone(&config),
            "sender",
            Some(authority.execution_capability()),
        )
        .expect("sender policy")
        .with_control_plane(control_plane.clone());
        let other = SendMessageToPeerTool::new_with_capability(
            Arc::clone(&config),
            "other",
            Some(authority.execution_capability()),
        )
        .expect("other policy")
        .with_control_plane(control_plane);

        let accepted = sender
            .execute(json!({
                "channel": "telegram.prod",
                "target": "recipient",
                "message": "hold"
            }))
            .await
            .expect("send returns a ToolResult");
        assert!(accepted.success, "peer send rejected: {accepted:?}");
        let task_id = accepted
            .output
            .split_once("task_id=")
            .and_then(|(_, value)| value.strip_suffix(')'))
            .map(str::to_string)
            .expect("accepted output must contain a durable task id");

        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("recipient reaches the paused provider");

        let child_id = if with_subagent {
            let tasks = task_store.list_by_agent("recipient").await.unwrap();
            let child = tasks
                .iter()
                .find(|t| t.kind == TaskKind::Subagent)
                .unwrap_or_else(|| panic!("expected a registered subagent: {tasks:?}"));
            assert_eq!(child.status, TaskStatus::Running);
            Some(child.id.clone())
        } else {
            None
        };

        let foreign = other
            .execute(json!({
                "action": "cancel",
                "task_id": task_id
            }))
            .await
            .expect("foreign cancel returns a ToolResult");
        assert!(
            !foreign.success,
            "another sender must not cancel this peer task: {foreign:?}"
        );
        let still_running = task_store
            .get_snapshot(&task_id)
            .await
            .unwrap()
            .expect("task");
        assert_eq!(still_running.task.status, TaskStatus::Running);

        let cancelled = sender
            .execute(json!({
                "action": "cancel",
                "task_id": task_id
            }))
            .await
            .expect("cancel returns a ToolResult");
        assert!(cancelled.success, "sender cancel rejected: {cancelled:?}");

        let terminal = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = task_store.get_snapshot(&task_id).await.unwrap().unwrap();
                if snapshot.task.status.is_terminal() {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelled peer task reaches a terminal state");
        assert_eq!(terminal.task.status, TaskStatus::Cancelled);
        assert!(terminal.output.is_none());
        tokio::time::timeout(Duration::from_secs(5), async {
            while !request_dropped.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelling the peer task must drop the recipient's provider call");

        if let Some(child_id) = child_id {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let child = task_store.get(&child_id).await.unwrap().unwrap();
                    if child.status.is_terminal() {
                        assert_eq!(child.status, TaskStatus::Cancelled);
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the dropped subagent row must settle before restart");
        }

        release.notify_waiters();
        let again = sender
            .execute(json!({
                "action": "cancel",
                "task_id": task_id
            }))
            .await
            .expect("second cancel returns a ToolResult");
        assert!(
            !again.success,
            "a cancelled peer task must stay cancelled: {again:?}"
        );

        let follow_up = sender
            .execute(json!({
                "channel": "telegram.prod",
                "target": "recipient",
                "message": "continue"
            }))
            .await
            .expect("follow-up send returns a ToolResult");
        assert!(
            follow_up.success,
            "unrelated later recipient work must still run: {follow_up:?}"
        );
        let follow_up_id = follow_up
            .output
            .split_once("task_id=")
            .and_then(|(_, value)| value.strip_suffix(')'))
            .map(str::to_string)
            .expect("follow-up output must contain a durable task id");
        let follow_up_terminal = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snapshot = task_store
                    .get_snapshot(&follow_up_id)
                    .await
                    .unwrap()
                    .unwrap();
                if snapshot.task.status.is_terminal() {
                    return snapshot;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("follow-up peer task reaches a terminal state");
        assert_eq!(follow_up_terminal.task.status, TaskStatus::Completed);
        assert_eq!(
            task_store
                .get_snapshot(&task_id)
                .await
                .unwrap()
                .unwrap()
                .task
                .status,
            TaskStatus::Cancelled
        );

        server.abort();
    }

    #[test]
    fn peer_inbox_cancel_visibility_is_sender_owned_and_skips_plugin_wakes() {
        let mut task = TaskRecord {
            id: "task".into(),
            kind: TaskKind::PeerInbox,
            agent: "recipient".into(),
            status: TaskStatus::Running,
            owner_pid: 1,
            owner_boot_id: "boot".into(),
            heartbeat_at: None,
            depth: 0,
            parent_id: None,
            originator_route: Some("telegram.prod".into()),
            originator_chain: Vec::new(),
            delivered: false,
            idem_key: None,
            principal_id: Some("sender".into()),
            session_id: None,
            execution_epoch: 0,
            started_at: Utc::now().to_rfc3339(),
            finished_at: None,
        };
        assert!(peer_inbox_visible_to_sender(&task, "sender"));
        assert!(!peer_inbox_visible_to_sender(&task, "other"));
        task.originator_route = Some("plugin:waker".into());
        assert!(!peer_inbox_visible_to_sender(&task, "sender"));
    }
}

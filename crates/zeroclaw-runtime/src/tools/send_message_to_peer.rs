//! Agent-loop tool that sends a message to a configured peer on a
//! shared channel.

use crate::agent::cost::{
    TOOL_LOOP_COST_TRACKING_CONTEXT, TOOL_LOOP_TURN_USAGE, ToolLoopCostTrackingContext, TurnUsage,
    tool_loop_cost_tracking_context_for_agent,
};
use crate::control_plane::{
    ControlPlaneHandle, TaskKind, TaskRecord, TaskRegistry, TaskStatus,
    control_plane as global_control_plane,
};
use crate::cron::scheduler::deliver_announcement;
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
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult};
use zeroclaw_config::schema::Config;

const PEER_SETTLEMENT_RETRY_DELAY: Duration = Duration::from_millis(25);
const PEER_SETTLEMENT_MAX_RETRY_DELAY: Duration = Duration::from_secs(5);
mod history;

#[derive(Debug, Clone)]
struct PeerInboxTask {
    id: String,
    owner_pid: u32,
    owner_boot_id: String,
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
                }
            },
            "required": ["channel", "target", "message"]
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

        // `is_known_peer` already inherits type-wide grants onto a dotted
        // alias, so a second lookup on the bare type would let an
        // instance-specific ignore be overridden by that grant.
        let resolved = resolve_peer_set(&self.config, &self.sender_alias);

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
        let agent_listens_on_channel = self
            .config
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
        let target_is_agent = self
            .config
            .agents
            .keys()
            .any(|alias| alias.to_ascii_lowercase() == target_norm);

        if target_is_agent {
            // The target's resolved alias may differ in case from the
            // raw input ("@Beta" -> "beta"). Look up the canonical
            // alias once so the agent loop's `agent_alias` field
            // matches the [agents.<alias>] config key.
            let canonical = self
                .config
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
                .unwrap_or_else(|| Arc::clone(&self.config));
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
            let task_owner_pid = task.owner_pid;
            let task_owner_boot_id = task.owner_boot_id.clone();
            let history_source = zeroclaw_kernel::session::engine::current_engine_session_source();
            let history_admission = admission.clone();
            let history_channel = channel.clone();
            let parent_step_scope = crate::sop::active_scope::active_headless_step_scope();
            zeroclaw_spawn::spawn!(async move {
                let native = async {
                    match history_source {
                        Some(source) => {
                            let admission = history_admission.ok_or_else(|| {
                                anyhow::Error::msg("peer_history_target_admission_missing")
                            })?;
                            history::open(
                                source,
                                admission,
                                &task_id,
                                &sender,
                                &recipient_alias,
                                &history_channel,
                            )
                            .await
                            .map(Some)
                        }
                        None => Ok(None),
                    }
                }
                .await;
                let mut ingress = zeroclaw_api::ingress::IngressContext::agent_direct();
                ingress.origin = zeroclaw_api::ingress::TurnOrigin::AgentDirect;
                ingress.internal_principal =
                    Some(zeroclaw_api::ingress::InternalPrincipal::PeerAgent {
                        sender_alias: sender.clone(),
                    });
                let internal_principal = ingress.internal_principal.clone();
                let input = zeroclaw_api::session_events::capture::EngineTurnInput {
                    execution_workspace: None,
                    reply_route: None,
                    turn_id: format!("peer-turn-{task_id}"),
                    agent_alias: Some(recipient_alias.clone()),
                    ingress,
                    parts: zeroclaw_api::session_events::capture::EngineInputPart::text_and_files(
                        body.clone(),
                        vec![],
                    ),
                    provider_ref: String::new(),
                    model: String::new(),
                };
                // Keep the admitted recipient turn out of the cost-scope wrappers.
                let turn: Pin<Box<dyn Future<Output = Result<String>> + Send + '_>> = match bound {
                    Some(bound) => Box::pin(crate::agent::loop_::process_message_shared_with_capabilities(
                        cfg, live_config, bound.capabilities, bound.principal,
                        &turn_recipient_alias, &body, None,
                        zeroclaw_api::ingress::TurnOrigin::AgentDirect, admission, internal_principal,
                    )),
                    None => Box::pin(crate::agent::loop_::process_message_shared_with_live_config_and_admission_and_principal(
                        cfg, live_config, &turn_recipient_alias, &body, None,
                        zeroclaw_api::ingress::TurnOrigin::AgentDirect, admission, internal_principal,
                    )),
                };
                let turn = Box::pin(async {
                    match native {
                        Ok(Some(port)) => port.execute(input, turn).await,
                        Ok(None) => turn.await,
                        Err(error) => Err(error),
                    }
                });
                let result = crate::sop::active_scope::with_inherited_headless_step_scope(
                    parent_step_scope,
                    run_peer_turn_with_panic_recovery(cost_ctx, turn_usage, turn),
                )
                .await;
                if let Err(error) = settle_peer_inbox_task(
                    task_store.as_ref(),
                    &PeerInboxTask {
                        id: task_id.clone(),
                        owner_pid: task_owner_pid,
                        owner_boot_id: task_owner_boot_id.clone(),
                    },
                    result,
                )
                .await
                {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "task_id": task_id,
                                "sender": sender,
                                "recipient": recipient_alias,
                                "error": format!("{error:#}"),
                            })),
                        "peer-message terminal settlement failed"
                    );
                }
            });

            return Ok(ToolResult {
                success: true,
                output: peer_acceptance_output(&canonical, &task.id).into(),
                error: None,
            });
        }

        match deliver_announcement(&self.config, &channel, &target, None, &message).await {
            Ok(()) => Ok(ToolResult {
                success: true,
                output: format!("delivered to external peer {target:?} on {channel}").into(),
                error: None,
            }),
            Err(e) => Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("delivery failed: {e:#}")),
            }),
        }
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
) -> Result<PeerInboxTask>
where
    F: FnOnce(),
{
    let registry = registry.ok_or_else(|| {
        anyhow::Error::msg("in-process peer delivery requires an available durable task store")
    })?;
    let task = PeerInboxTask {
        id: uuid::Uuid::new_v4().to_string(),
        owner_pid: std::process::id(),
        owner_boot_id: owner_boot_id.to_string(),
    };
    registry
        .create(TaskRecord {
            id: task.id.clone(),
            kind: TaskKind::PeerInbox,
            agent: recipient_alias.to_string(),
            status: TaskStatus::Running,
            owner_pid: task.owner_pid,
            owner_boot_id: task.owner_boot_id.clone(),
            heartbeat_at: None,
            depth: 0,
            parent_id: None,
            originator_route: Some(channel.to_string()),
            originator_chain: Vec::new(),
            delivered: false,
            idem_key: None,
            principal_id: Some(sender_alias.to_string()),
            started_at: Utc::now().to_rfc3339(),
            finished_at: None,
        })
        .await?;
    dispatch();
    Ok(task)
}

async fn settle_peer_inbox_task(
    registry: &dyn TaskRegistry,
    task: &PeerInboxTask,
    result: Result<String>,
) -> Result<bool> {
    let (status, output, error) = match result {
        Ok(response) => (TaskStatus::Completed, Some(response), None),
        Err(error) => (TaskStatus::Failed, None, Some(format!("{error:#}"))),
    };

    let mut failures = 0_u32;
    loop {
        match registry
            .transition_terminal_if_owner(
                &task.id,
                task.owner_pid,
                &task.owner_boot_id,
                status,
                output.clone(),
                error.clone(),
            )
            .await
        {
            Ok(won) => {
                if failures > 0 {
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                            .with_attrs(::serde_json::json!({
                                "task_id": &task.id,
                                "attempts": failures + 1,
                                "transition_won": won,
                            })),
                        "peer-message terminal transition recovered"
                    );
                }
                if won {
                    return Ok(true);
                }
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Success)
                        .with_attrs(::serde_json::json!({ "task_id": &task.id })),
                    "peer-message terminal winner already recorded"
                );
                return Ok(false);
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                if failures == 1 || failures.is_power_of_two() {
                    ::zeroclaw_log::record!(
                        WARN,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Write)
                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                            .with_attrs(::serde_json::json!({
                                "task_id": &task.id,
                                "attempt": failures,
                                "error": format!("{error:#}"),
                            })),
                        "peer-message terminal transition will retry"
                    );
                }
            }
        }

        let multiplier = 1_u32 << failures.saturating_sub(1).min(8);
        let delay = PEER_SETTLEMENT_RETRY_DELAY
            .saturating_mul(multiplier)
            .min(PEER_SETTLEMENT_MAX_RETRY_DELAY);
        tokio::time::sleep(delay).await;
    }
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
         as the `channel` parameter.",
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
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    fn task_for_settlement(task_id: &str) -> PeerInboxTask {
        PeerInboxTask {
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
        assert!(record.idem_key.is_none());
        assert_eq!(dispatches.load(Ordering::SeqCst), 1);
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
        assert!(
            settle_peer_inbox_task(&store, &success_task, Ok("response".into()))
                .await
                .expect("success settlement")
        );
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
            .expect("failure settlement")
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

        assert!(
            settle_peer_inbox_task(&store, &task, result)
                .await
                .expect("panic settlement")
        );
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
    async fn peer_inbox_terminal_settlement_retries_transient_store_errors() {
        let registry = MockRegistry::retrying_terminal_settlement(4);
        let settled = settle_peer_inbox_task(
            &registry,
            &task_for_settlement("task-retry"),
            Ok("response".into()),
        )
        .await
        .expect("fifth settlement attempt should succeed");
        assert!(settled);
        assert_eq!(registry.terminal_calls.load(Ordering::SeqCst), 5);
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
        .await
        .expect("losing CAS is not a settlement error");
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
                "jsonl",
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
                "jsonl",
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
        if run_peer_boundary_in_isolated_process(
            "tools::send_message_to_peer::tests::peer_turn_cost_scope_through_execute_boundary_attributes_recipient_and_shares_budget",
        ) {
            return;
        }
        peer_turn_boundary(None, false).await;
    }
    #[tokio::test]
    async fn native_peer_detached_owner_and_live_revocation_preserve_execution_evidence() {
        if run_peer_boundary_in_isolated_process(
            "tools::send_message_to_peer::tests::native_peer_detached_owner_and_live_revocation_preserve_execution_evidence",
        ) {
            return;
        }
        for backend in ["sqlite", "jsonl"] {
            peer_turn_boundary(Some(backend), false).await;
            peer_turn_boundary(Some(backend), true).await;
        }
    }
    fn run_peer_boundary_in_isolated_process(test_name: &str) -> bool {
        // Other tests replace or disable the process-global cost tracker.
        // Exercise the real singleton in an isolated process so the detached
        // recipient and its observer always refer to the same ledger owner.
        const ISOLATED: &str = "ZEROCLAW_TEST_PEER_BOUNDARY_ISOLATED";
        if std::env::var(ISOLATED).as_deref() != Ok(test_name) {
            let result = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args(["--exact", test_name, "--nocapture"])
                .env(ISOLATED, test_name)
                .output()
                .expect("isolated peer test");
            assert!(
                result.status.success(),
                "stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr),
            );
            return true;
        }
        false
    }
    async fn peer_turn_boundary(native_backend: Option<&str>, revoke: bool) {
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
        if let Some(backend) = native_backend {
            config.channels.session_backend = backend.into();
        }
        config.memory.backend = "none".into();
        config.memory.auto_save = false;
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
        let source = native_backend.map(|_| {
            Arc::new(zeroclaw_session_host::NativeSessionHub::new(
                authority.live_handle(),
            ))
        });
        let execute = tool.execute(json!({
            "channel": "telegram.prod",
            "target": "recipient",
            "message": "produce a one-line status update for the on-call rotation"
        }));
        let result = match &source {
            Some(source) => {
                zeroclaw_kernel::session::engine::scope_engine_session_source(
                    source.clone(),
                    execute,
                )
                .await
            }
            None => execute.await,
        }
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
        if revoke {
            let mut updated = config.clone();
            updated.peer_groups.clear();
            authority.publish_for_test(updated);
        }
        if !revoke {
            drop(authority);
        }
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
        let tracker = CostTracker::get_or_init_global(
            config.cost.clone(),
            &config.data_dir,
            &config.channels.session_backend,
        )
        .expect(
            "execute() must have resolved a process-global cost tracker for an enabled cost config",
        );

        // The recipient's turn runs inside a detached `zeroclaw_spawn::spawn!`
        // task that `execute()` does not join. Poll for its completion with a
        // bounded, sleep-free yield loop (the same pattern already used for
        // detached-task synchronization in `rpc/dispatch.rs`), never a fixed
        // sleep.
        if revoke {
            let snapshot = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let snapshot = task_store
                        .get_snapshot(&task_id)
                        .await
                        .expect("snapshot")
                        .expect("task");
                    if snapshot.task.status.is_terminal() {
                        break snapshot;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("revoked task settles");
            assert_eq!(snapshot.task.status, TaskStatus::Failed);
            assert_eq!(
                *request_count.lock(),
                1,
                "revocation never causes provider replay"
            );
            let family = task_id.clone();
            assert!(source.is_some(), "native source");
            let stream = zeroclaw_api::session_events::SessionStreamId::from_key(family.clone())
                .expect("stream");
            let store = zeroclaw_infra::session_events::scoped::ScopedEventStore::open(
                workspace.path(),
                &family,
            )
            .expect("store");
            let page = zeroclaw_api::session_events::SessionEventStore::read_page(
                &store,
                &stream,
                &zeroclaw_api::session_events::EventCursor::beginning(stream),
                None,
                256,
            )
            .expect("events");
            assert!(page.events.iter().any(|event| event.body.kind()
                == zeroclaw_api::session_events::EventKind::ProviderAttemptStarted));
            assert!(
                page.events.iter().any(|event| event.body.kind()
                    == zeroclaw_api::session_events::EventKind::ProviderAttemptCompleted),
                "revocation preserves the already admitted provider result"
            );
            let completions = page
                .events
                .iter()
                .filter_map(|event| match &event.body.data {
                    zeroclaw_api::session_events::EventData::TurnCommitted { completion_ref } => {
                        Some(completion_ref)
                    }
                    _ => None,
                })
                .map(|reference| {
                    let zeroclaw_api::session_events::PayloadRead::Present(payload) =
                        zeroclaw_api::session_events::SessionEventStore::read_payload(
                            &store,
                            &reference.payload_id,
                        )
                        .expect("completion payload")
                    else {
                        panic!("completion payload must remain readable");
                    };
                    serde_json::from_slice::<zeroclaw_api::session_events::TurnCompletion>(
                        &payload.body,
                    )
                    .expect("typed completion")
                })
                .collect::<Vec<_>>();
            assert_eq!(completions.len(), 1, "revocation records one turn outcome");
            assert!(
                matches!(
                    completions[0],
                    zeroclaw_api::session_events::TurnCompletion::Failed { .. }
                ),
                "revocation records failure and cannot settle the turn successfully"
            );
            server.abort();
            return;
        }
        let recipient_summary = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let summary = tracker
                    .get_summary_for_agent("recipient")
                    .expect("recipient cost summary");
                if summary.request_count >= 1 {
                    break summary;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("detached recipient records usage against its own alias");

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
        if source.is_some() {
            let family = task_id.clone();
            let stream = zeroclaw_api::session_events::SessionStreamId::from_key(family.clone())
                .expect("stream");
            let store = zeroclaw_infra::session_events::scoped::ScopedEventStore::open(
                workspace.path(),
                &family,
            )
            .expect("family");
            let page = zeroclaw_api::session_events::SessionEventStore::read_page(
                &store,
                &stream,
                &zeroclaw_api::session_events::EventCursor::beginning(stream),
                None,
                256,
            )
            .expect("events");
            assert_eq!(
                page.events
                    .iter()
                    .filter(|event| event.body.kind()
                        == zeroclaw_api::session_events::EventKind::ProviderAttemptCompleted)
                    .count(),
                1
            );
            assert_eq!(
                page.events
                    .iter()
                    .filter(|event| event.body.kind()
                        == zeroclaw_api::session_events::EventKind::TurnCommitted)
                    .count(),
                1
            );
        }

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
            ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig, SopConfig,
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
        let scope = crate::sop::active_scope::HeadlessStepScope {
            run_id: "run-1".into(),
            step: crate::sop::SopStep {
                number: 1,
                scope: Some(crate::sop::StepToolScope {
                    allow: Some(vec!["send_message_to_peer".into()]),
                    deny: Vec::new(),
                }),
                ..crate::sop::SopStep::default()
            },
            config: SopConfig {
                step_scope_enforce: true,
                ..SopConfig::default()
            },
        };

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

        let result = crate::sop::active_scope::with_active_headless_step_scope(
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
}

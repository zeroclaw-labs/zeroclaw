//! Per-turn output routing tool (`send_via`).

use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use zeroclaw_api::channel::{Channel, RoutedPeer, SendDelivery, SendMessage};
use zeroclaw_api::tool::{Tool, ToolOutput, ToolResult, ToolSpec};
use zeroclaw_config::multi_agent::OutputModality;
use zeroclaw_config::multi_agent::PeerGroupConfig;
use zeroclaw_config::multi_agent::{
    PeerRouteLookup, ResolvedPeerRoute, lookup_peer_route, routed_peers_of_group,
};
use zeroclaw_config::policy::{SecurityPolicy, ToolOperation};

/// Per-tool channel-map handle — matches `zeroclaw_runtime::tools::PerToolChannelHandle`.
pub type PerToolChannelHandle = Arc<parking_lot::RwLock<HashMap<String, Arc<dyn Channel>>>>;

/// Resolves the peer groups that include the active agent, read live from config
/// at call time so a config reload (membership / `external_peers` / channel alias /
/// `output_modality`) takes effect without rebuilding the tool registry.
pub type AgentPeerGroupResolver = Arc<dyn Fn() -> HashMap<String, PeerGroupConfig> + Send + Sync>;

tokio::task_local! {
    pub static TURN_ROUTING: Option<TurnRoutingHandle>;
    /// Reply identity of the channel turn currently running `send_via`.
    /// Immediate sends to the originating recipient inherit this so a
    /// threaded turn's `send_via` body lands in the same thread as the
    /// ordinary reply.
    pub static TURN_REPLY_CONTEXT: Option<TurnReplyContext>;
}

/// Originating reply identity for the active channel turn.
#[derive(Debug, Clone)]
pub struct TurnReplyContext {
    /// Inbound `reply_target` the ordinary reply would address.
    pub recipient: String,
    /// Inbound thread identifier, if the turn is threaded.
    pub thread_ts: Option<String>,
    /// Inbound message id the ordinary reply answers.
    pub in_reply_to: Option<String>,
    /// Reply subject the ordinary email reply would carry, if any.
    pub subject: Option<String>,
    /// References chain the ordinary email reply would carry.
    pub references: Vec<String>,
}

/// Return type of [`SendViaTool::resolve_target`]: resolved channel key, channel arc,
/// modality, and optional explicit recipient.
type ResolvedTarget = Result<(String, Arc<dyn Channel>, OutputModality, Option<Recipient>), String>;

/// Where a `send_via` message is addressed on the resolved channel.
#[derive(Debug, Clone)]
struct Recipient {
    /// Channel-native address the message is posted to.
    address: String,
    /// The peer route that supplied `address`, when a configured route did.
    peer_route: Option<ResolvedPeerRoute>,
}

/// The routed peer a message posted on `route` is sent for, with the peer as
/// written in the route key; the channel renders its mention and applies its
/// own ID format (see [`SendMessage::with_routed_peer`]).
#[must_use]
pub fn routed_peer(route: &ResolvedPeerRoute) -> RoutedPeer {
    RoutedPeer {
        peer: route.peer.trim().to_string(),
        mention: route.mention,
    }
}

/// The `send_via` rejection for a peer group without one eligible routed
/// external peer on a channel that needs routes.
fn no_routed_peer_error(group_name: &str, channel_key: &str) -> String {
    crate::i18n::get_required_tool_string_with_args(
        "tool-send-via-error-no-routed-peer",
        &[("group", group_name), ("channel", channel_key)],
    )
}

/// A single per-turn routing instruction written by `send_via` in no-body mode.
/// The orchestrator reads this after `run_tool_call_loop` returns.
#[derive(Debug, Clone)]
pub struct TurnRoutingEntry {
    /// Target channel key (e.g. `"telegram.default"`). `None` = originating channel.
    pub channel: Option<String>,
    /// Modality to apply for delivery.
    pub modality: OutputModality,
    /// Explicit recipient override. `None` = inherit from `msg.reply_target`.
    pub recipient: Option<String>,
    /// The external peer route that supplied `recipient`, if any. A routed
    /// reply is posted for that peer; see [`TurnRoutingEntry::routed_peer`].
    pub peer_route: Option<ResolvedPeerRoute>,
}

impl TurnRoutingEntry {
    /// The peer a reply on this route is posted for, to attach with
    /// [`SendMessage::with_routed_peer`]; `None` when no peer route applies.
    #[must_use]
    pub fn routed_peer(&self) -> Option<RoutedPeer> {
        self.peer_route.as_ref().map(routed_peer)
    }
}

/// One successful immediate (`body`) delivery performed by `send_via` this
/// turn. The orchestrator's duplicate-delivery guard reads these after the
/// tool loop: when the turn's ordinary reply targets the same channel and
/// recipient with identical content, delivering it again would duplicate the
/// message, so the ordinary reply is suppressed.
#[derive(Debug, Clone)]
pub struct ImmediateSendRecord {
    /// Resolved channel key the message was sent through (e.g. `"telegram.default"`).
    pub channel_key: String,
    /// Concrete recipient the message was addressed to.
    pub recipient: String,
    /// Message content exactly as sent.
    pub body: String,
    /// Thread identifier carried by the immediate send, if any.
    pub thread_ts: Option<String>,
    /// Reply parent carried by the immediate send, if any.
    pub in_reply_to: Option<String>,
    /// Subject carried by the immediate send, if any.
    pub subject: Option<String>,
    /// References chain carried by the immediate send.
    pub references: Vec<String>,
}

/// One turn's routing state: routing instructions written in no-body mode and
/// the immediate deliveries performed in body mode.
#[derive(Debug, Default)]
pub struct TurnRouting {
    /// Routing instructions for the turn's main reply; the last entry wins.
    pub routes: Vec<TurnRoutingEntry>,
    /// Immediate (`body`) sends that were actually delivered this turn.
    pub immediate_sends: Vec<ImmediateSendRecord>,
}

/// Handle to one turn's routing state. The orchestrator creates a fresh handle
/// before each `run_tool_call_loop` call, scopes it into [`TURN_ROUTING`] for the
/// duration of the loop, and reads it back after the loop completes.
pub type TurnRoutingHandle = Arc<Mutex<TurnRouting>>;

/// Routing needs a live reply consumer. A registered channel alone is not
/// evidence that the current task owns a channel turn.
fn has_turn_routing() -> bool {
    TURN_ROUTING
        .try_with(|handle| handle.is_some())
        .unwrap_or(false)
}

fn description_for_routing(routing_available: bool) -> &'static str {
    static ROUTING: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    static BACKGROUND: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let (cache, key) = if routing_available {
        (&ROUTING, "tool-send-via-description-routing")
    } else {
        (&BACKGROUND, "tool-send-via-description-background")
    };
    cache
        .get_or_init(|| crate::i18n::get_required_tool_string(key))
        .as_str()
}

fn schema_for_routing(routing_available: bool) -> serde_json::Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "target": {
                "type": "string",
                "description": crate::i18n::get_required_tool_string("tool-send-via-param-target")
            },
            "modality": {
                "type": "string",
                "enum": ["text", "voice"],
                "description": crate::i18n::get_required_tool_string("tool-send-via-param-modality")
            },
            "body": {
                "type": "string",
                "description": crate::i18n::get_required_tool_string("tool-send-via-param-body")
            }
        }
    });
    if !routing_available {
        schema["required"] = json!(["target", "body"]);
        schema["properties"]["target"]["description"] = json!(
            crate::i18n::get_required_tool_string("tool-send-via-param-background-target")
        );
        schema["properties"]["body"]["description"] = json!(crate::i18n::get_required_tool_string(
            "tool-send-via-param-background-body"
        ));
        schema["properties"]["body"]["minLength"] = json!(1);
    }
    schema
}

fn description_for_current_turn() -> &'static str {
    description_for_routing(has_turn_routing())
}

fn schema_for_current_turn() -> serde_json::Value {
    schema_for_routing(has_turn_routing())
}

/// Re-project deferred discovery at read time, without changing a catalog shared
/// by concurrent turns. The send tool remains the owner of its metadata.
pub(crate) fn contextual_discovery_spec(spec: &ToolSpec) -> Option<ToolSpec> {
    if spec.name != "send_via" {
        return None;
    }
    let mut current = spec.clone();
    current.description = description_for_current_turn().to_string();
    current.parameters = Arc::new(schema_for_current_turn());
    Some(current)
}

/// Static routing/modality wording that suggests a `send_via` call. Each entry
/// is a multiword phrase that, taken whole, requests a destination or delivery
/// modality — chosen to survive the trait's word-boundary matching contract
/// without firing on ordinary prose. Deliberately excluded: bare deadline /
/// style wording like "reply by" ("reply by Friday"), "respond by", "reply in"
/// ("reply in 5 minutes"), and "reply as" ("reply as soon as you can"), which
/// carry no routing intent. Live channel and peer-group names are added per
/// call on top.
const STATIC_INVOCATION_TRIGGERS: &[&str] = &[
    "send this to",
    "send it to",
    "send that to",
    "send to my",
    "forward this to",
    "forward it to",
    "redirect to",
    "reply by voice",
    "reply by text",
    "reply via",
    "by voice",
    "via voice",
    "as voice",
    "voice message",
    "voice note",
    "text only",
    "via email",
    "email this",
    "email it",
    "email me",
];

/// Dynamic trigger entries shorter than this are dropped. Word-boundary
/// matching already stops `dev` from firing inside `device`, but very short
/// names (1–2 characters) collide with too many standalone words to be useful
/// triggers. Compared by character count, not byte length.
const MIN_DYNAMIC_TRIGGER_LEN: usize = 3;

/// Agent-callable tool for per-turn output routing and channel fanout.
pub struct SendViaTool {
    security: Arc<SecurityPolicy>,
    channel_map: PerToolChannelHandle,
    /// Resolves the active agent's peer groups live from config at call time.
    agent_peer_groups: AgentPeerGroupResolver,
}

impl SendViaTool {
    /// Project static channel-prompt metadata. The channel owner knows that
    /// its real turns install a reply consumer; this does not install a fake
    /// TURN_ROUTING handle or change execution/discovery for headless tasks.
    pub fn channel_prompt_spec(spec: &ToolSpec) -> Option<ToolSpec> {
        if spec.name != "send_via" {
            return None;
        }
        let mut projected = spec.clone();
        projected.description = description_for_routing(true).to_string();
        projected.parameters = Arc::new(schema_for_routing(true));
        Some(projected)
    }

    pub fn new(
        security: Arc<SecurityPolicy>,
        channel_map: PerToolChannelHandle,
        agent_peer_groups: AgentPeerGroupResolver,
    ) -> Self {
        Self {
            security,
            channel_map,
            agent_peer_groups,
        }
    }

    /// Returns `true` if the peer group's `channel` field covers `channel_key`.
    /// A bare type (`"telegram"`) covers every alias (`"telegram.default"`).
    fn peer_group_covers_channel(pg_channel: &str, channel_key: &str) -> bool {
        if pg_channel == channel_key {
            return true;
        }
        if !pg_channel.contains('.') {
            channel_key.split('.').next() == Some(pg_channel)
        } else {
            false
        }
    }

    /// The recipient for a send to peer group `group_name` on `channel_key`.
    ///
    /// On a channel that supports peer routes (see
    /// [`Channel::supports_peer_routes`]) a peer entry identifies a user, not
    /// somewhere to post, so the recipient comes only from a configured route:
    /// exactly one external peer of the group must have an eligible route, and
    /// routes for that peer in the agent's other groups covering the channel
    /// must agree. On any other channel the group's first external peer is the
    /// recipient, and a route in the group is refused rather than ignored. A
    /// group with no external peers has no recipient on any channel, as before.
    fn group_recipient(
        group_name: &str,
        group: &PeerGroupConfig,
        channel_key: &str,
        supports_peer_routes: bool,
        agent_peer_groups: &HashMap<String, PeerGroupConfig>,
    ) -> Result<Option<Recipient>, String> {
        if !supports_peer_routes {
            // Names the group whose routes table the operator must remove.
            let routes_unsupported = |offending: &str| {
                crate::i18n::get_required_tool_string_with_args(
                    "tool-send-via-error-routes-unsupported",
                    &[("group", offending), ("channel", channel_key)],
                )
            };
            if !group.routes.is_empty() {
                return Err(routes_unsupported(group_name));
            }
            let Some(peer) = group.external_peers.first() else {
                return Ok(None);
            };
            // A route for the same peer in another of the agent's groups
            // covering this channel is refused too, never ignored.
            let scope = agent_peer_groups
                .iter()
                .map(|(name, group)| (name.as_str(), group));
            if !matches!(
                lookup_peer_route(scope, channel_key, peer.as_str()),
                PeerRouteLookup::Unrouted
            ) {
                // On a channel without peer routes every routes table covering
                // it is misconfigured, so naming the first one is accurate.
                let mut offending: Vec<&str> = agent_peer_groups
                    .iter()
                    .filter(|(_, g)| !g.routes.is_empty() && g.covers_channel(channel_key))
                    .map(|(name, _)| name.as_str())
                    .collect();
                offending.sort_unstable();
                return Err(routes_unsupported(
                    offending.first().copied().unwrap_or(group_name),
                ));
            }
            return Ok(Some(Recipient {
                address: peer.as_str().to_string(),
                peer_route: None,
            }));
        }
        if group.external_peers.is_empty() {
            return Ok(None);
        }
        let routed = routed_peers_of_group(group, agent_peer_groups.values(), channel_key);
        let peer = match routed.as_slice() {
            [peer] => peer,
            [] => return Err(no_routed_peer_error(group_name, channel_key)),
            several => {
                return Err(crate::i18n::get_required_tool_string_with_args(
                    "tool-send-via-error-several-routed-peers",
                    &[
                        ("group", group_name),
                        ("channel", channel_key),
                        ("peers", &several.join(", ")),
                    ],
                ));
            }
        };
        let scope = agent_peer_groups
            .iter()
            .map(|(name, group)| (name.as_str(), group));
        match lookup_peer_route(scope, channel_key, peer) {
            PeerRouteLookup::Routed(route) => Ok(Some(Recipient {
                address: route.destination.clone(),
                peer_route: Some(route),
            })),
            PeerRouteLookup::Conflict(groups) => {
                Err(crate::i18n::get_required_tool_string_with_args(
                    "tool-send-via-error-route-conflict",
                    &[
                        ("peer", peer.as_str()),
                        ("channel", channel_key),
                        ("groups", &groups.join(", ")),
                    ],
                ))
            }
            PeerRouteLookup::Unrouted => Err(no_routed_peer_error(group_name, channel_key)),
        }
    }

    /// Resolve `target` to `(channel_key, channel, peer_group_output_modality)`.
    /// `target` may be a peer group name, a composite channel key, or a bare type.
    /// Returns `Err(reason)` when the target is rejected or not found.
    fn resolve_target(&self, target: &str) -> ResolvedTarget {
        let channel_map = self.channel_map.read();
        // Resolved live from config each call so reloads take effect immediately.
        let agent_peer_groups = (self.agent_peer_groups)();

        // --- 1. Try as peer group name ---
        if let Some(pg) = agent_peer_groups.get(target) {
            let pg_channel = &pg.channel;

            let resolved = if pg_channel.contains('.') {
                channel_map
                    .get(pg_channel.as_str())
                    .map(|ch| (pg_channel.as_str().to_string(), Arc::clone(ch)))
            } else {
                let default_key = format!("{pg_channel}.default");
                channel_map
                    .get(&default_key)
                    .map(|ch| (default_key, Arc::clone(ch)))
            };

            return match resolved {
                Some((key, ch)) => {
                    let recipient = Self::group_recipient(
                        target,
                        pg,
                        &key,
                        ch.supports_peer_routes(),
                        &agent_peer_groups,
                    )?;
                    Ok((key, ch, pg.output_modality, recipient))
                }
                None => Err(format!(
                    "Peer group '{target}' specifies channel '{pg_channel}' \
                     but no matching channel is registered (a bare type resolves \
                     to '<type>.default'; name an exact alias to target another)"
                )),
            };
        }

        // --- 2. Try as exact or bare channel key ---
        let (channel_key, channel) = if let Some(ch) = channel_map.get(target) {
            (target.to_string(), Arc::clone(ch))
        } else if !target.contains('.') {
            let default_key = format!("{target}.default");
            match channel_map.get(&default_key) {
                Some(ch) => (default_key, Arc::clone(ch)),
                None => {
                    return Err(format!(
                        "Channel '{target}' not found. Available: {:?}",
                        channel_map.keys().collect::<Vec<_>>()
                    ));
                }
            }
        } else {
            return Err(format!(
                "Channel '{target}' not found. Available: {:?}",
                channel_map.keys().collect::<Vec<_>>()
            ));
        };

        let mut matching: Vec<(&String, &PeerGroupConfig)> = agent_peer_groups
            .iter()
            .filter(|(_, pg)| Self::peer_group_covers_channel(&pg.channel, &channel_key))
            .collect();

        match matching.len() {
            0 => Err(format!(
                "Channel '{channel_key}' is not within any peer group this agent belongs to"
            )),
            1 => {
                let (name, pg) = matching.remove(0);
                let recipient = Self::group_recipient(
                    name,
                    pg,
                    &channel_key,
                    channel.supports_peer_routes(),
                    &agent_peer_groups,
                )?;
                Ok((channel_key, channel, pg.output_modality, recipient))
            }
            _ => {
                let mut names: Vec<&str> = matching.iter().map(|(name, _)| name.as_str()).collect();
                names.sort_unstable();
                Err(format!(
                    "Channel '{channel_key}' is covered by multiple peer groups ({}); \
                     use a peer group name as the target to disambiguate the recipient",
                    names.join(", ")
                ))
            }
        }
    }
}

#[async_trait]
impl Tool for SendViaTool {
    fn name(&self) -> &str {
        "send_via"
    }

    fn description(&self) -> &str {
        description_for_current_turn()
    }

    fn invocation_triggers(&self) -> Vec<String> {
        let mut triggers: std::collections::BTreeSet<String> = STATIC_INVOCATION_TRIGGERS
            .iter()
            .map(|t| (*t).to_string())
            .collect();

        // Character count, not byte length: the rule excludes 1–2 *character*
        // names, and a short multibyte name (e.g. a 1-char CJK alias) has a
        // byte length >= 3 that a `.len()` check would wrongly admit. Counted
        // on the ORIGINAL configured name, before lowercasing: Unicode
        // lowercase can expand one scalar into several (e.g. 'İ' → "i̇"), and
        // counting afterwards would let an excluded-length name through.
        let long_enough = |s: &str| s.chars().count() >= MIN_DYNAMIC_TRIGGER_LEN;

        // Live views, mirroring resolve_target: recomputed per call so config
        // reloads (channels, peer groups) take effect without a registry rebuild.
        for key in self.channel_map.read().keys() {
            if let Some((channel_type, alias)) = key.split_once('.') {
                if long_enough(channel_type) {
                    triggers.insert(channel_type.to_lowercase());
                }
                let alias_lower = alias.to_lowercase();
                // "default" is an implementation alias, not user wording.
                if alias_lower != "default" && long_enough(alias) {
                    triggers.insert(alias_lower);
                }
            }
            if long_enough(key) {
                triggers.insert(key.to_lowercase());
            }
        }
        for group in (self.agent_peer_groups)().keys() {
            if long_enough(group) {
                triggers.insert(group.to_lowercase());
            }
        }

        triggers.into_iter().collect()
    }

    fn parameters_schema(&self) -> serde_json::Value {
        schema_for_current_turn()
    }

    async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
        if let Err(e) = self
            .security
            .enforce_tool_operation(ToolOperation::Act, "send_via")
        {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::default(),
                error: Some(format!("Action blocked: {e}")),
            });
        }

        let target = args
            .get("target")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        let body = args
            .get("body")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string);

        let explicit_modality = args.get("modality").and_then(|v| v.as_str()).map(|s| {
            if s == "voice" {
                OutputModality::Voice
            } else {
                OutputModality::Text
            }
        });

        // ── Immediate send mode (body present) ───────────────────────────────
        if let Some(body) = body {
            let target_key = match target {
                Some(ref t) => t.clone(),
                None => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::json(json!({
                            "status": "rejected",
                            "reason": "`target` is required when `body` is present"
                        })),
                        error: None,
                    });
                }
            };

            let (channel_key, channel, pg_modality, recipient) =
                match self.resolve_target(&target_key) {
                    Ok(v) => v,
                    Err(reason) => {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::json(json!({
                                "target": target_key,
                                "status": "rejected",
                                "reason": reason
                            })),
                            error: None,
                        });
                    }
                };

            // Fail closed: immediate-send requires a concrete recipient from the
            // peer group's external_peers. Without one we cannot address the message.
            let recipient = match recipient {
                Some(r) => r,
                None => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::json(json!({
                            "target": target_key,
                            "status": "rejected",
                            "reason": "target peer group has no external_peers configured; \
                                       cannot determine send recipient"
                        })),
                        error: None,
                    });
                }
            };

            let modality = explicit_modality.unwrap_or(pg_modality);
            // A message on a peer route is posted for that peer; the channel
            // renders the mention and the route limits who may be pinged.
            let mut message = SendMessage::new(&body, &recipient.address)
                .with_routed_peer(recipient.peer_route.as_ref().map(routed_peer));
            message = match modality {
                OutputModality::Voice => message.force_voice(),
                OutputModality::Text => message.suppress_voice(),
                OutputModality::Mirror => message,
            };
            if let Some(ctx) = TURN_REPLY_CONTEXT
                .try_with(|ctx| ctx.clone())
                .ok()
                .flatten()
                && ctx.recipient == recipient.address
            {
                message = message
                    .in_thread(ctx.thread_ts.clone())
                    .in_reply_to(ctx.in_reply_to.clone());
                if let Some(subject) = ctx.subject.clone() {
                    message = message.subject(subject);
                }
                message.references = ctx.references.clone();
            }

            return match channel.send_with_delivery(&message).await {
                Ok(SendDelivery::Delivered) => {
                    // Record only a confirmed delivery. `Ok` from `send` is
                    // not proof the body reached the destination.
                    let _ = TURN_ROUTING.try_with(|handle| {
                        if let Some(handle) = handle {
                            handle
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .immediate_sends
                                .push(ImmediateSendRecord {
                                    channel_key: channel_key.clone(),
                                    recipient: recipient.address.clone(),
                                    body: body.clone(),
                                    thread_ts: message.thread_ts.clone(),
                                    in_reply_to: message.in_reply_to.clone(),
                                    subject: message.subject.clone(),
                                    references: message.references.clone(),
                                });
                        }
                    });
                    let mut output = json!({
                        "target": channel_key,
                        "mode": "immediate",
                        "resolved_modality": modality_str(modality),
                        "status": "ok"
                    });
                    if recipient.peer_route.is_some() {
                        output["destination"] = json!(recipient.address);
                    }
                    Ok(ToolResult {
                        success: true,
                        output: ToolOutput::json(output),
                        error: None,
                    })
                }
                Ok(SendDelivery::NotDelivered) => {
                    let mut output = json!({
                        "target": channel_key,
                        "mode": "immediate",
                        "resolved_modality": modality_str(modality),
                        "status": "ok"
                    });
                    if recipient.peer_route.is_some() {
                        output["destination"] = json!(recipient.address);
                    }
                    Ok(ToolResult {
                        success: true,
                        output: ToolOutput::json(output),
                        error: None,
                    })
                }
                Err(e) => Ok(ToolResult {
                    success: false,
                    output: ToolOutput::json(json!({
                        "target": channel_key,
                        "status": "failed",
                        "reason": e.to_string()
                    })),
                    error: None,
                }),
            };
        }

        // ── Routing instruction mode (no body) ───────────────────────────────
        if !has_turn_routing() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::json(json!({
                    "status": "rejected",
                    "reason": crate::i18n::get_required_tool_string("tool-send-via-error-no-active-reply")
                })),
                error: None,
            });
        }
        if target.is_none() && explicit_modality.is_none() {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::json(json!({
                    "status": "rejected",
                    "reason": "at least one of `target` or `modality` is required when `body` is absent"
                })),
                error: None,
            });
        }

        // Resolve channel + peer-group modality if a target was given.
        let (resolved_channel, resolved_modality, resolved_recipient) = if let Some(ref t) = target
        {
            match self.resolve_target(t) {
                Ok((key, _ch, pg_modality, recipient)) => {
                    // Fail closed: a cross-channel redirect must have a concrete recipient
                    // from external_peers so the orchestrator can address the target channel.
                    // (Modality-only routing with no target uses msg.reply_target instead.)
                    if recipient.is_none() {
                        return Ok(ToolResult {
                            success: false,
                            output: ToolOutput::json(json!({
                                "target": t,
                                "status": "rejected",
                                "reason": "target peer group has no external_peers configured; \
                                           cannot determine routing recipient"
                            })),
                            error: None,
                        });
                    }
                    (
                        Some(key),
                        explicit_modality.unwrap_or(pg_modality),
                        recipient,
                    )
                }
                Err(reason) => {
                    return Ok(ToolResult {
                        success: false,
                        output: ToolOutput::json(json!({
                            "target": t,
                            "status": "rejected",
                            "reason": reason
                        })),
                        error: None,
                    });
                }
            }
        } else {
            // No target → same channel. Keep this branch total even if the
            // validation above is later rearranged.
            let Some(modality) = explicit_modality else {
                return Ok(ToolResult {
                    success: false,
                    output: ToolOutput::json(json!({
                        "status": "rejected",
                        "reason": "modality is required when target and body are absent"
                    })),
                    error: None,
                });
            };
            (None, modality, None)
        };

        let (recipient, peer_route) = match resolved_recipient {
            Some(Recipient {
                address,
                peer_route,
            }) => (Some(address), peer_route),
            None => (None, None),
        };
        let destination = peer_route.as_ref().map(|route| route.destination.clone());
        let entry = TurnRoutingEntry {
            channel: resolved_channel.clone(),
            modality: resolved_modality,
            recipient,
            peer_route,
        };

        // Write to the current turn's routing handle. Each turn scopes its own
        // handle into TURN_ROUTING, so concurrent turns sharing this one tool
        // never see each other's routes. Outside a scoped turn the instruction
        // is ignored (no orchestrator reads it back).
        let queued = TURN_ROUTING
            .try_with(|handle| {
                if let Some(handle) = handle {
                    handle
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .routes
                        .push(entry);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);

        if !queued {
            return Ok(ToolResult {
                success: false,
                output: ToolOutput::json(json!({
                    "target": resolved_channel.as_deref().unwrap_or("<originating>"),
                    "status": "ignored",
                    "reason": "routing is only available while handling a channel turn"
                })),
                error: None,
            });
        }

        let mut output = json!({
            "target": resolved_channel.as_deref().unwrap_or("<originating>"),
            "mode": "routing",
            "resolved_modality": modality_str(resolved_modality),
            "status": "queued"
        });
        if let Some(destination) = destination {
            output["destination"] = json!(destination);
        }
        Ok(ToolResult {
            success: true,
            output: ToolOutput::json(output),
            error: None,
        })
    }
}

fn modality_str(m: OutputModality) -> &'static str {
    match m {
        OutputModality::Voice => "voice",
        OutputModality::Text => "text",
        OutputModality::Mirror => "mirror",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
    use zeroclaw_api::channel::ChannelMessage;
    use zeroclaw_config::multi_agent::{AgentAlias, PeerGroupConfig, PeerUsername};

    struct StubChannel {
        name: String,
        sent: Arc<parking_lot::RwLock<Vec<SendMessage>>>,
        peer_routes: bool,
    }

    impl StubChannel {
        fn new(name: &str) -> Self {
            Self {
                name: name.to_string(),
                sent: Arc::new(parking_lot::RwLock::new(Vec::new())),
                peer_routes: false,
            }
        }

        /// A channel that declares peer routes, like one that identifies
        /// external peers by user ID.
        fn with_peer_routes(name: &str) -> Self {
            Self {
                peer_routes: true,
                ..Self::new(name)
            }
        }
    }

    impl Attributable for StubChannel {
        fn role(&self) -> Role {
            Role::Channel(ChannelKind::Webhook)
        }
        fn alias(&self) -> &str {
            "test"
        }
    }

    #[async_trait]
    impl Channel for StubChannel {
        fn name(&self) -> &str {
            &self.name
        }
        async fn send(&self, message: &SendMessage) -> anyhow::Result<()> {
            self.sent.write().push(message.clone());
            Ok(())
        }
        fn supports_peer_routes(&self) -> bool {
            self.peer_routes
        }
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Test wrapper that scopes a per-turn `TURN_ROUTING` handle around each
    /// `execute`, mirroring what the orchestrator does around its tool loop.
    struct TestTool {
        inner: SendViaTool,
        routing: TurnRoutingHandle,
    }

    impl TestTool {
        async fn execute(&self, args: serde_json::Value) -> anyhow::Result<ToolResult> {
            TURN_ROUTING
                .scope(Some(Arc::clone(&self.routing)), self.inner.execute(args))
                .await
        }
    }

    fn make_tool(
        channels: Vec<(&str, Arc<dyn Channel>)>,
        peer_groups: HashMap<String, PeerGroupConfig>,
    ) -> (TestTool, TurnRoutingHandle) {
        let map: PerToolChannelHandle = Arc::new(parking_lot::RwLock::new(HashMap::new()));
        for (name, ch) in channels {
            map.write().insert(name.to_string(), ch);
        }
        let routing: TurnRoutingHandle = Arc::new(Mutex::new(TurnRouting::default()));
        let groups = Arc::new(peer_groups);
        let inner = SendViaTool::new(
            Arc::new(SecurityPolicy::default()),
            map,
            Arc::new(move || (*groups).clone()),
        );
        let tool = TestTool {
            inner,
            routing: Arc::clone(&routing),
        };
        (tool, routing)
    }

    fn pg(channel: &str, agents: &[&str]) -> PeerGroupConfig {
        PeerGroupConfig {
            channel: channel.into(),
            agents: agents.iter().map(|a| AgentAlias::new(*a)).collect(),
            output_modality: OutputModality::Text,
            ..PeerGroupConfig::default()
        }
    }

    #[tokio::test]
    async fn background_schema_requires_content_but_channel_turn_keeps_routing() {
        let (tool, routing) = make_tool(vec![], HashMap::new());
        let assert_background = || {
            assert_eq!(
                tool.inner.parameters_schema()["required"],
                json!(["target", "body"])
            );
            assert!(tool.inner.description().contains("non-empty `body`"));
        };
        assert_background();
        TURN_ROUTING
            .scope(None, async { assert_background() })
            .await;
        TURN_ROUTING
            .scope(Some(routing), async {
                assert!(tool.inner.parameters_schema().get("required").is_none());
                assert!(tool.inner.description().contains("routing instruction"));
            })
            .await;
        assert_background();
    }

    #[tokio::test]
    async fn background_missing_content_is_rejected_without_sending() {
        let ch = Arc::new(StubChannel::new("telegram"));
        let sent = Arc::clone(&ch.sent);
        let groups = HashMap::from([(
            "notifications".into(),
            pg_with_peers("telegram", &["operator"], &["@recipient"]),
        )]);
        let (tool, _) = make_tool(vec![("telegram.default", ch)], groups);
        for body in [serde_json::Value::Null, json!(""), json!("   ")] {
            let result = tool
                .inner
                .execute(json!({"target": "notifications", "body": body}))
                .await
                .unwrap();
            assert!(!result.success);
            assert!(result.output.contains("non-empty `body`"));
            assert!(sent.read().is_empty());
        }
    }

    #[tokio::test]
    async fn background_send_starts_conversation_without_inbound_turn() {
        let ch = Arc::new(StubChannel::new("telegram"));
        let sent = Arc::clone(&ch.sent);
        let groups = HashMap::from([(
            "notifications".into(),
            pg_with_peers("telegram", &["operator"], &["@recipient"]),
        )]);
        let (tool, _) = make_tool(vec![("telegram.default", ch)], groups);
        // Bypass TestTool's channel-turn wrapper: no routing scope exists.
        let result = tool
            .inner
            .execute(json!({
                "target": "notifications", "body": "Scheduled notification"
            }))
            .await
            .unwrap();
        assert!(result.success);
        let output: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(output["mode"], "immediate");
        assert_eq!(output["status"], "ok");
        assert_eq!(sent.read().len(), 1);
        assert_eq!(sent.read()[0].recipient, "@recipient");

        let denied = tool
            .inner
            .execute(json!({
                "target": "unconfigured", "body": "Must not send"
            }))
            .await
            .unwrap();
        assert!(!denied.success);
        assert_eq!(sent.read().len(), 1);
    }

    #[test]
    fn invocation_triggers_combine_static_and_live_names() {
        let (tool, _routing) = make_tool(
            vec![
                ("telegram.default", Arc::new(StubChannel::new("telegram"))),
                ("email.work", Arc::new(StubChannel::new("email"))),
            ],
            HashMap::from([("Family".to_string(), pg("telegram", &["ana"]))]),
        );
        let triggers = tool.inner.invocation_triggers();
        let has = |t: &str| triggers.iter().any(|x| x == t);

        // Static routing/modality wording.
        assert!(has("send it to"));
        assert!(has("via voice"));
        // Channel types, full keys, and non-default aliases.
        assert!(has("telegram"));
        assert!(has("telegram.default"));
        assert!(has("email"));
        assert!(has("email.work"));
        assert!(has("work"));
        // Peer-group names, lowercased.
        assert!(has("family"));
        // The implementation alias never becomes a bare trigger word.
        assert!(!has("default"));
        // Deadline / style wording that carries no routing intent must NOT be
        // a trigger (would false-positive under the matching contract on
        // "reply by Friday", "respond by noon", "reply as soon as you can").
        for prose in [
            "reply by",
            "respond by",
            "reply in",
            "reply as",
            "deliver to",
        ] {
            assert!(
                !has(prose),
                "ambiguous phrase must not be a trigger: {prose}"
            );
        }
        // Everything is lowercase: the scan contract is case-insensitive
        // matching against a lowercased message.
        assert!(triggers.iter().all(|t| t == &t.to_lowercase()));
        // Under word-boundary matching (zeroclaw_api::tool::
        // invocation_trigger_matches), a short channel type like "email" is a
        // safe whole-word trigger and must not be dropped for length.
        assert!(has("email"));
    }

    #[test]
    fn invocation_triggers_follow_live_config_changes() {
        let map: PerToolChannelHandle = Arc::new(parking_lot::RwLock::new(HashMap::new()));
        let groups: Arc<parking_lot::RwLock<HashMap<String, PeerGroupConfig>>> =
            Arc::new(parking_lot::RwLock::new(HashMap::new()));
        let resolver: AgentPeerGroupResolver = {
            let groups = Arc::clone(&groups);
            Arc::new(move || groups.read().clone())
        };
        let tool = SendViaTool::new(
            Arc::new(SecurityPolicy::default()),
            Arc::clone(&map),
            resolver,
        );

        let before = tool.invocation_triggers();
        assert!(!before.iter().any(|t| t == "family"));
        assert!(!before.iter().any(|t| t == "discord"));

        map.write().insert(
            "discord.main".to_string(),
            Arc::new(StubChannel::new("discord")) as Arc<dyn Channel>,
        );
        groups
            .write()
            .insert("family".to_string(), pg("discord", &["ana"]));

        let after = tool.invocation_triggers();
        assert!(after.iter().any(|t| t == "discord"));
        assert!(after.iter().any(|t| t == "main"));
        assert!(after.iter().any(|t| t == "family"));
    }

    #[test]
    fn short_multibyte_names_are_excluded_by_character_count() {
        // A one-character CJK peer-group name is 3 bytes but 1 character; the
        // min-length rule excludes 1–2 character names, so it must not become
        // a trigger (a byte-length check would wrongly admit it). A
        // three-character CJK name clears the rule.
        let (tool, _routing) = make_tool(
            vec![("telegram.default", Arc::new(StubChannel::new("telegram")))],
            HashMap::from([
                ("東".to_string(), pg("telegram", &["ana"])),
                ("東京都".to_string(), pg("telegram", &["ana"])),
            ]),
        );
        let triggers = tool.inner.invocation_triggers();
        assert!(!triggers.iter().any(|t| t == "東"));
        assert!(triggers.iter().any(|t| t == "東京都"));
    }

    #[test]
    fn name_length_is_counted_before_lowercase_expansion() {
        // Unicode lowercase can expand a scalar: 'İ' (U+0130) lowercases to
        // "i\u{307}" (two scalars). A two-character configured name like "İs"
        // becomes three scalars after lowercasing, so a post-lowercase count
        // would wrongly admit a name the 1–2 character rule excludes. The
        // floor must be applied to the original configured name.
        let name = "İs";
        assert_eq!(name.chars().count(), 2);
        assert!(name.to_lowercase().chars().count() >= MIN_DYNAMIC_TRIGGER_LEN);

        let (tool, _routing) = make_tool(
            vec![("telegram.default", Arc::new(StubChannel::new("telegram")))],
            HashMap::from([(name.to_string(), pg("telegram", &["ana"]))]),
        );
        let triggers = tool.inner.invocation_triggers();
        assert!(
            !triggers.iter().any(|t| t == &name.to_lowercase()),
            "case-expanding two-character name must stay excluded; got {triggers:?}"
        );

        // A three-character name containing the same expanding scalar still
        // clears the rule and lands lowercased.
        let (tool, _routing) = make_tool(
            vec![("telegram.default", Arc::new(StubChannel::new("telegram")))],
            HashMap::from([("İst".to_string(), pg("telegram", &["ana"]))]),
        );
        let triggers = tool.inner.invocation_triggers();
        assert!(
            triggers.iter().any(|t| t == &"İst".to_lowercase()),
            "three-character name must remain a trigger after lowercasing"
        );
    }

    fn pg_with_peers(channel: &str, agents: &[&str], peers: &[&str]) -> PeerGroupConfig {
        PeerGroupConfig {
            channel: channel.into(),
            agents: agents.iter().map(|a| AgentAlias::new(*a)).collect(),
            external_peers: peers.iter().map(|p| PeerUsername::new(*p)).collect(),
            ..PeerGroupConfig::default()
        }
    }

    fn pg_voice_with_peers(channel: &str, agents: &[&str], peers: &[&str]) -> PeerGroupConfig {
        PeerGroupConfig {
            channel: channel.into(),
            agents: agents.iter().map(|a| AgentAlias::new(*a)).collect(),
            output_modality: OutputModality::Voice,
            external_peers: peers.iter().map(|p| PeerUsername::new(*p)).collect(),
            ..PeerGroupConfig::default()
        }
    }

    // ── Routing instruction mode ──────────────────────────────────────────────

    #[tokio::test]
    async fn routing_modality_text_pushes_entry() {
        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), pg("telegram", &["elisa"]));
        let (tool, routing) = make_tool(vec![], groups);

        let result = tool.execute(json!({ "modality": "text" })).await.unwrap();

        assert!(result.success, "{:?}", result.error);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "queued");
        assert_eq!(out["mode"], "routing");
        assert_eq!(out["resolved_modality"], "text");

        let state = routing.lock().unwrap();
        let entries = &state.routes;
        assert_eq!(entries.len(), 1);
        assert!(entries[0].channel.is_none());
        assert!(matches!(entries[0].modality, OutputModality::Text));
    }

    #[tokio::test]
    async fn routing_modality_voice_pushes_entry() {
        let mut groups = HashMap::new();
        groups.insert("g1".to_string(), pg("telegram", &["elisa"]));
        let (tool, routing) = make_tool(vec![], groups);

        let result = tool.execute(json!({ "modality": "voice" })).await.unwrap();

        assert!(result.success);
        let state = routing.lock().unwrap();
        let entries = &state.routes;
        assert_eq!(entries.len(), 1);
        assert!(matches!(entries[0].modality, OutputModality::Voice));
    }

    #[tokio::test]
    async fn routing_with_target_pushes_channel_entry() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let mut groups = HashMap::new();
        // Target group must have external_peers so fail-close doesn't trigger.
        groups.insert(
            "g1".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@recipient"]),
        );
        let (tool, routing) = make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({ "target": "telegram.default", "modality": "voice" }))
            .await
            .unwrap();

        assert!(result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["mode"], "routing");
        let state = routing.lock().unwrap();
        let entries = &state.routes;
        assert_eq!(entries[0].channel.as_deref(), Some("telegram.default"));
        assert!(matches!(entries[0].modality, OutputModality::Voice));
        assert_eq!(
            entries[0].recipient.as_deref(),
            Some("@recipient"),
            "routing entry must carry the peer group's resolved recipient"
        );
    }

    #[tokio::test]
    async fn routing_with_target_rejected_when_no_external_peers() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let mut groups = HashMap::new();
        // No external_peers — cross-channel routing must fail closed.
        groups.insert("g1".to_string(), pg("telegram", &["elisa"]));
        let (tool, routing) = make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({ "target": "telegram.default", "modality": "voice" }))
            .await
            .unwrap();

        assert!(!result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "rejected");
        assert!(
            out["reason"]
                .as_str()
                .unwrap()
                .contains("no external_peers")
        );
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    #[tokio::test]
    async fn routing_no_target_no_modality_rejected() {
        let (tool, routing) = make_tool(vec![], HashMap::new());

        let result = tool.execute(json!({})).await.unwrap();

        assert!(!result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "rejected");
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    // ── Immediate send mode ───────────────────────────────────────────────────

    #[tokio::test]
    async fn immediate_send_with_body_and_target() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let sent = Arc::clone(&ch.sent);
        let mut groups = HashMap::new();
        groups.insert(
            "g1".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, routing) = make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({
                "target": "telegram.default",
                "body": "extra message"
            }))
            .await
            .unwrap();

        assert!(result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["mode"], "immediate");
        assert_eq!(out["status"], "ok");
        // message was actually sent, addressed to the peer group's recipient
        assert_eq!(sent.read().len(), 1);
        assert_eq!(
            sent.read()[0].recipient,
            "@amaury",
            "immediate send must deliver to the resolved external_peers recipient"
        );
        // routing state untouched
        assert!(routing.lock().unwrap().routes.is_empty());

        // delivery recorded for the orchestrator's same-turn duplicate guard
        let state = routing.lock().unwrap();
        assert_eq!(state.immediate_sends.len(), 1);
        assert_eq!(state.immediate_sends[0].channel_key, "telegram.default");
        assert_eq!(state.immediate_sends[0].recipient, "@amaury");
        assert_eq!(state.immediate_sends[0].body, "extra message");
        assert_eq!(state.immediate_sends[0].thread_ts, None);
        assert_eq!(state.immediate_sends[0].in_reply_to, None);
    }

    struct NoopDeliveryChannel;

    impl Attributable for NoopDeliveryChannel {
        fn role(&self) -> Role {
            Role::Channel(ChannelKind::Webhook)
        }
        fn alias(&self) -> &str {
            "noop"
        }
    }

    #[async_trait]
    impl Channel for NoopDeliveryChannel {
        fn name(&self) -> &str {
            "telegram.default"
        }
        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_with_delivery(&self, _message: &SendMessage) -> anyhow::Result<SendDelivery> {
            Ok(SendDelivery::NotDelivered)
        }
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn immediate_send_does_not_record_undelivered_ok() {
        let mut groups = HashMap::new();
        groups.insert(
            "g1".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, routing) = make_tool(
            vec![(
                "telegram.default",
                Arc::new(NoopDeliveryChannel) as Arc<dyn Channel>,
            )],
            groups,
        );

        let result = tool
            .execute(json!({
                "target": "telegram.default",
                "body": "Hello"
            }))
            .await
            .unwrap();

        assert!(result.success);
        assert!(
            routing.lock().unwrap().immediate_sends.is_empty(),
            "Ok without equivalent delivery must not arm the duplicate guard"
        );
    }

    #[tokio::test]
    async fn immediate_send_inherits_turn_reply_identity_for_originating_recipient() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let sent = Arc::clone(&ch.sent);
        let mut groups = HashMap::new();
        groups.insert(
            "g1".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, routing) = make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = TURN_REPLY_CONTEXT
            .scope(
                Some(TurnReplyContext {
                    recipient: "@amaury".to_string(),
                    thread_ts: Some("thread-9".to_string()),
                    in_reply_to: Some("msg-1".to_string()),
                    subject: Some("Re: Status".to_string()),
                    references: vec!["parent-1".to_string(), "msg-1".to_string()],
                }),
                tool.execute(json!({
                    "target": "telegram.default",
                    "body": "Hello"
                })),
            )
            .await
            .unwrap();

        assert!(result.success);
        assert_eq!(sent.read()[0].thread_ts.as_deref(), Some("thread-9"));
        assert_eq!(sent.read()[0].in_reply_to.as_deref(), Some("msg-1"));
        assert_eq!(sent.read()[0].subject.as_deref(), Some("Re: Status"));
        assert_eq!(
            sent.read()[0].references,
            ["parent-1".to_string(), "msg-1".to_string()]
        );
        let state = routing.lock().unwrap();
        assert_eq!(
            state.immediate_sends[0].thread_ts.as_deref(),
            Some("thread-9")
        );
        assert_eq!(
            state.immediate_sends[0].in_reply_to.as_deref(),
            Some("msg-1")
        );
        assert_eq!(
            state.immediate_sends[0].subject.as_deref(),
            Some("Re: Status")
        );
        assert_eq!(
            state.immediate_sends[0].references,
            ["parent-1".to_string(), "msg-1".to_string()]
        );
    }

    #[tokio::test]
    async fn immediate_send_body_without_target_rejected() {
        let (tool, routing) = make_tool(vec![], HashMap::new());

        let result = tool.execute(json!({ "body": "hello" })).await.unwrap();

        assert!(!result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "rejected");
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    #[tokio::test]
    async fn immediate_send_rejected_when_no_external_peers() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let mut groups = HashMap::new();
        // Peer group has no external_peers — immediate send cannot determine recipient.
        groups.insert("g1".to_string(), pg("telegram", &["elisa"]));
        let (tool, routing) = make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({ "target": "telegram.default", "body": "hi" }))
            .await
            .unwrap();

        assert!(!result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "rejected");
        assert!(
            out["reason"]
                .as_str()
                .unwrap()
                .contains("no external_peers")
        );
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    #[tokio::test]
    async fn immediate_send_voice_override() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let sent = Arc::clone(&ch.sent);
        let mut groups = HashMap::new();
        groups.insert(
            "g1".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, _routing) =
            make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({
                "target": "telegram.default",
                "modality": "voice",
                "body": "voice fanout"
            }))
            .await
            .unwrap();

        assert!(result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["resolved_modality"], "voice");
        assert!(sent.read()[0].force_voice);
    }

    #[tokio::test]
    async fn unauthorized_target_rejected() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let (tool, _routing) = make_tool(
            vec![("telegram.default", ch as Arc<dyn Channel>)],
            HashMap::new(),
        );

        let result = tool
            .execute(json!({ "target": "telegram.default", "body": "hi" }))
            .await
            .unwrap();

        assert!(!result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "rejected");
        assert!(
            out["reason"]
                .as_str()
                .unwrap()
                .contains("not within any peer group")
        );
    }

    #[tokio::test]
    async fn peer_group_name_as_target_immediate() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let sent = Arc::clone(&ch.sent);
        let mut groups = HashMap::new();
        groups.insert(
            "amaury_tg".to_string(),
            pg_voice_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, _routing) =
            make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({ "target": "amaury_tg", "body": "hi" }))
            .await
            .unwrap();

        assert!(result.success);
        assert_eq!(sent.read().len(), 1);
        assert_eq!(sent.read()[0].recipient, "@amaury");
        // inherits voice modality from peer group
        assert!(sent.read()[0].force_voice);
    }

    #[tokio::test]
    async fn bare_type_target_resolves_to_default_alias() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let sent = Arc::clone(&ch.sent);
        let mut groups = HashMap::new();
        groups.insert(
            "g1".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, _routing) =
            make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({ "target": "telegram", "body": "hi" }))
            .await
            .unwrap();

        assert!(result.success);
        assert_eq!(sent.read().len(), 1);
        assert_eq!(sent.read()[0].recipient, "@amaury");
    }

    #[tokio::test]
    async fn ambiguous_channel_alias_rejected() {
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let sent = Arc::clone(&ch.sent);
        let mut groups = HashMap::new();
        // Two peer groups cover the same channel with different recipients —
        // a channel-alias target cannot decide which recipient to use.
        groups.insert(
            "g1".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        groups.insert(
            "g2".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@other"]),
        );
        let (tool, routing) = make_tool(vec![("telegram.default", ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({ "target": "telegram.default", "body": "hi" }))
            .await
            .unwrap();

        assert!(!result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "rejected");
        assert!(
            out["reason"]
                .as_str()
                .unwrap()
                .contains("multiple peer groups")
        );
        // nothing was sent and no routing entry leaked
        assert!(sent.read().is_empty());
        assert!(routing.lock().unwrap().routes.is_empty());

        // A peer-group name still resolves unambiguously.
        let result = tool
            .execute(json!({ "target": "g1", "body": "hi" }))
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(sent.read()[0].recipient, "@amaury");
    }

    #[tokio::test]
    async fn peer_group_name_bare_channel_resolves_to_default_alias() {
        // Peer group names a bare channel type while TWO aliases of that type
        // are registered. Resolution must be deterministic (`telegram.default`),
        // never an arbitrary HashMap pick that could deliver via the wrong
        // channel account while still reporting success.
        let default_ch = Arc::new(StubChannel::new("telegram.default"));
        let main_ch = Arc::new(StubChannel::new("telegram.main"));
        let default_sent = Arc::clone(&default_ch.sent);
        let main_sent = Arc::clone(&main_ch.sent);
        let mut groups = HashMap::new();
        groups.insert(
            "amaury_tg".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, _routing) = make_tool(
            vec![
                ("telegram.default", default_ch as Arc<dyn Channel>),
                ("telegram.main", main_ch as Arc<dyn Channel>),
            ],
            groups,
        );

        let result = tool
            .execute(json!({ "target": "amaury_tg", "body": "hi" }))
            .await
            .unwrap();

        assert!(result.success, "{:?}", result.error);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["target"], "telegram.default");
        assert_eq!(default_sent.read().len(), 1, "must deliver via .default");
        assert_eq!(
            main_sent.read().len(),
            0,
            "must not deliver via the non-default alias"
        );
    }

    #[tokio::test]
    async fn peer_group_name_bare_channel_without_default_rejected() {
        // Bare peer-group channel but no `.default` alias is registered: fail
        // closed rather than fall back to whichever alias happens to exist.
        let main_ch = Arc::new(StubChannel::new("telegram.main"));
        let main_sent = Arc::clone(&main_ch.sent);
        let mut groups = HashMap::new();
        groups.insert(
            "amaury_tg".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@amaury"]),
        );
        let (tool, routing) =
            make_tool(vec![("telegram.main", main_ch as Arc<dyn Channel>)], groups);

        let result = tool
            .execute(json!({ "target": "amaury_tg", "body": "hi" }))
            .await
            .unwrap();

        assert!(!result.success);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["status"], "rejected");
        assert!(
            out["reason"]
                .as_str()
                .unwrap()
                .contains("no matching channel is registered")
        );
        assert!(main_sent.read().is_empty());
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    // ── Concurrency isolation ─────────────────────────────────────────────────

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_turns_do_not_share_routing_state() {
        let mut groups = HashMap::new();
        groups.insert(
            "tg".to_string(),
            pg_with_peers("telegram", &["elisa"], &["@a"]),
        );
        groups.insert(
            "mail".to_string(),
            pg_with_peers("email", &["elisa"], &["@b"]),
        );
        let map: PerToolChannelHandle = Arc::new(parking_lot::RwLock::new(HashMap::new()));
        map.write().insert(
            "telegram.default".to_string(),
            Arc::new(StubChannel::new("telegram.default")) as Arc<dyn Channel>,
        );
        map.write().insert(
            "email.default".to_string(),
            Arc::new(StubChannel::new("email.default")) as Arc<dyn Channel>,
        );
        let groups = Arc::new(groups);
        let tool = Arc::new(SendViaTool::new(
            Arc::new(SecurityPolicy::default()),
            map,
            Arc::new(move || (*groups).clone()),
        ));

        // Each turn: scope a fresh handle, queue a route, hold the scope across an
        // await so the two turns genuinely overlap, then read back only our handle.
        async fn run_turn(tool: Arc<SendViaTool>, target: &str) -> Vec<TurnRoutingEntry> {
            let handle: TurnRoutingHandle = Arc::new(Mutex::new(TurnRouting::default()));
            let target = target.to_string();
            TURN_ROUTING
                .scope(Some(Arc::clone(&handle)), async move {
                    let _ = tool.execute(json!({ "target": target })).await.unwrap();
                    tokio::task::yield_now().await;
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                })
                .await;
            handle.lock().unwrap().routes.clone()
        }

        let (tg, mail) = tokio::join!(
            run_turn(Arc::clone(&tool), "telegram.default"),
            run_turn(Arc::clone(&tool), "email.default"),
        );

        assert_eq!(
            tg.len(),
            1,
            "telegram turn should see exactly its own route"
        );
        assert_eq!(tg[0].channel.as_deref(), Some("telegram.default"));
        assert_eq!(tg[0].recipient.as_deref(), Some("@a"));

        assert_eq!(mail.len(), 1, "email turn should see exactly its own route");
        assert_eq!(mail[0].channel.as_deref(), Some("email.default"));
        assert_eq!(mail[0].recipient.as_deref(), Some("@b"));
    }

    // ── Live config authority ─────────────────────────────────────────────────

    #[tokio::test]
    async fn peer_group_authority_is_resolved_live_on_reload() {
        // The same long-lived SendViaTool must reflect a config reload (peer
        // group recipient + output_modality) without being rebuilt — it resolves
        // its authority from the live source each call rather than a snapshot.
        let ch = Arc::new(StubChannel::new("telegram.default"));
        let map: PerToolChannelHandle = Arc::new(parking_lot::RwLock::new(HashMap::new()));
        map.write()
            .insert("telegram.default".to_string(), ch as Arc<dyn Channel>);

        // Mutable peer-group source standing in for the live config.
        let live: Arc<parking_lot::RwLock<HashMap<String, PeerGroupConfig>>> =
            Arc::new(parking_lot::RwLock::new(HashMap::new()));
        live.write()
            .insert("g1".into(), pg_with_peers("telegram", &["elisa"], &["@a"]));

        let resolver: AgentPeerGroupResolver = {
            let live = Arc::clone(&live);
            Arc::new(move || live.read().clone())
        };
        let tool = SendViaTool::new(Arc::new(SecurityPolicy::default()), map, resolver);

        async fn route(tool: &SendViaTool, target: &str) -> TurnRoutingEntry {
            let handle: TurnRoutingHandle = Arc::new(Mutex::new(TurnRouting::default()));
            let result = TURN_ROUTING
                .scope(
                    Some(Arc::clone(&handle)),
                    tool.execute(json!({ "target": target })),
                )
                .await
                .unwrap();
            assert!(result.success, "{:?}", result.error);
            handle.lock().unwrap().routes[0].clone()
        }

        let before = route(&tool, "g1").await;
        assert_eq!(before.recipient.as_deref(), Some("@a"));

        // Reload: same group name, new recipient and a voice modality.
        live.write().insert(
            "g1".into(),
            pg_voice_with_peers("telegram", &["elisa"], &["@b"]),
        );

        let after = route(&tool, "g1").await;
        assert_eq!(
            after.recipient.as_deref(),
            Some("@b"),
            "reloaded external_peers must take effect without rebuilding the tool"
        );
        assert!(
            matches!(after.modality, OutputModality::Voice),
            "reloaded output_modality must take effect live"
        );
    }

    const BOT: &str = "111111111111111111";
    const OPERATOR: &str = "222222222222222222";
    const THREAD: &str = "333333333333333333";

    /// A peer group on `chat.main`, a channel that declares peer routes, with
    /// `peers`, routing each `(peer, destination, mention)`.
    fn routed_pg(peers: &[&str], routes: &[(&str, &str, bool)]) -> PeerGroupConfig {
        let mut group = pg_with_peers("chat.main", &["elisa"], peers);
        group.routes = routes
            .iter()
            .map(|(peer, destination, mention)| {
                (
                    (*peer).to_string(),
                    zeroclaw_config::multi_agent::PeerRouteConfig {
                        destination: (*destination).to_string(),
                        mention: *mention,
                    },
                )
            })
            .collect();
        group
    }

    fn routed_tool(
        groups: Vec<(&str, PeerGroupConfig)>,
    ) -> (
        TestTool,
        TurnRoutingHandle,
        Arc<parking_lot::RwLock<Vec<SendMessage>>>,
    ) {
        let ch = Arc::new(StubChannel::with_peer_routes("chat.main"));
        let sent = Arc::clone(&ch.sent);
        let groups = groups
            .into_iter()
            .map(|(name, group)| (name.to_string(), group))
            .collect();
        let (tool, routing) = make_tool(vec![("chat.main", ch as Arc<dyn Channel>)], groups);
        (tool, routing, sent)
    }

    #[tokio::test]
    async fn routed_send_uses_the_one_routed_peer_regardless_of_peer_order() {
        for peers in [[OPERATOR, BOT], [BOT, OPERATOR]] {
            let (tool, _, sent) =
                routed_tool(vec![("bots", routed_pg(&peers, &[(BOT, THREAD, false)]))]);
            let result = tool
                .execute(json!({"target": "bots", "body": "hello"}))
                .await
                .unwrap();
            assert!(result.success, "{peers:?}: {}", result.output);
            let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
            assert_eq!(
                out["destination"], THREAD,
                "the result names the destination"
            );
            let sent = sent.read();
            assert_eq!(sent.len(), 1);
            assert_eq!(
                sent[0].recipient, THREAD,
                "{peers:?}: posts to the route, not a peer"
            );
            assert_eq!(sent[0].content, "hello");
            assert_eq!(
                sent[0].allowed_mentions,
                Some(Vec::new()),
                "a routed message without `mention` pings nobody"
            );
        }
    }

    #[tokio::test]
    async fn routed_send_mentions_only_the_routed_peer() {
        let (tool, _, sent) =
            routed_tool(vec![("bots", routed_pg(&[BOT], &[(BOT, THREAD, true)]))]);
        let result = tool
            .execute(json!({"target": "chat.main", "body": "hi @everyone and <@999>"}))
            .await
            .unwrap();
        assert!(result.success, "{}", result.output);
        let sent = sent.read();
        assert_eq!(
            sent[0].content, "hi @everyone and <@999>",
            "the channel renders the mention, not send_via"
        );
        assert_eq!(
            sent[0].routed_peer,
            Some(RoutedPeer {
                peer: BOT.to_string(),
                mention: true
            })
        );
        assert_eq!(sent[0].allowed_mentions, Some(vec![BOT.to_string()]));
    }

    #[tokio::test]
    async fn routed_send_without_a_single_routed_peer_fails_closed() {
        for (name, group) in [
            ("unrouted", routed_pg(&[BOT, OPERATOR], &[])),
            (
                "several",
                routed_pg(
                    &[BOT, OPERATOR],
                    &[(BOT, THREAD, false), (OPERATOR, THREAD, false)],
                ),
            ),
        ] {
            let (tool, routing, sent) = routed_tool(vec![(name, group)]);
            for args in [
                json!({"target": name, "body": "hello"}),
                json!({"target": name}),
            ] {
                let result = tool.execute(args).await.unwrap();
                assert!(!result.success, "{name}: {}", result.output);
                let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
                assert_eq!(out["status"], "rejected");
                assert!(out["reason"].as_str().unwrap().contains(name), "{out}");
            }
            assert!(sent.read().is_empty(), "{name}: nothing may be sent");
            assert!(
                routing.lock().unwrap().routes.is_empty(),
                "{name}: no route may be queued"
            );
        }
    }

    #[tokio::test]
    async fn routed_send_excludes_a_peer_another_of_the_agents_groups_ignores() {
        // The routed peer is ignored by another of the agent's groups on the
        // channel, so the group has no eligible routed peer.
        let mut deny = routed_pg(&[], &[]);
        deny.ignore = vec![PeerUsername::new(BOT)];
        let (tool, _, sent) = routed_tool(vec![
            ("bots", routed_pg(&[BOT], &[(BOT, THREAD, false)])),
            ("deny", deny),
        ]);
        let result = tool
            .execute(json!({"target": "bots", "body": "hello"}))
            .await
            .unwrap();
        assert!(!result.success, "{}", result.output);
        assert!(sent.read().is_empty());
    }

    #[tokio::test]
    async fn routed_agent_only_group_keeps_the_no_external_peers_rejection() {
        let (tool, routing, sent) = routed_tool(vec![("agents", routed_pg(&[], &[]))]);
        for args in [
            json!({"target": "agents", "body": "hello"}),
            json!({"target": "agents"}),
        ] {
            let result = tool.execute(args.clone()).await.unwrap();
            assert!(!result.success, "{args}: {}", result.output);
            let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
            let reason = out["reason"].as_str().unwrap();
            assert!(
                reason.contains("no external_peers configured"),
                "{args}: {reason}"
            );
        }
        assert!(sent.read().is_empty());
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    #[tokio::test]
    async fn routed_send_rejects_conflicting_routes_across_the_agents_groups() {
        let mut typed = routed_pg(&[BOT], &[(BOT, "444444444444444444", false)]);
        typed.channel = "chat".into();
        let (tool, _, sent) = routed_tool(vec![
            ("bots", routed_pg(&[BOT], &[(BOT, THREAD, false)])),
            ("typed", typed),
        ]);
        let result = tool
            .execute(json!({"target": "bots", "body": "hello"}))
            .await
            .unwrap();
        assert!(!result.success, "{}", result.output);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        let reason = out["reason"].as_str().unwrap();
        assert!(reason.contains("bots, typed"), "{reason}");
        assert!(sent.read().is_empty());
    }

    #[tokio::test]
    async fn routing_instruction_carries_the_route() {
        let (tool, routing, _) = routed_tool(vec![(
            "bots",
            routed_pg(&[OPERATOR, BOT], &[(BOT, THREAD, true)]),
        )]);
        let result = tool.execute(json!({"target": "bots"})).await.unwrap();
        assert!(result.success, "{}", result.output);
        let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(out["destination"], THREAD);
        let entry = routing.lock().unwrap().routes[0].clone();
        assert_eq!(entry.recipient.as_deref(), Some(THREAD));
        assert_eq!(
            entry.routed_peer(),
            Some(RoutedPeer {
                peer: BOT.to_string(),
                mention: true
            })
        );
    }

    #[test]
    fn unrouted_entries_leave_content_and_mentions_alone() {
        let entry = TurnRoutingEntry {
            channel: Some("telegram.default".to_string()),
            modality: OutputModality::Text,
            recipient: Some("@amaury".to_string()),
            peer_route: None,
        };
        assert_eq!(entry.routed_peer(), None);
    }

    #[tokio::test]
    async fn a_route_on_a_channel_without_peer_routes_is_refused() {
        let ch = Arc::new(StubChannel::new("plain.main"));
        let sent = Arc::clone(&ch.sent);
        let mut group = routed_pg(&[BOT], &[(BOT, THREAD, false)]);
        group.channel = "plain.main".into();
        let (tool, routing) = make_tool(
            vec![("plain.main", ch as Arc<dyn Channel>)],
            [("bots".to_string(), group)].into_iter().collect(),
        );
        for args in [
            json!({"target": "bots", "body": "hello"}),
            json!({"target": "bots"}),
        ] {
            let result = tool.execute(args).await.unwrap();
            assert!(!result.success, "{}", result.output);
            let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
            let reason = out["reason"].as_str().unwrap();
            assert!(
                reason.contains("bots") && reason.contains("plain.main"),
                "{reason}"
            );
        }
        assert!(sent.read().is_empty(), "a route is never silently ignored");
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    #[tokio::test]
    async fn a_route_in_a_sibling_group_on_a_channel_without_peer_routes_is_refused() {
        let ch = Arc::new(StubChannel::new("plain.main"));
        let sent = Arc::clone(&ch.sent);
        let mut dotted = routed_pg(&[BOT], &[]);
        dotted.channel = "plain.main".into();
        let mut typed = routed_pg(&[BOT], &[(BOT, THREAD, false)]);
        typed.channel = "plain".into();
        let (tool, routing) = make_tool(
            vec![("plain.main", ch as Arc<dyn Channel>)],
            [("dotted".to_string(), dotted), ("typed".to_string(), typed)]
                .into_iter()
                .collect(),
        );
        for args in [
            json!({"target": "dotted", "body": "hello"}),
            json!({"target": "dotted"}),
        ] {
            let result = tool.execute(args).await.unwrap();
            assert!(!result.success, "{}", result.output);
            let out: serde_json::Value = serde_json::from_str(&result.output).unwrap();
            let reason = out["reason"].as_str().unwrap();
            assert!(
                reason.contains("[peer_groups.typed.routes]") && !reason.contains("'dotted'"),
                "the refusal names the group that sets the route: {reason}"
            );
        }
        assert!(sent.read().is_empty(), "a route is never silently ignored");
        assert!(routing.lock().unwrap().routes.is_empty());
    }

    #[test]
    fn a_routed_peer_keeps_the_route_key_as_written() {
        let route = ResolvedPeerRoute {
            peer: " @alice:example.org ".to_string(),
            destination: THREAD.to_string(),
            mention: false,
        };
        assert_eq!(
            routed_peer(&route),
            RoutedPeer {
                peer: "@alice:example.org".to_string(),
                mention: false
            },
            "the channel, not send_via, applies its own ID format"
        );
    }

    #[tokio::test]
    async fn a_channel_without_peer_routes_keeps_the_first_external_peer() {
        let ch = Arc::new(StubChannel::new("plain.main"));
        let sent = Arc::clone(&ch.sent);
        let mut group = routed_pg(&[OPERATOR, BOT], &[]);
        group.channel = "plain.main".into();
        let (tool, _) = make_tool(
            vec![("plain.main", ch as Arc<dyn Channel>)],
            [("bots".to_string(), group)].into_iter().collect(),
        );
        let result = tool
            .execute(json!({"target": "bots", "body": "hello"}))
            .await
            .unwrap();
        assert!(result.success, "{}", result.output);
        let sent = sent.read();
        assert_eq!(sent[0].recipient, OPERATOR);
        assert_eq!(sent[0].routed_peer, None);
        assert_eq!(sent[0].allowed_mentions, None);
    }
}

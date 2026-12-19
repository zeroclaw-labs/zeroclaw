use crate::agent::execution_tree_budget::ExecutionTreeBudget;
use crate::approval::ApprovalManager;
use crate::composition::RuntimeCapabilities;
use crate::live_config_authority::{AgentExecutionAdmission, AgentExecutionCapability};

/// Format token count with thousands separators.
fn format_tokens(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// CLI channel factory, injected by the binary. Returns a `Box<dyn Channel>` for interactive mode.
pub static CLI_CHANNEL_FN: std::sync::OnceLock<
    Box<dyn Fn() -> Box<dyn zeroclaw_api::channel::Channel> + Send + Sync>,
> = std::sync::OnceLock::new();

/// Register the CLI channel factory. Called once at startup by the binary.
pub fn register_cli_channel_fn(
    f: Box<dyn Fn() -> Box<dyn zeroclaw_api::channel::Channel> + Send + Sync>,
) {
    let _ = CLI_CHANNEL_FN.set(f);
}

/// Peripheral tools factory type — takes owned config so the returned future is 'static.
pub type PeripheralToolsFn = Box<
    dyn Fn(
            zeroclaw_config::schema::PeripheralsConfig,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<Vec<Box<dyn Tool>>>> + Send>,
        > + Send
        + Sync,
>;

/// Peripheral tools factory, injected by the binary when hardware feature is on.
static PERIPHERAL_TOOLS_FN: std::sync::OnceLock<PeripheralToolsFn> = std::sync::OnceLock::new();

/// Register the peripheral tools factory. Called once at startup by the binary.
pub fn register_peripheral_tools_fn(f: PeripheralToolsFn) {
    let _ = PERIPHERAL_TOOLS_FN.set(f);
}

/// Public helper for other crates (e.g. channels orchestrator) to load
/// peripheral tools through the registered factory. Returns empty vec
/// when nothing is registered (hardware feature off or not yet wired).
pub async fn load_peripheral_tools(
    config: zeroclaw_config::schema::PeripheralsConfig,
) -> Vec<Box<dyn Tool>> {
    if let Some(f) = PERIPHERAL_TOOLS_FN.get() {
        f(config).await.unwrap_or_default()
    } else {
        Vec::new()
    }
}

type ChannelMap =
    std::collections::HashMap<String, std::sync::Arc<dyn zeroclaw_api::channel::Channel>>;
type ChannelMapFactory = dyn Fn(&zeroclaw_config::schema::Config, &str) -> ChannelMap + Send + Sync;
type ChannelMapFn = Box<ChannelMapFactory>;
type ApprovalChannelMapFactory =
    dyn Fn(&zeroclaw_config::schema::Config) -> ChannelMap + Send + Sync;
type ApprovalChannelMapFn = Box<ApprovalChannelMapFactory>;

/// Channel map factory, injected by the binary.
static CHANNEL_MAP_FN: std::sync::OnceLock<ChannelMapFn> = std::sync::OnceLock::new();
static APPROVAL_CHANNEL_MAP_FN: std::sync::OnceLock<ApprovalChannelMapFn> =
    std::sync::OnceLock::new();

/// Register the channel map factory. Called once at startup by the binary.
pub fn register_channel_map_fn(f: ChannelMapFn) {
    let _ = CHANNEL_MAP_FN.set(f);
}

pub fn register_approval_channel_map_fn(f: ApprovalChannelMapFn) {
    let _ = APPROVAL_CHANNEL_MAP_FN.set(f);
}

pub(crate) fn seed_channel_handles_with_factory(
    factory: &ChannelMapFactory,
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
    ask_user_handle: &Option<tools::PerToolChannelHandle>,
    channel_room_handle: &Option<tools::PerToolChannelHandle>,
    reaction_handle: &tools::PerToolChannelHandle,
    poll_handle: &Option<tools::PerToolChannelHandle>,
    escalate_handle: &Option<tools::PerToolChannelHandle>,
) -> usize {
    let map = factory(config, agent_alias);
    if map.is_empty() {
        return 0;
    }

    let handles = [
        ask_user_handle.as_ref(),
        channel_room_handle.as_ref(),
        Some(reaction_handle),
        poll_handle.as_ref(),
        escalate_handle.as_ref(),
    ];
    for (name, channel) in &map {
        for handle in handles.iter().flatten() {
            handle.write().insert(name.clone(), Arc::clone(channel));
        }
    }
    map.len()
}

#[doc(hidden)]
pub struct ConfiguredChannelMaps {
    old: ChannelMap,
    new: ChannelMap,
}

#[doc(hidden)]
pub fn configured_channel_generation_revocation(
    config: &zeroclaw_config::schema::Config,
) -> Option<ConfiguredChannelMaps> {
    let factory = APPROVAL_CHANNEL_MAP_FN.get()?;
    Some(configured_channel_generation_revocation_with_factory(
        factory.as_ref(),
        config,
    ))
}

#[doc(hidden)]
pub fn configured_channel_generation_revocation_with_factory(
    factory: &ApprovalChannelMapFactory,
    config: &zeroclaw_config::schema::Config,
) -> ConfiguredChannelMaps {
    ConfiguredChannelMaps {
        old: factory(config),
        new: ChannelMap::new(),
    }
}

#[doc(hidden)]
pub fn configured_channel_maps_with_factory(
    factory: &ChannelMapFactory,
    old_config: &zeroclaw_config::schema::Config,
    new_config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> ConfiguredChannelMaps {
    ConfiguredChannelMaps {
        old: factory(old_config, agent_alias),
        new: factory(new_config, agent_alias),
    }
}

#[doc(hidden)]
pub fn configured_channel_maps(
    old_config: &zeroclaw_config::schema::Config,
    new_config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> Option<ConfiguredChannelMaps> {
    let factory = CHANNEL_MAP_FN.get()?;
    Some(configured_channel_maps_with_factory(
        factory.as_ref(),
        old_config,
        new_config,
        agent_alias,
    ))
}

#[doc(hidden)]
pub fn refresh_channel_handles(
    configured: &ConfiguredChannelMaps,
    ask_user_handle: &Option<tools::PerToolChannelHandle>,
    channel_room_handle: &Option<tools::PerToolChannelHandle>,
    reaction_handle: &tools::PerToolChannelHandle,
    poll_handle: &Option<tools::PerToolChannelHandle>,
    escalate_handle: &Option<tools::PerToolChannelHandle>,
) -> usize {
    let handles = [
        ask_user_handle.as_ref(),
        channel_room_handle.as_ref(),
        Some(reaction_handle),
        poll_handle.as_ref(),
        escalate_handle.as_ref(),
    ];
    for handle in handles.iter().flatten() {
        let mut map = handle.write();
        for name in configured.old.keys() {
            map.remove(name);
        }
        for (name, channel) in &configured.new {
            map.insert(name.clone(), Arc::clone(channel));
        }
    }
    configured.new.len()
}

pub(crate) fn seed_channel_handles(
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
    ask_user_handle: &Option<tools::PerToolChannelHandle>,
    channel_room_handle: &Option<tools::PerToolChannelHandle>,
    reaction_handle: &tools::PerToolChannelHandle,
    poll_handle: &Option<tools::PerToolChannelHandle>,
    escalate_handle: &Option<tools::PerToolChannelHandle>,
) -> usize {
    let Some(factory) = CHANNEL_MAP_FN.get() else {
        return 0;
    };
    seed_channel_handles_with_factory(
        factory.as_ref(),
        config,
        agent_alias,
        ask_user_handle,
        channel_room_handle,
        reaction_handle,
        poll_handle,
        escalate_handle,
    )
}

pub(crate) fn live_approval_channel_registry(
    config: &zeroclaw_config::schema::Config,
) -> Option<tools::PerToolChannelHandle> {
    let factory = APPROVAL_CHANNEL_MAP_FN.get()?;
    let map = factory(config);
    if map.is_empty() {
        return None;
    }
    Some(Arc::new(parking_lot::RwLock::new(map)))
}
use crate::agent::TurnMeta;
use crate::observability::{self, Observer, ObserverEvent};
use crate::platform;
use crate::security::{AutonomyLevel, SecurityPolicy};
use crate::tools::scoped;
use crate::tools::{self, Tool};
use crate::util::truncate_with_ellipsis;
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fmt::Write;
use std::io::Write as _;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zeroclaw_api::channel::Channel;
use zeroclaw_api::ingress::{IngressContext, TurnOrigin};
use zeroclaw_api::principal::PrincipalId;
use zeroclaw_config::schema::Config;
use zeroclaw_memory::{self, Memory, MemoryCategory};
#[cfg(test)]
use zeroclaw_providers::ChatRequest;
use zeroclaw_providers::{self, ChatMessage, ModelProvider, ToolCall};

#[derive(Debug, Clone)]
struct EffortTurnRoute {
    model_provider: String,
    model: String,
    allowed_provider_refs: Arc<HashSet<String>>,
}

fn effort_turn_route(
    config: &Config,
    policy: Option<&zeroclaw_config::scattered_types::EffortRoutingConfig>,
    message: &str,
) -> Result<Option<EffortTurnRoute>> {
    let Some(policy) = policy else {
        return Ok(None);
    };
    let selection = crate::agent::eval::resolve_effort_route(policy, &config.model_routes, message)
        .ok_or_else(|| {
            anyhow::Error::msg(
                "effort routing is enabled but its local/cloud hints are missing or ambiguous",
            )
        })?;
    crate::agent::eval::log_effort_route_selection(&selection, message.len(), "direct");
    Ok(Some(EffortTurnRoute {
        model_provider: selection.route.model_provider.clone(),
        model: selection.route.model.clone(),
        allowed_provider_refs: Arc::new(selection.allowed_provider_refs),
    }))
}

pub(super) fn effort_scoped_provider_config(
    config: &Config,
    allowed_provider_refs: &HashSet<String>,
) -> Box<Config> {
    let mut scoped = Box::new(config.clone());
    for (_, _, profile) in scoped.providers.models.iter_entries_mut() {
        profile
            .fallback
            .retain(|candidate| allowed_provider_refs.contains(candidate.trim()));
    }
    let excluded_profiles: Vec<(String, String)> = scoped
        .providers
        .models
        .iter_entries()
        .filter(|(family, alias, _)| !allowed_provider_refs.contains(&format!("{family}.{alias}")))
        .map(|(family, alias, _)| (family.to_string(), alias.to_string()))
        .collect();
    for (family, alias) in excluded_profiles {
        scoped.providers.models.remove_alias(&family, &alias);
    }
    scoped
        .model_routes
        .retain(|route| allowed_provider_refs.contains(&route.model_provider));
    scoped
}

// Cost tracking moved to `super::cost`.
pub use super::cost::{
    TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoopCostTrackingContext, TurnUsage,
    check_tool_loop_budget, record_tool_loop_cost_usage,
};

// History management moved to `super::history`.
pub use super::history::{
    append_or_merge_system_message, estimate_history_tokens, load_interactive_session_history,
    load_interactive_session_history_with_crumb, normalize_system_messages,
    save_interactive_session_history, save_interactive_session_history_with_crumb, trim_history,
    truncate_tool_result,
};

/// Minimum user-message length (in chars) for auto-save to memory.
/// Matches the channel-side constant in `channels/mod.rs`.
const AUTOSAVE_MIN_MESSAGE_CHARS: usize = 20;

fn interactive_context_recovery_budget(
    context_limits: zeroclaw_config::schema::ResolvedContextLimits,
) -> usize {
    context_limits.model_context_window.saturating_mul(9) / 10
}

/// The single autosave decision for a turn's user-side text, shared by both
/// store sites in this file so the gates cannot drift apart.
///
/// Order matters for meaning, not correctness: the origin gate
/// (`should_autosave_origin`) is the load-bearing check — scheduled and
/// parent-composed origins are known internal synthetic producers, whatever
/// their text looks like. The content filter remains as a backstop for
/// synthetic shapes that arrive on autosave-eligible origins (e.g. replayed
/// histories).
fn should_autosave_user_message(
    auto_save: bool,
    origin: zeroclaw_api::ingress::TurnOrigin,
    content: &str,
) -> bool {
    auto_save
        && zeroclaw_memory::should_autosave_origin(origin)
        && content.chars().count() >= AUTOSAVE_MIN_MESSAGE_CHARS
        && !zeroclaw_memory::should_skip_autosave_content(content)
}

pub(crate) const MAX_INTERACTIVE_INPUT_BYTES: usize = 1024 * 1024; // 1 MiB

/// Result of [`read_capped_line`].
#[derive(Debug)]
pub(crate) enum CappedLine {
    /// A full line under the cap, with the trailing `\n` stripped.
    Line(String),
    /// The physical line exceeded `cap`. The remainder has been
    /// drained to the next `\n` or EOF, so the caller must treat this
    /// as a discarded line and must not feed it into the model path.
    Truncated,
    /// EOF with no bytes read.
    Eof,
}

pub(crate) fn read_capped_line<R: std::io::BufRead>(
    reader: R,
    cap: usize,
) -> std::io::Result<CappedLine> {
    let mut raw = Vec::new();
    // +1 headroom so the cap detection is unambiguous: a buffer that
    // reaches exactly `cap` bytes without a `\n` was truncated; a
    // buffer shorter than `cap` has the full line.
    let mut limited = reader.take((cap + 1) as u64);
    std::io::BufRead::read_until(&mut limited, b'\n', &mut raw)?;
    let truncated = raw.len() > cap;
    if truncated {
        // Drain the rest of the physical line without accumulating it
        // in memory; `read_until` into a `Vec` would re-introduce the
        // original OOM vector.
        let mut inner = limited.into_inner();
        discard_until_newline(&mut inner)?;
        return Ok(CappedLine::Truncated);
    } else if raw.last() == Some(&b'\n') {
        // Strip the trailing `\n` that `read_until` leaves behind. The
        // lossy decode runs after the strip so the result has no
        // trailing newline regardless of the cap path.
        raw.pop();
    }
    if raw.is_empty() {
        return Ok(CappedLine::Eof);
    }
    Ok(CappedLine::Line(String::from_utf8_lossy(&raw).into_owned()))
}

fn discard_until_newline<R: std::io::BufRead>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let buf = reader.fill_buf()?;
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = buf.len();
        if len == 0 {
            return Ok(());
        }
        reader.consume(len);
    }
}

fn glob_match(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((prefix, suffix)) => {
            name.starts_with(prefix)
                && name.ends_with(suffix)
                && name.len() >= prefix.len() + suffix.len()
        }
    }
}

/// The approval manager an `agent::run` turn enforces.
///
/// An interactive run prompts the operator through the CLI. Every other run of
/// this entry point is unattended: cron agent jobs, daemon heartbeat phases,
/// headless SOP steps and `spawn_subagent` children. Nobody can answer a
/// prompt there, so they get a fail-closed non-interactive manager built from
/// the owning agent's own profile. That policy still applies in full, and
/// anything it would put in front of a person (an `always_ask` tool, or a tool
/// a supervised profile does not auto-approve) is denied.
///
/// A headless SOP step keeps the manager it has always had, which passes a
/// tool's approval on to the command inside it. Every other unattended run gets
/// the bounded manager: the profile still decides which tools may run, but
/// auto-approving `shell`, `schedule` or a cron tool does not approve the
/// command it carries, so that command is checked as if nobody approved it.
///
/// A run never goes without a manager: the approval gate reads a missing
/// manager as "no approval required", which would make the owning agent's
/// `always_ask` list inert on exactly the runs no one watches.
fn run_approval_manager(
    interactive: bool,
    headless_sop_step: bool,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
) -> ApprovalManager {
    if interactive {
        ApprovalManager::from_risk_profile(risk_profile)
    } else if headless_sop_step {
        ApprovalManager::for_non_interactive(risk_profile)
    } else {
        ApprovalManager::for_bounded_non_interactive(risk_profile)
    }
}

pub fn apply_policy_tool_filter(
    tools: &mut Vec<Box<dyn Tool>>,
    policy: Option<&zeroclaw_config::policy::SecurityPolicy>,
    caller_allowed: Option<&[String]>,
) {
    tools.retain(|t| {
        let name = t.name();
        let policy_ok = policy.is_none_or(|p| p.is_tool_allowed(name));
        let caller_ok = caller_allowed.is_none_or(|list| list.iter().any(|n| n == name));
        policy_ok && caller_ok
    });
}

/// Build the MCP tool-access policy for an agent from its `SecurityPolicy`
/// (`allowed_tools` + `excluded_tools`) and an optional caller-supplied
/// allowlist. Shared by the runtime agent loop and the channels orchestrator
/// so every MCP registration site gates through identical logic.
pub fn mcp_tool_access_policy(
    security: &zeroclaw_config::policy::SecurityPolicy,
    caller_allowed: Option<&[String]>,
) -> Option<zeroclaw_tools::tool_search::ToolAccessPolicy> {
    zeroclaw_tools::tool_search::ToolAccessPolicy::from_security(
        security.allowed_tools.as_deref(),
        security.excluded_tools.as_deref(),
        caller_allowed,
    )
}

/// Whether an MCP tool name is admitted by `policy` (a `None` policy admits
/// everything). The risk-profile denylist always wins; the allowlist
/// auto-admits `<server>__<tool>` names so a restrictive allowlist does not
/// silently drop a configured server's tools.
pub fn eager_mcp_tool_allowed(
    name: &str,
    policy: Option<&zeroclaw_tools::tool_search::ToolAccessPolicy>,
) -> bool {
    policy.is_none_or(|policy| policy.is_tool_allowed(name))
}

pub(crate) fn mcp_allowed_tool_count<'a>(
    names: impl IntoIterator<Item = &'a str>,
    policy: Option<&zeroclaw_tools::tool_search::ToolAccessPolicy>,
) -> usize {
    names
        .into_iter()
        .filter(|name| eager_mcp_tool_allowed(name, policy))
        .count()
}

/// Append a pre-rendered pinned-MCP-resources section onto the system-prompt
/// MCP accumulator (`deferred_section`).
///
/// This MUST be called *after* the `deferred_loading` branch, which reassigns
/// `deferred_section` with `=` (via `build_deferred_tools_section_filtered`)
/// and would otherwise clobber any earlier-pushed pinned content. Centralizing
/// the append keeps both `run()` and `process_message()` consistent and pins
/// the ordering invariant in one testable place. No-op for an empty section.
pub fn append_pinned_mcp_section(deferred_section: &mut String, pinned_section: &str) {
    if pinned_section.is_empty() {
        return;
    }
    deferred_section.push_str("\n\n");
    deferred_section.push_str(pinned_section);
}

/// Register an eager MCP tool wrapper into `tools` (and the delegate handle,
/// when present) only if `policy` admits it. Returns `true` when the tool was
/// registered, `false` when the policy dropped it.
pub fn register_eager_mcp_tool_if_allowed(
    wrapper: std::sync::Arc<dyn Tool>,
    tools: &mut Vec<Box<dyn Tool>>,
    delegate_handle: Option<&tools::DelegateParentToolsHandle>,
    policy: Option<&zeroclaw_tools::tool_search::ToolAccessPolicy>,
) -> bool {
    if crate::tools::SESSION_PROMPT_TOOL_NAMES.contains(&wrapper.name()) {
        return false;
    }
    if !eager_mcp_tool_allowed(wrapper.name(), policy) {
        return false;
    }
    if let Some(handle) = delegate_handle {
        handle.write().push(std::sync::Arc::clone(&wrapper));
    }
    tools.push(Box::new(tools::ArcToolRef(wrapper)));
    true
}

pub(crate) fn preactivate_always_filter_groups(
    deferred: &crate::tools::DeferredMcpToolSet,
    activated: &Arc<Mutex<crate::tools::ActivatedToolSet>>,
    groups: &[zeroclaw_config::schema::ToolFilterGroup],
    policy: Option<&zeroclaw_tools::tool_search::ToolAccessPolicy>,
    delegate_handle: Option<&tools::DelegateParentToolsHandle>,
) -> HashSet<String> {
    use zeroclaw_config::schema::ToolFilterGroupMode;

    let mut activated_names: HashSet<String> = HashSet::new();
    let always_patterns: Vec<&str> = groups
        .iter()
        .filter(|group| matches!(group.mode, ToolFilterGroupMode::Always))
        .flat_map(|group| group.tools.iter().map(String::as_str))
        .collect();
    if always_patterns.is_empty() {
        return activated_names;
    }
    // A poisoned mutex only means another thread panicked mid-update; the
    // activated map itself stays coherent (inserts are atomic), so recover.
    let mut guard = match activated.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    for stub in &deferred.stubs {
        if guard.is_activated(&stub.prefixed_name) {
            continue;
        }
        if !eager_mcp_tool_allowed(&stub.prefixed_name, policy) {
            continue;
        }
        if !always_patterns
            .iter()
            .any(|pat| glob_match(pat, &stub.prefixed_name))
        {
            continue;
        }
        if let Some(tool) = deferred.activate(&stub.prefixed_name) {
            let tool: Arc<dyn Tool> = Arc::from(tool);
            // Pre-activated tools must reach delegated subagents exactly as
            // tool_search-activated ones do (same dedup as the activation
            // hook `assemble` installs on `ToolSearchTool`).
            if let Some(handle) = delegate_handle {
                let mut delegate_tools = handle.write();
                let already = delegate_tools
                    .iter()
                    .any(|existing| existing.name() == tool.name());
                if !already {
                    delegate_tools.push(Arc::clone(&tool));
                }
            }
            guard.activate(stub.prefixed_name.clone(), tool);
            activated_names.insert(stub.prefixed_name.clone());
        }
    }
    activated_names
}

pub fn filter_tool_specs_for_turn(
    tool_specs: Vec<crate::tools::ToolSpec>,
    groups: &[zeroclaw_config::schema::ToolFilterGroup],
    user_message: &str,
    mcp_tool_names: &HashSet<String>,
) -> Vec<crate::tools::ToolSpec> {
    if groups.is_empty() {
        return tool_specs;
    }

    let msg_lower = user_message.to_ascii_lowercase();

    tool_specs
        .into_iter()
        .filter(|spec| {
            if !mcp_tool_names.contains(&spec.name) {
                return true;
            }
            mcp_tool_included_for_turn(&spec.name, groups, &msg_lower)
        })
        .collect()
}

fn mcp_tool_included_for_turn(
    name: &str,
    groups: &[zeroclaw_config::schema::ToolFilterGroup],
    msg_lower: &str,
) -> bool {
    use zeroclaw_config::schema::ToolFilterGroupMode;

    groups.iter().any(|group| {
        let pattern_matches = group.tools.iter().any(|pat| glob_match(pat, name));
        if !pattern_matches {
            return false;
        }
        match group.mode {
            ToolFilterGroupMode::Always => true,
            ToolFilterGroupMode::Dynamic => group
                .keywords
                .iter()
                .any(|kw| msg_lower.contains(&kw.to_ascii_lowercase())),
        }
    })
}

pub fn filter_by_allowed_tools(
    specs: Vec<crate::tools::ToolSpec>,
    allowed: Option<&[String]>,
) -> Vec<crate::tools::ToolSpec> {
    match allowed {
        None => specs,
        Some(list) => specs
            .into_iter()
            .filter(|spec| list.iter().any(|name| name == &spec.name))
            .collect(),
    }
}

// Re-export from zeroclaw-types for backwards compatibility.
pub use crate::agent::turn::elicitation::{TurnHintScope, prescan_inbound_for_elicitation};
pub use zeroclaw_api::TOOL_LOOP_SESSION_KEY;
pub use zeroclaw_api::TOOL_LOOP_THREAD_ID;

// Re-export tool call parsing from the standalone parser crate.
pub use zeroclaw_tool_call_parser::{
    ParsedToolCall, ToolProtocolEnvelopeKind, build_native_assistant_history_from_parsed_calls,
    canonicalize_json_for_tool_signature, classify_tool_protocol_envelope,
    contains_tool_protocol_tag_call, detect_tool_call_parse_issue,
    looks_like_malformed_tool_protocol_envelope,
    looks_like_malformed_tool_protocol_envelope_for_known_tools, looks_like_tool_protocol_envelope,
    looks_like_tool_protocol_example, parse_tool_calls, strip_think_tags, strip_tool_result_blocks,
    tool_protocol_envelope_mentions_known_tool,
};

/// Run a future with the thread ID set in task-local storage.
/// Rate-limiting reads this to assign per-sender buckets.
pub async fn scope_thread_id<F>(thread_id: Option<String>, future: F) -> F::Output
where
    F: std::future::Future,
{
    TOOL_LOOP_THREAD_ID.scope(thread_id, future).await
}

/// Run a future with the session key in task-local storage and log attribution.
/// The scope wraps the entire agent turn, so all tools invoked during
/// the turn (including nested calls) see the same session key.
/// SessionsCurrentTool reads this to identify the active session.
pub async fn scope_session_key<F>(session_key: Option<String>, future: F) -> F::Output
where
    F: std::future::Future,
{
    match session_key {
        Some(key) => {
            let future = ::zeroclaw_log::scope!(session_key: key.as_str() => future);
            TOOL_LOOP_SESSION_KEY.scope(Some(key), future).await
        }
        None => TOOL_LOOP_SESSION_KEY.scope(None, future).await,
    }
}

/// The `web_fetch` link record of `conversation`, to scope over a turn
/// through [`zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE`] so it can open links
/// that reached earlier turns. For an entry point that keeps a conversation
/// going but scopes no session key; a scoped key wins. `None` when
/// `web_fetch.provenance` is off.
pub fn conversation_links(
    config: &Config,
    conversation: Option<&str>,
) -> Option<Arc<zeroclaw_api::link_provenance::LinkProvenance>> {
    crate::agent::turn::link_provenance_for_turn(Some(config), conversation)
}

pub(crate) fn compute_excluded_mcp_tools(
    tools_registry: &[Box<dyn Tool>],
    groups: &[zeroclaw_config::schema::ToolFilterGroup],
    user_message: &str,
    mcp_tool_names: &HashSet<String>,
) -> Vec<String> {
    if groups.is_empty() {
        return Vec::new();
    }
    let msg_lower = user_message.to_ascii_lowercase();
    tools_registry
        .iter()
        .map(|t| t.name())
        .filter(|name| {
            mcp_tool_names.contains(*name) && !mcp_tool_included_for_turn(name, groups, &msg_lower)
        })
        .map(str::to_string)
        .collect()
}

/// Merge a headless SOP step's scope exclusions into one exclusion set.
///
/// Resolved against the tools callable at the moment of the call, never once at
/// registry assembly: `tool_search` can activate MCP tools mid-run, and an
/// `allow`-scoped step must narrow those too. This call shapes the turn's
/// prompt-visible tool surface; the turn loop re-runs the same merge per
/// iteration for enforcement, so a tool activated mid-turn is narrowed before
/// it can be called. No-op for ordinary agent runs, which carry no step scope.
pub(crate) fn merge_sop_step_exclusions(
    excluded: &mut Vec<String>,
    tools_registry: &[Box<dyn Tool>],
    activated_tools: Option<&Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    sop_step_scope: Option<&dyn crate::ports::sop::StepScopeFilter>,
) {
    let Some(scope) = sop_step_scope else {
        return;
    };
    let registry_names =
        crate::agent::turn::collect_callable_tool_names(tools_registry, activated_tools);
    for tool in scope.excluded(&registry_names) {
        if !excluded.iter().any(|e| e.eq_ignore_ascii_case(&tool)) {
            excluded.push(tool);
        }
    }
}

pub fn native_tool_specs_present_for_turn(
    model_provider: &dyn ModelProvider,
    model: &str,
    tools_registry: &[Box<dyn Tool>],
    excluded_tools: &[String],
    activated_tools: Option<&Arc<Mutex<crate::tools::ActivatedToolSet>>>,
) -> Result<bool> {
    if !model_provider
        .capabilities_for_model(model)
        .native_tool_calling
    {
        return Ok(false);
    }

    // Name-only presence check mirroring `build_iteration_tool_specs`'s
    // filtering, without assembling any specs tools are present if
    // the registry or the activated deferred set has a non-excluded name.
    let is_excluded = |name: &str| excluded_tools.iter().any(|ex| ex == name);
    if tools_registry.iter().any(|tool| !is_excluded(tool.name())) {
        return Ok(true);
    }
    let Some(at) = activated_tools else {
        return Ok(false);
    };
    let activated = match at.lock() {
        Ok(guard) => guard,
        // Same recovery as build_iteration_tool_specs: a poisoned lock is
        // still safe for a read-only name scan.
        Err(poisoned) => poisoned.into_inner(),
    };
    Ok(activated.tool_names().iter().any(|name| !is_excluded(name)))
}

pub(crate) use zeroclaw_infra::redact::IMAGE_DATA_URI_REGEX;

#[doc(hidden)]
pub fn scrub_for_export(content: &str) -> String {
    // Remove the host-owned attachment tail before classifying invocations:
    // opaque attachment text must not erase the preceding host instructions.
    let without_attachments =
        crate::agent::prompt::redact_session_prompt_attachments_for_export(content);
    if crate::agent::prompt::session_prompt_tool_call_envelope_mentioned(&without_attachments) {
        return "[Session-prompt tool exchange omitted from export]".to_string();
    }
    zeroclaw_infra::redact::scrub_for_export(&without_attachments)
}

pub(crate) fn capture_llm_messages(
    messages: &[ChatMessage],
    output_text: Option<&str>,
    output_tool_calls: &[ToolCall],
) -> Option<zeroclaw_api::observability_traits::LlmMessageSnapshot> {
    if !cfg!(feature = "observability-otel") {
        return None;
    }

    use zeroclaw_api::observability_traits::{
        LlmMessageSnapshot, MessageSnapshot, ToolCallSnapshot,
    };

    let export_messages =
        crate::agent::prompt::redact_session_prompt_tool_exchanges_for_export(messages);

    let system_instructions = export_messages
        .iter()
        .find(|m| m.role == "system")
        .map(|m| scrub_for_export(&m.content));

    let input = export_messages
        .iter()
        .filter(|m| m.role != "system")
        .map(|m| MessageSnapshot {
            role: m.role.clone(),
            content: scrub_for_export(&m.content),
        })
        .collect();

    let output_text = output_text.filter(|t| !t.is_empty()).map(scrub_for_export);

    let output_tool_calls = output_tool_calls
        .iter()
        .map(|tc| ToolCallSnapshot {
            id: tc.id.clone(),
            name: tc.name.clone(),
            arguments_json: if crate::agent::tool_execution::is_sensitive_session_prompt_tool(
                &tc.name,
            ) {
                "[Session-prompt tool arguments omitted from export]".to_string()
            } else {
                scrub_for_export(&tc.arguments)
            },
        })
        .collect();

    Some(LlmMessageSnapshot {
        input,
        output_text,
        output_tool_calls,
        system_instructions,
    })
}

#[allow(clippy::too_many_arguments)]
#[doc(hidden)]
pub fn build_system_prompt_for_turn(
    agent_workspace: &std::path::Path,
    model_name: &str,
    tool_descs: &[(&str, &str)],
    deferred_section: &str,
    skills: &[crate::ports::skills::Skill],
    identity_config: Option<&zeroclaw_config::schema::IdentityConfig>,
    bootstrap_max_chars: Option<usize>,
    risk_profile: &zeroclaw_config::schema::RiskProfileConfig,
    model_provider: &dyn ModelProvider,
    tools_registry: &[Box<dyn Tool>],
    excluded_tools: &[String],
    activated_tools: Option<&Arc<Mutex<crate::tools::ActivatedToolSet>>>,
    strict_tool_parsing: bool,
    skills_prompt_mode: zeroclaw_config::schema::SkillsPromptInjectionMode,
    compact_context: bool,
    max_system_prompt_chars: usize,
    inject_memory: bool,
    show_tool_calls: bool,
    thinking_prefix: Option<&str>,
    shell_profile: Option<&zeroclaw_api::runtime_traits::ShellProfile>,
) -> Result<String> {
    let native_tools = model_provider
        .capabilities_for_model(model_name)
        .native_tool_calling;
    let native_tool_specs_present = native_tool_specs_present_for_turn(
        model_provider,
        model_name,
        tools_registry,
        excluded_tools,
        activated_tools,
    )?;
    let excluded_tool_names: HashSet<&str> = excluded_tools.iter().map(String::as_str).collect();
    let builtin_discovery = activated_tools.filter(|_| {
        !excluded_tool_names.contains("tool_search")
            && tools_registry
                .iter()
                .any(|tool| tool.name() == "tool_search")
    });
    let hidden_builtin_names = builtin_discovery.map_or_else(HashSet::new, |state| {
        state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .hidden_builtin_names()
    });
    let effective_tool_names: HashSet<&str> = tools_registry
        .iter()
        .map(|tool| tool.name())
        .filter(|name| !excluded_tool_names.contains(*name))
        .collect();
    let prompt_tool_names: HashSet<&str> = effective_tool_names
        .iter()
        .copied()
        .filter(|name| !hidden_builtin_names.contains(*name))
        .collect();
    let mut turn_tool_descs = tool_descs.to_vec();
    turn_tool_descs.retain(|(name, _)| prompt_tool_names.contains(name));
    let mut turn_deferred_section = deferred_section.to_string();
    if let Some(state) = builtin_discovery {
        let section = state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .deferred_builtin_prompt_section_filtered(|name| effective_tool_names.contains(name));
        if !section.is_empty() {
            if !turn_deferred_section.is_empty() {
                turn_deferred_section.push_str("\n\n");
            }
            turn_deferred_section.push_str(&section);
        }
    }
    let expose_text_tool_protocol = apply_text_tool_prompt_policy(
        native_tools,
        strict_tool_parsing,
        &mut turn_tool_descs,
        &mut turn_deferred_section,
    );
    let skill_tools_protocol_exposed = expose_text_tool_protocol || native_tool_specs_present;
    let mut system_prompt =
        crate::agent::system_prompt::build_system_prompt_with_mode_and_effective_tools(
            agent_workspace,
            model_name,
            &turn_tool_descs,
            |name| skill_tools_protocol_exposed && prompt_tool_names.contains(name),
            skills,
            identity_config,
            bootstrap_max_chars,
            Some(risk_profile),
            native_tool_specs_present,
            skills_prompt_mode,
            compact_context,
            0,
            inject_memory,
            show_tool_calls,
            shell_profile,
        );

    if expose_text_tool_protocol {
        system_prompt.push_str(&build_tool_instructions_for_names(
            tools_registry,
            &prompt_tool_names,
        ));
    }
    if !turn_deferred_section.is_empty() {
        system_prompt.push('\n');
        system_prompt.push_str(&turn_deferred_section);
    }
    if let Some(prefix) = thinking_prefix {
        system_prompt = format!("{prefix}\n\n{system_prompt}");
    }

    Ok(crate::agent::system_prompt::finalize_system_prompt(
        system_prompt,
        max_system_prompt_chars,
    ))
}

pub fn make_query_summary(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    Some(truncate_with_ellipsis(&scrub_credentials(raw), 200))
}

pub use zeroclaw_api::TOOL_CHOICE_OVERRIDE;

#[cfg(test)]
fn tools_to_openai_format(tools_registry: &[Box<dyn Tool>]) -> Vec<serde_json::Value> {
    tools_registry
        .iter()
        .map(|tool| {
            serde_json::json!({
                "type": "function",
                "function": {
                    "name": tool.name(),
                    "description": tool.description(),
                    "parameters": tool.parameters_schema()
                }
            })
        })
        .collect()
}

async fn clear_interactive_memory(mem: &dyn Memory) -> usize {
    use zeroclaw_api::attribution::{MemoryKind, Role};

    let scoped = matches!(
        mem.role(),
        Role::Memory(MemoryKind::AgentScoped | MemoryKind::AgentScopedMarkdown)
    );
    let mut cleared = 0;
    for category in [MemoryCategory::Conversation, MemoryCategory::Daily] {
        let entries = mem.list(Some(&category), None).await.unwrap_or_default();
        for entry in entries {
            // Read grants widen list(), but forget() always uses the bound agent.
            if scoped && entry.agent_id.as_deref() != Some(mem.alias()) {
                continue;
            }
            if mem.forget(&entry.key).await.unwrap_or(false) {
                cleared += 1;
            }
        }
    }
    cleared
}

fn autosave_memory_key(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4())
}

/// Build hardware datasheet context from RAG when peripherals are enabled.
/// Includes pin-alias lookup (e.g. "red_led" → 13) when query matches, plus retrieved chunks.
fn build_hardware_context(
    rag: &crate::rag::HardwareRag,
    observer: &dyn Observer,
    user_msg: &str,
    boards: &[String],
    chunk_limit: usize,
    turn: TurnMeta<'_>,
) -> String {
    if rag.is_empty() || boards.is_empty() {
        return String::new();
    }

    let mut context = String::new();

    // Pin aliases: when user says "red led", inject "red_led: 13" for matching boards
    let pin_ctx = rag.pin_alias_context(user_msg, boards);
    if !pin_ctx.is_empty() {
        context.push_str(&pin_ctx);
    }

    let start = std::time::Instant::now();
    let chunks = rag.retrieve(user_msg, boards, chunk_limit);
    let duration = start.elapsed();
    observer.record_event(&ObserverEvent::RagRetrieve {
        query_summary: make_query_summary(user_msg),
        duration,
        num_chunks: chunks.len(),
        num_boards: boards.len(),
        channel: Some(turn.channel_name.to_string()),
        agent_alias: turn.agent_alias.map(str::to_string),
        turn_id: Some(turn.turn_id.to_string()),
    });

    if chunks.is_empty() && pin_ctx.is_empty() {
        return String::new();
    }

    if !chunks.is_empty() {
        context.push_str("[Hardware documentation]\n");
    }
    for chunk in chunks {
        let board_tag = chunk.board.as_deref().unwrap_or("generic");
        let _ = writeln!(
            context,
            "--- {} ({}) ---\n{}\n",
            chunk.source, board_tag, chunk.content
        );
    }
    context.push('\n');
    context
}

// Tool execution moved to `super::tool_execution`.
pub use super::tool_execution::{ToolExecutionOutcome, should_execute_tools_in_parallel};

/// Execute a single turn of the agent loop: send messages, parse tool calls,
/// execute tools, and loop until the LLM produces a final text response.
/// When `silent` is true, suppresses stdout (for channel use).
/// `agent_alias`, when the caller has resolved one, is threaded onto the
/// turn's `AgentStart`/`AgentEnd` brackets and onto the inner `ToolLoop`, so
/// every lifecycle observer event of the turn (agent_start, llm_request,
/// llm_response, tool_call_start, tool_call, agent_end) carries the full
/// `(channel, agent_alias, turn_id)` correlation triple that observer
/// consumers (Prometheus, OTel, the gateway `/api/events` stream) rely on for
/// per-agent attribution. `None` opts out for callers without a resolved
/// alias (tests, benches). `turn_id` follows the same pattern: `Some` reuses
/// a caller-minted id so pre-turn events (the `process_message` RAG
/// retrieval) join the bracket; `None` self-mints.
#[allow(clippy::too_many_arguments)]
pub async fn agent_turn(
    config: Option<&zeroclaw_config::schema::Config>,
    model_provider: &dyn ModelProvider,
    history: &mut Vec<ChatMessage>,
    // Authoritative record that `history` carries the synthetic trim
    // breadcrumb after its leading system messages; kept beside the buffer
    // instead of being inferred from localized text. Set to true when a trim
    // path inserts a crumb during the turn.
    history_has_trim_breadcrumb: &mut bool,
    // Out-param the loop writes through when it injects a recalled-memory
    // preamble onto the last user message: the exact byte length injected,
    // so the caller can strip precisely that block before persisting —
    // see `ToolLoop::injected_memory_preamble`.
    injected_memory_preamble: &mut Option<super::turn::MemoryPreamble>,
    tools_registry: &scoped::ScopedToolRegistry,
    observer: &dyn Observer,
    provider_name: &str,
    model: &str,
    temperature: Option<f64>,
    silent: bool,
    channel_name: &str,
    channel_reply_target: Option<&str>,
    multimodal_config: &zeroclaw_config::schema::MultimodalConfig,
    max_tool_iterations: usize,
    approval: Option<&ApprovalManager>,
    security: Option<&SecurityPolicy>,
    excluded_tools: &[String],
    dedup_exempt_tools: &[String],
    activated_tools: Option<&std::sync::Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    model_switch_callback: Option<ModelSwitchCallback>,
    strict_tool_parsing: bool,
    parallel_tools: bool,
    max_tool_result_chars: usize,
    keep_tool_context_turns: usize,
    context_token_budget: usize,
    channel: Option<&dyn Channel>,
    origin: TurnOrigin,
    memory: Option<crate::agent::memory_inject::TurnMemory<'_>>,
    agent_alias: Option<&str>,
    turn_id: Option<&str>,
) -> Result<String> {
    agent_turn_with_sop_reassembly(
        config,
        model_provider,
        history,
        history_has_trim_breadcrumb,
        injected_memory_preamble,
        tools_registry,
        observer,
        provider_name,
        model,
        temperature,
        silent,
        channel_name,
        channel_reply_target,
        multimodal_config,
        max_tool_iterations,
        approval,
        security,
        None,
        excluded_tools,
        dedup_exempt_tools,
        activated_tools,
        model_switch_callback,
        strict_tool_parsing,
        parallel_tools,
        max_tool_result_chars,
        keep_tool_context_turns,
        context_token_budget,
        channel,
        IngressContext::from_origin(origin),
        memory,
        agent_alias,
        turn_id,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn agent_turn_with_sop_reassembly(
    config: Option<&zeroclaw_config::schema::Config>,
    model_provider: &dyn ModelProvider,
    history: &mut Vec<ChatMessage>,
    // Authoritative breadcrumb provenance for `history` — see `agent_turn`.
    history_has_trim_breadcrumb: &mut bool,
    // See `agent_turn`.
    injected_memory_preamble: &mut Option<super::turn::MemoryPreamble>,
    tools_registry: &scoped::ScopedToolRegistry,
    observer: &dyn Observer,
    provider_name: &str,
    model: &str,
    temperature: Option<f64>,
    silent: bool,
    channel_name: &str,
    channel_reply_target: Option<&str>,
    multimodal_config: &zeroclaw_config::schema::MultimodalConfig,
    max_tool_iterations: usize,
    approval: Option<&ApprovalManager>,
    security: Option<&SecurityPolicy>,
    provider_attempt_allowlist: Option<Arc<HashSet<String>>>,
    excluded_tools: &[String],
    dedup_exempt_tools: &[String],
    activated_tools: Option<&std::sync::Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>>,
    model_switch_callback: Option<ModelSwitchCallback>,
    strict_tool_parsing: bool,
    parallel_tools: bool,
    max_tool_result_chars: usize,
    keep_tool_context_turns: usize,
    context_token_budget: usize,
    channel: Option<&dyn Channel>,
    ingress: IngressContext,
    memory: Option<crate::agent::memory_inject::TurnMemory<'_>>,
    agent_alias: Option<&str>,
    turn_id: Option<&str>,
    sop_reassembly: Option<SopStepReassembly<'_>>,
    capability_binding: Option<&crate::composition::BoundCapabilities>,
) -> Result<String> {
    let turn_id = turn_id.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    // No caller of this wrapper retries model switches with the same turn
    // id, so this frame is the outermost owner of the turn: it backstops
    // the elicitation hint record on every exit, a propagated switch error
    // included.
    let _hint_scope = TurnHintScope::new(&turn_id);
    let shared_budget = ExecutionTreeBudget::current()
        .map(|budget| budget.child())
        .or_else(|| {
            config.zip(agent_alias).and_then(|(config, alias)| {
                ExecutionTreeBudget::from_limit(
                    config.effective_max_execution_tree_iterations(alias),
                )
            })
        });
    #[cfg(test)]
    if let Some(hook) = AGENT_TURN_SOP_REASSEMBLY_TEST_HOOK
        .lock()
        .expect("agent-turn reassembly test hook lock should not be poisoned")
        .as_ref()
        .cloned()
    {
        hook(
            sop_reassembly.is_some(),
            sop_reassembly
                .as_ref()
                .and_then(|reassembly| reassembly.live_config.as_ref())
                .is_some(),
        );
    }
    // Bracket the turn with AgentStart/AgentEnd so entry points that dispatch
    // through `agent_turn` (gateway webhook chat via `process_message`, peer
    // messages) surface turn lifecycle events to observers — mirroring the
    // CLI `run` and `Agent::turn_streamed` entry points. The brackets carry
    // the caller's resolved alias, so they agree with the inner events on the
    // full (channel, agent_alias, turn_id) triple.
    let mut turn_guard = crate::observability::AgentTurnGuard::start(
        observer,
        provider_name,
        model,
        Some(channel_name.to_string()),
        agent_alias.map(str::to_string),
        Some(turn_id.clone()),
    );
    let resolved_capacity = config.map_or(
        zeroclaw_config::schema::ResolvedModelContextWindow {
            tokens: zeroclaw_config::schema::UNCONFIGURED_CONTEXT_WINDOW_FALLBACK,
            source: zeroclaw_config::schema::ModelContextWindowSource::CompatibilityFallback,
        },
        |config| config.resolved_model_context_window_for_route(provider_name, model),
    );
    // A configured capacity caps the budget; the compatibility stub does not
    // (see `ResolvedContextLimits::bind_budget`).
    let context_limits = zeroclaw_config::schema::ResolvedContextLimits::bind_budget(
        resolved_capacity,
        context_token_budget,
    );
    let result = Box::pin(run_tool_call_loop(ToolLoop {
        sop_reassembly,
        capability_binding,
        history_has_trim_breadcrumb,
        injected_memory_preamble,
        exec: ResolvedAgentExecution::resolve(
            ResolvedModelAccess {
                model_provider,
                provider_name,
                model,
                dispatch_model: model,
                temperature,
            },
            ResolvedIo {
                tools_registry,
                observer,
                silent,
                approval,
                multimodal_config,
                config,
                hooks: None,
                activated_tools,
                model_switch_callback,
                receipt_generator: None,
                security,
            },
            ResolvedRuntimeKnobs {
                max_tool_iterations,
                excluded_tools,
                dedup_exempt_tools,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing,
                parallel_tools,
                max_tool_result_chars,
                keep_tool_context_turns,
                context_limits,
                context_limits_resolver: None,
                knobs: &LoopKnobs {
                    provider_attempt_allowlist,
                    ..LoopKnobs::default()
                },
            },
        ),
        history,
        channel_name,
        channel_reply_target,
        cancellation_token: None,
        on_delta: None,
        shared_budget,
        channel,
        collected_receipts: None,
        event_tx: None,
        steering: None,
        new_messages_out: None,
        image_cache: None,
        // Both are threaded from the entry point. An entry that passes only an
        // origin leaves source, transport and trust at their placeholders.
        memory,
        ingress,
        agent_alias,
        parent_agent_alias: None,
        served_route_sink: None,
        turn_id: &turn_id,
    }))
    .await;
    // Snapshot token usage from the task-local cost context when the caller
    // scoped one around this call (the gateway scopes both
    // `TOOL_LOOP_TURN_USAGE` and `TOOL_LOOP_COST_TRACKING_CONTEXT` around
    // `process_message`); unscoped callers report `None`. When this runs
    // nested inside a parent turn's scoped context (peer-message-as-tool),
    // `snapshot_turn_usage` prefers the caller-scoped task-local and may
    // report the parent turn's cumulative usage — pre-existing cost
    // attribution semantics, kept as-is.
    let tokens_used = TOOL_LOOP_COST_TRACKING_CONTEXT
        .try_with(std::clone::Clone::clone)
        .ok()
        .flatten()
        .and_then(|ctx| {
            let usage = ctx.snapshot_turn_usage();
            (usage.input_tokens > 0 || usage.output_tokens > 0).then_some(
                zeroclaw_api::observability_traits::TurnTokenUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                },
            )
        });
    turn_guard.set_usage(tokens_used, None);
    turn_guard.finish();
    result
}

// ── Agent Tool-Call Loop ──────────────────────────────────────────────────
// The turn engine lives in `super::turn` — `run_tool_call_loop` plus one
// file per step (run sheet in agent/turn/mod.rs). `crate::agent::loop_`
// stays the canonical public path via these re-exports.
pub(crate) use super::turn::StreamCancelledAfterOutput;
pub use super::turn::{
    ContextLimitsResolver, DRAFT_PLACEHOLDER, DraftEvent, LoopKnobs, MaxIterationBehavior,
    MemoryPreamble, ModelSwitchCallback, ModelSwitchRequested, PROGRESS_MIN_INTERVAL_MS,
    ProgressEvent, REASONING_FULL_PREFIX, ResolvedAgentExecution, ResolvedIo, ResolvedModelAccess,
    ResolvedRuntimeKnobs, ServedRoute, ServedRouteSink, SopStepReassembly, StreamDelta,
    SummaryCompaction, THINKING_STATUS_PREFIX, ToolLoop, ToolLoopCancelled,
    drain_steering_messages, is_model_switch_requested, is_thinking_status_text,
    is_tool_loop_cancelled, run_tool_call_loop, scope_required_session_prompt_section,
    scrub_credentials, thinking_status_label_round, thinking_status_round, thinking_status_text,
};
#[cfg(test)]
pub(crate) use super::turn::{
    DEFAULT_MAX_TOOL_ITERATIONS, MAX_MALFORMED_TOOL_PROTOCOL_RETRIES,
    build_native_assistant_history, consume_provider_streaming_response,
    maybe_inject_channel_delivery_defaults, resolve_display_text,
};

/// Build the tool instruction block for the system prompt so the LLM knows
/// how to invoke tools.
pub fn build_tool_instructions(tools_registry: &[Box<dyn Tool>]) -> String {
    build_tool_instructions_for_tools(tools_registry.iter().map(|tool| tool.as_ref()))
}

/// Build tool instructions for the subset of registered tools that are
/// effective for the current prompt.
pub fn build_tool_instructions_for_names(
    tools_registry: &[Box<dyn Tool>],
    effective_tool_names: &HashSet<&str>,
) -> String {
    build_tool_instructions_for_tools(
        tools_registry
            .iter()
            .map(|tool| tool.as_ref())
            .filter(|tool| effective_tool_names.contains(tool.name())),
    )
}

fn build_tool_instructions_for_tools<'a>(tools: impl IntoIterator<Item = &'a dyn Tool>) -> String {
    build_tool_instructions_from_specs(tools.into_iter().map(|tool| tool.spec()))
}

/// Render already-admitted tool metadata, including owner-projected channel
/// contracts. The projection changes prompt text only, never execution scope.
pub fn build_tool_instructions_from_specs(
    specs: impl IntoIterator<Item = zeroclaw_api::tool::ToolSpec>,
) -> String {
    let mut specs = specs.into_iter().peekable();
    if specs.peek().is_none() {
        return String::new();
    }
    let mut instructions = String::from("\n");
    instructions.push_str(crate::agent::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS);
    instructions.push_str("### Available Tools\n\n");
    for spec in specs {
        let _ = writeln!(
            instructions,
            "**{}**: {}\nParameters: `{}`\n",
            spec.name,
            spec.description,
            spec.parameters.as_ref()
        );
    }
    instructions
}

fn retain_registered_tool_descriptions(
    tool_descs: &mut Vec<(&str, &str)>,
    tools_registry: &[Box<dyn Tool>],
) {
    let registered_tool_names: HashSet<&str> =
        tools_registry.iter().map(|tool| tool.name()).collect();
    tool_descs.retain(|(name, _)| registered_tool_names.contains(name));
}

pub fn apply_text_tool_prompt_policy(
    native_tools: bool,
    strict_tool_parsing: bool,
    tool_descs: &mut Vec<(&str, &str)>,
    deferred_section: &mut String,
) -> bool {
    let expose_text_tool_protocol = !native_tools && !strict_tool_parsing;
    if !native_tools && strict_tool_parsing {
        tool_descs.clear();
        deferred_section.clear();
    }
    expose_text_tool_protocol
}

/// The cross-agent SOP step handle for a run over `memory`. A run started
/// with an owner's plane (a pinned session's subagent child) re-assembles its
/// steps under that owner, so a step agent's memory is the owner's plane for
/// that agent rather than its shared plane.
fn sop_reassembly_over<'a>(
    config: &'a Config,
    capabilities: Option<&'a crate::composition::BoundCapabilities>,
    memory: &Arc<dyn Memory>,
) -> crate::agent::turn::SopStepReassembly<'a> {
    crate::agent::turn::SopStepReassembly {
        config,
        capabilities,
        live_config: None,
        memory_owner: memory.principal_scope(),
    }
}

#[derive(Default)]
pub struct AgentRunOverrides {
    pub security: Option<Arc<SecurityPolicy>>,
    pub memory: Option<Arc<dyn Memory>>,
    pub is_subagent: bool,
    /// Spawn-site opt-out of the engine's memory-context injection (e.g. a
    /// cron job configured with `uses_memory = false`). Default `false`.
    pub suppress_memory_inject: bool,
    pub memory_free: bool,
    /// Per-run restriction applied after selecting an authoritative config.
    pub suppress_memory_auto_save: bool,
    /// Pre-built MCP registry supplied by the caller. The daemon heartbeat
    /// worker constructs this once at worker start and shares it across
    /// every tick so that stdio MCP children live for the daemon's
    /// lifetime rather than being orphaned and re-spawned per
    /// `agent::run` call. When `Some`, the loop MUST use this
    /// `Arc<McpRegistry>` and MUST NOT call `McpRegistry::connect_all`
    /// itself. `None` preserves the legacy per-call connect path
    /// (CLI / one-shot), which is correct for callers that have no
    /// cross-turn reuse contract.
    pub mcp_registry: Option<Arc<crate::tools::McpRegistry>>,
    /// Shared authority used to admit this run's target before construction.
    pub execution_capability: Option<AgentExecutionCapability>,
    /// An already-admitted target lease supplied by a caller that must retain
    /// it through delivery or persistence after this run returns.
    pub execution_admission: Option<AgentExecutionAdmission>,
    /// The internal principal that initiated this turn, stamped into the
    /// ingress envelope. Supplied by internal dispatch surfaces (cron
    /// scheduler, daemon heartbeat, SOP driver); `None` for entries with
    /// no principal contract (CLI, one-shot).
    pub internal_principal: Option<zeroclaw_api::ingress::InternalPrincipal>,
    /// Tool-scope contract for a SOP step executed headlessly (cron and the
    /// other non-agent-loop trigger surfaces). `Some` narrows every turn of
    /// this run to the step's active scope and removes the SOP control tools,
    /// matching what the live nested-step driver enforces inside an enclosing
    /// turn. Also `Some` on a child run started from inside such a step, which
    /// inherits the step's boundary rather than rebuilding the agent's full
    /// surface. `None` for every ordinary agent run.
    pub sop_step_scope: Option<crate::ports::sop::ActiveStepScopeHandle>,
}

fn agent_provider_composite(
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> Option<String> {
    config
        .resolved_model_provider_for_agent(agent_alias)
        .map(|(ty, alias, _)| format!("{ty}.{alias}"))
}

/// Return the owned agent config direct-turn setup needs, with runtime-profile
/// values baked into `resolved`.
fn resolved_agent_for_turn(
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> Result<zeroclaw_config::schema::AliasedAgentConfig> {
    let agent = config
        .resolved_agent_config(agent_alias)
        .with_context(|| format!("agents.{agent_alias} is not configured"))?;
    #[cfg(test)]
    if let Some(hook) = RESOLVED_AGENT_FOR_TURN_TEST_HOOK
        .lock()
        .expect("resolved-agent test hook lock should not be poisoned")
        .as_ref()
        .cloned()
    {
        hook(agent_alias, agent.resolved.max_tool_iterations);
    }
    Ok(agent)
}

#[cfg(test)]
type ResolvedAgentForTurnTestHook = Arc<dyn Fn(&str, usize) + Send + Sync>;

#[cfg(test)]
static RESOLVED_AGENT_FOR_TURN_TEST_HOOK: LazyLock<Mutex<Option<ResolvedAgentForTurnTestHook>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
type AgentTurnSopReassemblyTestHook = Arc<dyn Fn(bool, bool) + Send + Sync>;

#[cfg(test)]
static AGENT_TURN_SOP_REASSEMBLY_TEST_HOOK: LazyLock<
    Mutex<Option<AgentTurnSopReassemblyTestHook>>,
> = LazyLock::new(|| Mutex::new(None));

/// Project a typed terminal-completion failure only at the direct CLI boundary.
///
/// The typed error's `Display` remains the stable diagnostic used by provider
/// and runtime telemetry. CLI delivery is the presentation boundary, where the
/// corresponding Fluent message is required instead.
fn project_cli_terminal_completion_error(error: anyhow::Error) -> anyhow::Error {
    let Some(user_message) = crate::agent::terminal_completion_error_message(&error, None) else {
        return error;
    };
    let diagnostic = error.to_string();
    ::zeroclaw_log::record!(
        ERROR,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
            .with_category(::zeroclaw_log::EventCategory::Agent)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "error": diagnostic,
                "error_key": "terminal_completion",
            })),
        "CLI agent turn failed"
    );
    anyhow::Error::msg(user_message)
}

/// Compatibility adapter for [`run_with_capabilities`]: builds the
/// config-backed capabilities, which reproduce the provider, memory and
/// observer construction this entry point performed inline.
///
/// Returns the inner future directly rather than wrapping it in another
/// `async fn` state machine: the turn future is deep enough that one more
/// layer overflows the auto-trait recursion limit where callers require
/// `Send`.
#[allow(clippy::too_many_arguments)]
pub fn run(
    config: Config,
    agent_alias: &str,
    message: Option<String>,
    provider_override: Option<String>,
    model_override: Option<String>,
    temperature: Option<f64>,
    peripheral_overrides: Vec<String>,
    interactive: bool,
    session_state_file: Option<PathBuf>,
    allowed_tools: Option<Vec<String>>,
    origin: TurnOrigin,
    overrides: AgentRunOverrides,
) -> impl std::future::Future<Output = Result<String>> + '_ {
    run_with_capability_source(
        config,
        AgentCapabilitySource::FromConfig(RuntimeCapabilities::config_backed),
        None,
        agent_alias,
        message,
        provider_override,
        model_override,
        temperature,
        peripheral_overrides,
        interactive,
        session_state_file,
        allowed_tools,
        origin,
        overrides,
    )
}

/// Run an agent turn (or an interactive session) with supplied capabilities.
///
/// The provider for the turn and for any mid-turn model switch, the agent's
/// memory, the observer, and any source-supplied tools come from
/// `capabilities`; `principal` reaches the provider source with each provider
/// request. An `overrides.memory` handle still takes precedence over the
/// memory source, as it does for [`run`].
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub async fn run_with_capabilities(
    config: Config,
    capabilities: RuntimeCapabilities,
    principal: Option<PrincipalId>,
    agent_alias: &str,
    message: Option<String>,
    provider_override: Option<String>,
    model_override: Option<String>,
    temperature: Option<f64>,
    peripheral_overrides: Vec<String>,
    interactive: bool,
    session_state_file: Option<PathBuf>,
    allowed_tools: Option<Vec<String>>,
    origin: TurnOrigin,
    overrides: AgentRunOverrides,
) -> Result<String> {
    run_with_capability_source(
        config,
        AgentCapabilitySource::Supplied(capabilities),
        principal,
        agent_alias,
        message,
        provider_override,
        model_override,
        temperature,
        peripheral_overrides,
        interactive,
        session_state_file,
        allowed_tools,
        origin,
        overrides,
    )
    .await
}

/// How to obtain capabilities for one agent run.
pub enum AgentCapabilitySource {
    /// Reuse a set already assembled by the caller.
    Supplied(RuntimeCapabilities),
    /// Build once from the effective configuration after execution admission.
    FromConfig(fn(&Config) -> RuntimeCapabilities),
}

/// Run with an application-selected capability source. Admission can replace the
/// caller's configuration. Resolve the source only after revalidation, alias
/// checks and per-run restrictions, so it sees the same settings as the turn.
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub async fn run_with_capability_source(
    mut config: Config,
    source: AgentCapabilitySource,
    principal: Option<PrincipalId>,
    agent_alias: &str,
    message: Option<String>,
    provider_override: Option<String>,
    model_override: Option<String>,
    temperature: Option<f64>,
    peripheral_overrides: Vec<String>,
    interactive: bool,
    session_state_file: Option<PathBuf>,
    allowed_tools: Option<Vec<String>>,
    origin: TurnOrigin,
    mut overrides: AgentRunOverrides,
) -> Result<String> {
    use ::zeroclaw_log::Instrument;
    let execution_admission = if let Some(admission) = overrides.execution_admission.take() {
        Some(admission)
    } else if let Some(capability) = overrides.execution_capability.as_ref() {
        Some(capability.admit(agent_alias)?)
    } else {
        None
    };
    let execution_capability = execution_admission
        .as_ref()
        .map(AgentExecutionAdmission::capability)
        .or_else(|| overrides.execution_capability.clone());
    if let Some(admission) = execution_admission.as_ref() {
        admission.revalidate()?;
        anyhow::ensure!(
            admission.alias() == agent_alias,
            "agent execution admission alias changed during construction"
        );
        config = admission.config().as_ref().clone();
    }
    if overrides.suppress_memory_auto_save {
        config.memory.auto_save = false;
    }
    let capabilities = match source {
        AgentCapabilitySource::Supplied(capabilities) => capabilities,
        AgentCapabilitySource::FromConfig(build) => build(&config),
    };
    let agent = resolved_agent_for_turn(&config, agent_alias)?;
    crate::agent::thinking::validate_thinking_config(&agent.resolved.thinking);
    let risk_profile = config
        .risk_profile_for_agent(agent_alias)
        .with_context(|| {
            format!(
                "agents.{agent_alias}.risk_profile does not name a configured risk_profiles entry"
            )
        })?
        .clone();
    let memory_composite = {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        match agent.memory.backend {
            MemoryBackendKind::Markdown => format!("markdown.{agent_alias}"),
            MemoryBackendKind::None => "none".to_string(),
            _ => {
                let raw = config.memory.backend.trim();
                if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
                    "none".to_string()
                } else {
                    let (kind, alias) = raw.split_once('.').unwrap_or((raw, "default"));
                    format!("{kind}.{alias}")
                }
            }
        }
    };
    let __zc_alias = agent_alias.to_string();
    let __zc_attribution_span =
        ::zeroclaw_log::attribution_span!(&crate::agent::AgentAttribution(__zc_alias.as_str()));
    // The scope span must record the attribution span as its parent: the
    // log layer walks recorded span parents (leaf→root), so a span merely
    // `.instrument()`ed around the body is invisible to events emitted
    // under this scope span — `agent_alias` would be lost on every event
    // in the body (tool/provider records included).
    let __zc_scope_span = ::zeroclaw_log::info_span!(
        target: "zeroclaw_log_internal_scope",
        parent: &__zc_attribution_span,
        "zeroclaw_scope",
        risk_profile = %agent.risk_profile,
        runtime_profile = %agent.runtime_profile,
        memory_namespace = %memory_composite,
    );
    // One record for the whole run: every message of an interactive session
    // belongs to the same conversation.
    let links = conversation_links(&config, None);
    let __zc_body = async move {
        let _execution_admission = execution_admission;
        let agent_alias: &str = __zc_alias.as_str();
        // ── Effective per-agent runtime tunables ──────────────────────
        // Profile values (when set) override the agent's inline fields.
        // See `Config::resolved_agent_config` for precedence rules.
        let eff_max_history_turns = agent.resolved.max_history_messages;
        let eff_compact_context = agent.resolved.compact_context;
        let eff_max_system_prompt_chars = agent.resolved.max_system_prompt_chars;
        let eff_prompt_injection_mode = agent.resolved.prompt_injection_mode;
        let observer: Arc<dyn Observer> = Arc::clone(&capabilities.observer);
        // What operations started inside this turn inherit: a spawned
        // sub-agent, a delegate, a peer turn, a cross-agent SOP step.
        let bound_capabilities = crate::composition::BoundCapabilities {
            capabilities: capabilities.clone(),
            principal: principal.clone(),
        };
        let turn_id = uuid::Uuid::new_v4().to_string();
        // This frame owns the turn id and the model-switch retries below, so
        // it backstops the turn's elicitation hint record: a handoff that
        // never re-enters the loop must not leak it.
        let _hint_scope = TurnHintScope::new(&turn_id);
        let channel_name = if interactive { "cli" } else { "daemon" };
        let _flush_guard = interactive.then(|| observability::FlushGuard::new(observer.clone()));
        if interactive
            && matches!(
                config.observability.backend,
                zeroclaw_config::schema::ObservabilityBackend::Prometheus
            )
        {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                "Observability backend is Prometheus (pull/scrape model): a one-shot CLI process \
                 exits before any scraper can pull, so its telemetry will not be collected. \
                 Prometheus is intended for long-running (daemon) deployments."
            );
        }
        let runtime: Arc<dyn platform::RuntimeAdapter> =
            Arc::from(platform::create_runtime(&config.runtime)?);
        let is_subagent_caller = overrides.is_subagent;
        let suppress_memory_inject = overrides.suppress_memory_inject;
        let memory_free = overrides.memory_free;
        let internal_principal = overrides.internal_principal.clone();
        let sop_step_scope = overrides.sop_step_scope.clone();
        let security = match overrides.security {
            Some(sec) => sec,
            None => Arc::new(SecurityPolicy::for_agent(&config, agent_alias)?),
        };

        let agent_provider_resolved = config
            .resolved_model_provider_for_agent(agent_alias)
            .map(|(ty, alias, cfg)| (ty, alias.to_string(), cfg.clone()));
        let agent_model_provider = agent_provider_resolved.as_ref().map(|(_, _, cfg)| cfg);

        let mem: Arc<dyn Memory> = if memory_free {
            Arc::new(zeroclaw_memory::NoneMemory::new("none"))
        } else {
            match overrides.memory {
                Some(m) => m,
                None => capabilities.agent_memory(&config, agent_alias).await?,
            }
        };
        ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                .with_category(::zeroclaw_log::EventCategory::Memory)
                .with_attrs(::serde_json::json!({"backend": mem.name()})),
            "Memory initialized"
        );

        // ── Peripherals (merge peripheral tools into registry) ─
        if !peripheral_overrides.is_empty() {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_attrs(::serde_json::json!({"peripherals": peripheral_overrides})),
                "Peripheral overrides from CLI (config boards take precedence)"
            );
        }

        // ── Tools (including memory tools and peripherals) ────────────
        let tool_config = Arc::new(config.clone());
        let tool_request = crate::composition::ToolRequest {
            config: &tool_config,
            agent_alias,
            security: &security,
            runtime: &runtime,
            memory: &mem,
        };
        let selected_recipe = capabilities.tools.native_recipe(&tool_request)?;
        let construction = if selected_recipe.is_some() {
            crate::composition::RegistryConstruction::NativeCompat
        } else {
            crate::composition::RegistryConstruction::SuppliedOnly
        };
        let (sop_engine, sop_audit) = if construction
            == crate::composition::RegistryConstruction::NativeCompat
            && config.sop.runtime_enabled()
        {
            match crate::ports::sop::sop_port().build_sop_engine(
                &config,
                Arc::clone(&mem),
                execution_capability.clone(),
            ) {
                Some((engine, audit)) => (Some(engine), Some(audit)),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let all_tools_result = match selected_recipe {
            Some(recipe) => recipe(crate::composition::NativeRecipeInputs {
                request: &tool_request,
                workspace_dir: &config.data_dir,
                canvas_store: None,
                is_subagent_caller,
                forwarded_environment: None,
                sop_engine,
                sop_audit,
                live_config: execution_capability
                    .as_ref()
                    .map(AgentExecutionCapability::config_handle),
                execution_capability: execution_capability.clone(),
                acp_sessions: None,
            })?,
            None => tools::supplied_registry_base()?,
        };
        let crate::composition::PreparedRegistry {
            built: all_tools_result,
            construction,
            supplied_tail,
        } = capabilities.prepare_registry(
            all_tools_result,
            construction,
            &tool_request,
            principal.as_ref(),
        )?;
        let skills = if construction == crate::composition::RegistryConstruction::NativeCompat {
            crate::ports::skills::skill_port().load_skills_for_agent(&config, agent_alias)
        } else {
            Vec::new()
        };
        // Route the per-agent tool registry through the one gated seam
        // (peripherals -> built-in filter -> MCP scope+gate -> skills), identical
        // to the behavior this path hand-rolled. `caller_allowed` carries the
        // run() per-run allowlist; connect_peripherals is true (execution path).
        let assembled = scoped::ScopedToolRegistry::assemble_prepared(
            scoped::ScopedAssembly {
                config: &config,
                agent_alias,
                security: &security,
                built: all_tools_result,
                skills: &skills,
                runtime: runtime.clone(),
                caller_allowed: allowed_tools.as_deref(),
                connect_mcp: true,
                connect_peripherals: true,
                // A memory-free run drops the persistent memory tools so the model
                // cannot read or write memory even though the registry is otherwise
                // built identically.
                exclude_memory: memory_free,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: true,
                // Honor the daemon worker's pre-built shared registry so stdio
                // MCP children live for the daemon's lifetime, not per
                // `agent::run` call. CLI/one-shot callers leave
                // `mcp_registry` at its default (`None`) and the seam
                // falls back to the per-call `connect_all`.
                mcp_registry: overrides.mcp_registry.as_ref().map(Arc::clone),
            },
            construction,
            supplied_tail,
        )
        .await;
        // run injects one combined MCP prompt block: deferred tool-search listing +
        // pinned resources, composed by the harness.
        let deferred_section = assembled.combined_mcp_prompt_section();
        let scoped::ScopedAssembled {
            registry,
            delegate_handle: _,
            ask_user_handle,
            reaction_handle,
            poll_handle,
            escalate_handle,
            channel_room_handle,
            activated_handle,
            mcp_tool_names,
            ..
        } = assembled;
        // Keep the sealed registry sealed: the engine's `ResolvedIo.tools_registry`
        // now takes `&ScopedToolRegistry`, so this local stays a scoped registry
        // (coerces to `&[Box<dyn Tool>]` at the leaf call sites via `Deref`).
        let tools_registry = registry;

        // Populate all channel-driven tool handles from the registered factory.
        let count = seed_channel_handles(
            &config,
            agent_alias,
            &ask_user_handle,
            &channel_room_handle,
            &reaction_handle,
            &poll_handle,
            &escalate_handle,
        );
        if count > 0 {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Register)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_attrs(::serde_json::json!({"count": count})),
                &format!("Registered {} channel(s) for CLI agent", count),
            );
        }

        // ── Resolve model_provider ─────────────────────────────────────────
        let agent_provider_ref = agent_provider_composite(&config, agent_alias);
        let automatic_model_routing = provider_override.is_none() && model_override.is_none();
        let mut provider_name = provider_override
            .as_deref()
            .or(agent_provider_ref.as_deref())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Agent)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"agent_alias": agent_alias})),
                    "agent loop refused: agent.model_provider unresolved and no --provider override"
                );
                anyhow::Error::msg(format!(
                    "agents.{agent_alias}.model_provider does not resolve and no provider override \
                     was passed on the CLI. Either set `[agents.{agent_alias}] model_provider` or \
                     pass --provider."
                ))
            })?
            .to_string();

        let mut model_name = match model_override
            .as_deref()
            .or(agent_model_provider.and_then(|e| e.model.as_deref()))
        {
            Some(m) => m.to_string(),
            None => anyhow::bail!(
                "no model configured for agent {agent_alias}: \
             [providers.models.{provider_name}.<alias>].model is unset and --model was not passed"
            ),
        };
        let mut effort_provider_config = None;
        let mut active_effort_provider_refs: Option<Arc<HashSet<String>>> = None;
        if automatic_model_routing && let Some(initial_message) = message.as_deref() {
            let effective_message =
                crate::agent::thinking::strip_thinking_directive(initial_message);
            if let Some(selection) = effort_turn_route(
                &config,
                agent.resolved.effort_routing.as_ref(),
                effective_message.as_ref(),
            )? {
                provider_name = selection.model_provider;
                model_name = selection.model;
                effort_provider_config = Some(effort_scoped_provider_config(
                    &config,
                    selection.allowed_provider_refs.as_ref(),
                ));
                active_effort_provider_refs = Some(selection.allowed_provider_refs);
            }
        }
        let mut context_limits =
            config.resolved_context_limits_for_route(agent_alias, &provider_name, &model_name);

        {
            let span = zeroclaw_log::Span::current();
            let mp_composite = match agent_provider_resolved.as_ref() {
                Some((ty, alias, _)) => format!("{ty}.{alias}"),
                None => provider_name.clone(),
            };
            span.record("model_provider", mp_composite.as_str());
            span.record("model", model_name.as_str());
        }

        // The source resolves credentials, endpoint and alias-owned options
        // from the provider actually requested, so a --provider override never
        // inherits the agent alias's key or options. An effort route hands the
        // source the route-scoped config, so fallbacks stay inside that route.
        let provider_config = effort_provider_config.as_deref().unwrap_or(&config);
        let mut model_provider: Box<dyn ModelProvider> =
            capabilities.model_provider(&crate::composition::ProviderRequest {
                config: provider_config,
                agent_alias,
                provider_ref: Some(&provider_name),
                model: Some(&model_name),
                principal: principal.as_ref(),
            })?;

        let mut turn_guard = crate::observability::AgentTurnGuard::start(
            observer.as_ref(),
            provider_name.to_string(),
            model_name.to_string(),
            Some(channel_name.to_string()),
            Some(agent_alias.to_string()),
            Some(turn_id.clone()),
        );

        // ── Hardware RAG (datasheet retrieval when peripherals + datasheet_dir) ──
        // Datasheet context describes native peripheral tools, so a
        // supplied-only registry does not get it.
        let hardware_rag: Option<crate::rag::HardwareRag> = config
            .peripherals
            .datasheet_dir
            .as_ref()
            .filter(|_| construction == crate::composition::RegistryConstruction::NativeCompat)
            .filter(|d| !d.trim().is_empty())
            .map(|dir| crate::rag::HardwareRag::load(&config.data_dir, dir.trim()))
            .and_then(Result::ok)
            .filter(|r: &crate::rag::HardwareRag| !r.is_empty());
        if let Some(ref rag) = hardware_rag {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_attrs(::serde_json::json!({"chunks": rag.len()})),
                "Hardware RAG loaded"
            );
        }

        let board_names: Vec<String> = config
            .peripherals
            .boards
            .iter()
            .map(|b| b.board.clone())
            .collect();

        // ── Initialize locale-aware tool descriptions ──────────────────
        let _i18n_locale = config
            .locale
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(crate::i18n::detect_locale);

        let mut tool_descs: Vec<(&str, &str)> = vec![
            (
                "shell",
                "Execute terminal commands. Use when: running local checks, build/test commands, diagnostics. Don't use when: a safer dedicated tool exists, or command is destructive without approval.",
            ),
            (
                "file_read",
                "Read file contents. Use when: inspecting project files, configs, logs. Don't use when: a targeted search is enough, or the file is an image (use read_image to view png, jpeg, webp, gif, and tiff).",
            ),
            (
                "file_write",
                "Write file contents. Use when: applying focused edits, scaffolding files, updating docs/code. Don't use when: side effects are unclear or file ownership is uncertain.",
            ),
            (
                "memory_store",
                "Save to memory. Use when: preserving durable preferences, decisions, key context. Don't use when: information is transient/noisy/sensitive without need.",
            ),
            (
                "memory_recall",
                "Search memory. Use when: retrieving prior decisions, user preferences, historical context. Don't use when: answer is already in current context.",
            ),
            (
                "memory_forget",
                "Delete a memory entry. Use when: memory is incorrect/stale or explicitly requested for removal. Don't use when: impact is uncertain.",
            ),
        ];
        if crate::ports::skills::skill_port()
            .skills_require_read_tool(&skills, eff_prompt_injection_mode)
        {
            tool_descs.push((
                "read_skill",
                crate::i18n::get_tool_description("read_skill").unwrap_or(
                    "Load the full source for an available skill by name. Use when: its prompt entry marks the instructions as on-demand.",
                ),
            ));
        }
        tool_descs.push((
        "cron_add",
        "Create a cron job. Supports schedule kinds: cron, at, every; and job types: shell or agent.",
    ));
        tool_descs.push((
            "cron_list",
            "List all cron jobs with schedule, status, and metadata.",
        ));
        tool_descs.push(("cron_remove", "Remove a cron job by job_id."));
        tool_descs.push((
        "cron_update",
        "Patch a cron job (schedule, enabled, command/prompt, model, delivery, session_target).",
    ));
        tool_descs.push((
            "cron_run",
            "Force-run a cron job immediately and record a run history entry.",
        ));
        tool_descs.push(("cron_runs", "Show recent run history for a cron job."));
        tool_descs.push((
        "screenshot",
        "Capture a screenshot of the current screen. Returns the saved file path. Use when: visual verification, UI inspection, debugging displays.",
    ));
        tool_descs.push((
        "image_info",
        "Read image file metadata (format, dimensions, size) and optionally base64-encode it. Use when: inspecting images, preparing visual data for analysis.",
    ));
        tool_descs.push((
            "read_image",
            crate::i18n::get_tool_description("read_image").unwrap_or(
                "Load a png, jpeg, webp, gif, or tiff into visual context so you can see it. tiff is transcoded to png. Use when: you need to look at an image file. Don't use when: you only need metadata (image_info) or raw bytes (file_read encoding=base64).",
            ),
        ));
        if config.browser.enabled {
            tool_descs.push((
                "browser_open",
                "Open approved HTTPS URLs in system browser (allowlist-only, no scraping)",
            ));
        }
        if crate::tools::composio_tool_available(&config) {
            tool_descs.push((
            "composio",
            "Execute actions on 1000+ apps via Composio (Gmail, Notion, GitHub, Slack, etc.). Use action='list' to discover, 'execute' to run (optionally with connected_account_id), 'connect' to OAuth.",
        ));
        }
        tool_descs.push((
        "schedule",
        "Manage scheduled tasks (create/list/get/cancel/pause/resume). Supports recurring cron and one-shot delays.",
    ));
        tool_descs.push((
            "channel_room",
            "Create channel rooms and invite users through active channels. Use with Matrix channel keys such as matrix.default.",
        ));
        tool_descs.push((
        "model_routing_config",
        "Configure default model, scenario routing, and delegate agents. Use for natural-language requests like: 'set conversation to kimi and coding to gpt-5.3-codex'.",
    ));
        if !config.agents.is_empty() {
            tool_descs.push((
            "delegate",
            "Delegate a sub-task to a specialized agent. Use when: task needs different model/capability, or to parallelize work.",
        ));
        }
        if config.peripherals.enabled && !config.peripherals.boards.is_empty() {
            tool_descs.push((
            "gpio_read",
            "Read GPIO pin value (0 or 1) on connected hardware (STM32, Arduino). Use when: checking sensor/button state, LED status.",
        ));
            tool_descs.push((
            "gpio_write",
            "Set GPIO pin high (1) or low (0) on connected hardware. Use when: turning LED on/off, controlling actuators.",
        ));
            tool_descs.push((
            "arduino_upload",
            "Upload agent-generated Arduino sketch. Use when: user asks for 'make a heart', 'blink pattern', or custom LED behavior on Arduino. You write the full .ino code; ZeroClaw compiles and uploads it. Pin 13 = built-in LED on Uno.",
        ));
            tool_descs.push((
            "hardware_memory_map",
            "Return flash and RAM address ranges for connected hardware. Use when: user asks for 'upper and lower memory addresses', 'memory map', or 'readable addresses'.",
        ));
            tool_descs.push((
            "hardware_board_info",
            "Return full board info (chip, architecture, memory map) for connected hardware. Use when: user asks for 'board info', 'what board do I have', 'connected hardware', 'chip info', or 'what hardware'.",
        ));
            tool_descs.push((
            "hardware_memory_read",
            "Read actual memory/register values from Nucleo via USB. Use when: user asks to 'read register values', 'read memory', 'dump lower memory 0-126', 'give address and value'. Params: address (hex, default 0x20000000), length (bytes, default 128).",
        ));
            tool_descs.push((
            "hardware_capabilities",
            "Query connected hardware for reported GPIO pins and LED pin. Use when: user asks what pins are available.",
        ));
        }
        retain_registered_tool_descriptions(&mut tool_descs, &tools_registry);
        let bootstrap_max_chars = if eff_compact_context {
            Some(crate::agent::system_prompt::COMPACT_BOOTSTRAP_MAX_CHARS)
        } else {
            None
        };
        let prompt_excluded_tools = {
            let mut excluded = message
                .as_deref()
                .map(|msg| {
                    compute_excluded_mcp_tools(
                        &tools_registry,
                        &agent.resolved.tool_filter_groups,
                        msg,
                        &mcp_tool_names,
                    )
                })
                .unwrap_or_default();
            merge_sop_step_exclusions(
                &mut excluded,
                &tools_registry,
                activated_handle.as_ref(),
                sop_step_scope.as_deref(),
            );
            excluded
        };
        let agent_workspace = config.agent_workspace_dir(agent_alias);
        let mut system_prompt = build_system_prompt_for_turn(
            &agent_workspace,
            &model_name,
            &tool_descs,
            &deferred_section,
            &skills,
            Some(&agent.identity),
            bootstrap_max_chars,
            &risk_profile,
            model_provider.as_ref(),
            &tools_registry,
            &prompt_excluded_tools,
            activated_handle.as_ref(),
            agent.resolved.strict_tool_parsing,
            eff_prompt_injection_mode,
            eff_compact_context,
            eff_max_system_prompt_chars,
            true,
            config.channels.show_tool_calls,
            None,
            runtime.shell_profile().as_ref(),
        )?;

        // ── Approval manager (supervised mode) ───────────────────────
        let approval_manager = Some(run_approval_manager(
            interactive,
            sop_step_scope.is_some(),
            &risk_profile,
        ));
        let memory_session_id = session_state_file.as_deref().and_then(|path| {
            let raw = path.to_string_lossy().trim().to_string();
            if raw.is_empty() {
                None
            } else {
                // Match the sanitized form persisted by memory backend migrations.
                Some(zeroclaw_api::session_keys::sanitize_session_key(&format!(
                    "cli:{raw}"
                )))
            }
        });

        // ── Cost tracking context (scoped for CLI / cron / web agents) ──
        let cost_tracking_context =
            crate::agent::cost::tool_loop_cost_tracking_context_for_agent(&config, agent_alias);

        // ── Execute ──────────────────────────────────────────────────
        let mut final_output = String::new();

        // Save the base system prompt before any thinking modifications so
        // the interactive loop can restore it between turns.
        let base_system_prompt = system_prompt.clone();

        if let Some(msg) = message {
            // ── Parse thinking directive from user message ─────────
            let (thinking_directive, effective_msg) =
                match crate::agent::thinking::parse_thinking_directive(&msg) {
                    Some((level, remaining)) => {
                        ::zeroclaw_log::record!(
                            INFO,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_category(::zeroclaw_log::EventCategory::Agent)
                            .with_attrs(::serde_json::json!({"thinking_level": level})),
                            "Thinking directive parsed from message"
                        );
                        (Some(level), remaining)
                    }
                    None => (None, msg.clone()),
                };
            let thinking_level = crate::agent::thinking::resolve_thinking_level(
                thinking_directive,
                None,
                &agent.resolved.thinking,
            );
            let thinking_params = crate::agent::thinking::apply_thinking_level_with_config(
                thinking_level,
                &agent.resolved.thinking,
            );
            let effective_temperature: Option<f64> = temperature.map(|t| {
                crate::agent::thinking::clamp_temperature(
                    t + thinking_params.temperature_adjustment,
                )
            });

            // Compute per-turn excluded MCP tools from tool_filter_groups before
            // building the turn prompt so tool availability matches the specs
            // sent to the provider.
            let excluded_tools = {
                let mut excluded = compute_excluded_mcp_tools(
                    &tools_registry,
                    &agent.resolved.tool_filter_groups,
                    &effective_msg,
                    &mcp_tool_names,
                );
                merge_sop_step_exclusions(
                    &mut excluded,
                    &tools_registry,
                    activated_handle.as_ref(),
                    sop_step_scope.as_deref(),
                );
                excluded
            };
            system_prompt = build_system_prompt_for_turn(
                &agent_workspace,
                &model_name,
                &tool_descs,
                &deferred_section,
                &skills,
                Some(&agent.identity),
                bootstrap_max_chars,
                &risk_profile,
                model_provider.as_ref(),
                &tools_registry,
                &excluded_tools,
                activated_handle.as_ref(),
                agent.resolved.strict_tool_parsing,
                eff_prompt_injection_mode,
                eff_compact_context,
                eff_max_system_prompt_chars,
                true,
                config.channels.show_tool_calls,
                thinking_params.system_prompt_prefix.as_deref(),
                runtime.shell_profile().as_ref(),
            )?;

            let excluded_tool_names: HashSet<&str> =
                excluded_tools.iter().map(String::as_str).collect();
            let runtime_capability_names = tools_registry
                .iter()
                .map(|tool| tool.name())
                .filter(|name| !excluded_tool_names.contains(*name))
                .collect::<Vec<_>>();
            if let Some(suggestion) = crate::ports::skills::skill_port()
                .render_missing_skill_install_suggestion(
                    &effective_msg,
                    &skills,
                    &runtime_capability_names,
                    &config.data_dir,
                    &config.skills.extra_registries,
                    config.skills.install_suggestions.enabled,
                )
            {
                final_output = suggestion;
                if interactive {
                    println!("{final_output}");
                }
                observer.record_event(&ObserverEvent::TurnComplete);
                return Ok(final_output);
            }

            // Auto-save user message to memory (skip autonomous origins
            // and short/trivial or synthetic messages).
            if should_autosave_user_message(config.memory.auto_save, origin, &effective_msg) {
                let user_key = autosave_memory_key("user_msg");
                let store_start = std::time::Instant::now();
                let store_result = mem
                    .store(
                        &user_key,
                        &effective_msg,
                        MemoryCategory::Conversation,
                        memory_session_id.as_deref(),
                    )
                    .await;
                observer.record_event(&ObserverEvent::MemoryStore {
                    category: MemoryCategory::Conversation.to_string(),
                    backend: mem.name().to_string(),
                    duration: store_start.elapsed(),
                    success: store_result.is_ok(),
                    channel: Some(channel_name.to_string()),
                    agent_alias: Some(agent_alias.to_string()),
                    turn_id: Some(turn_id.clone()),
                });
            }

            // Memory context is injected once in the engine, keyed on the
            // ingress origin (agent::memory_inject). Hardware RAG context
            // stays site-built; the engine prepends the memory block above
            // it, preserving the legacy mem -> hw -> [now] msg order.
            let rag_limit = if eff_compact_context { 2 } else { 5 };
            let hw_context = hardware_rag
                .as_ref()
                .map(|r| {
                    build_hardware_context(
                        r,
                        &*observer,
                        &effective_msg,
                        &board_names,
                        rag_limit,
                        TurnMeta {
                            parent_agent_alias: None,
                            agent_alias: Some(agent_alias),
                            turn_id: &turn_id,
                            channel_name,
                        },
                    )
                })
                .unwrap_or_default();
            let context = hw_context;
            let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %Z");
            let enriched = if context.is_empty() {
                format!("[{now}] {effective_msg}")
            } else {
                format!("{context}[{now}] {effective_msg}")
            };

            let mut history = vec![
                ChatMessage::system(&system_prompt),
                ChatMessage::user(&enriched),
            ];
            let execution_tree_budget = ExecutionTreeBudget::current()
                .map(|budget| budget.child())
                .or_else(|| {
                    ExecutionTreeBudget::from_limit(agent.resolved.max_execution_tree_iterations)
                });
            // One-shot transcript: no prior trim ran, so no crumb exists.
            let mut history_has_trim_breadcrumb = false;

            // Compute per-turn excluded MCP tools from tool_filter_groups.
            let excluded_tools = {
                let mut excluded = compute_excluded_mcp_tools(
                    &tools_registry,
                    &agent.resolved.tool_filter_groups,
                    &effective_msg,
                    &mcp_tool_names,
                );
                merge_sop_step_exclusions(
                    &mut excluded,
                    &tools_registry,
                    activated_handle.as_ref(),
                    sop_step_scope.as_deref(),
                );
                excluded
            };

            #[allow(unused_assignments)]
            let mut response = String::new();
            zeroclaw_providers::multimodal::scope_ephemeral_images(Box::pin(async {
            loop {
                if let Some(sys_msg) = history.first_mut()
                    && sys_msg.role == "system"
                {
                    sys_msg.content = build_system_prompt_for_turn(
                        &agent_workspace,
                        &model_name,
                        &tool_descs,
                        &deferred_section,
                        &skills,
                        Some(&agent.identity),
                        bootstrap_max_chars,
                        &risk_profile,
                        model_provider.as_ref(),
                        &tools_registry,
                        &excluded_tools,
                        activated_handle.as_ref(),
                        agent.resolved.strict_tool_parsing,
                        eff_prompt_injection_mode,
                        eff_compact_context,
                        eff_max_system_prompt_chars,
                        true,
                        config.channels.show_tool_calls,
                        thinking_params.system_prompt_prefix.as_deref(),
                        runtime.shell_profile().as_ref(),
                    )?;
                }
                match zeroclaw_api::NATIVE_THINKING_OVERRIDE
                    .scope(
                        thinking_params.native_thinking,
                        TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                            cost_tracking_context.clone(),
                            run_tool_call_loop(ToolLoop {
                                    exec: ResolvedAgentExecution::resolve(
                                    ResolvedModelAccess {
                                        model_provider: model_provider.as_ref(),
                                        provider_name: &provider_name,
                                        model: &model_name,
                                        dispatch_model: &model_name,
                                        temperature: effective_temperature,
                                    },
                                    ResolvedIo {
                                        tools_registry: &tools_registry,
                                        observer: observer.as_ref(),
                                        silent: !interactive,
                                        approval: approval_manager.as_ref(),
                                        multimodal_config: &config.multimodal,
                                        config: Some(&config),
                                        hooks: None,
                                        activated_tools: activated_handle.as_ref(),
                                        model_switch_callback: None,
                                        receipt_generator: None,
                                        security: Some(security.as_ref()),
                                    },
                                    ResolvedRuntimeKnobs {
                                        max_tool_iterations: agent.resolved.max_tool_iterations,
                                        excluded_tools: &excluded_tools,
                                        dedup_exempt_tools: &agent.resolved.tool_call_dedup_exempt,
                                        pacing: &config.pacing,
                                        strict_tool_parsing: agent.resolved.strict_tool_parsing,
                                        parallel_tools: agent.resolved.parallel_tools,
                                        max_tool_result_chars: agent.resolved.max_tool_result_chars,
                                        keep_tool_context_turns: agent.resolved.keep_tool_context_turns,
                                        context_limits,
                                        context_limits_resolver: None,
                                        knobs: &LoopKnobs {
                                            provider_attempt_allowlist:
                                                active_effort_provider_refs.clone(),
                                            ..LoopKnobs::default()
                                        },
                                    },
                                ),
                                history: &mut history,
                                history_has_trim_breadcrumb: &mut history_has_trim_breadcrumb,
                                injected_memory_preamble: &mut None,
                                channel_name,
                                channel_reply_target: None,
                                cancellation_token: None,
                                on_delta: None,
                                shared_budget: execution_tree_budget.clone(),
                                channel: None,
                                collected_receipts: None,
                                event_tx: None,
                                steering: None,
                                new_messages_out: None,
                                image_cache: None,
                                // Origin is threaded from the entry point;
                                // source/transport/trust stay phase-1
                                // placeholders until per-transport stamping.
                                memory: Some(crate::agent::memory_inject::TurnMemory {
                                    handle: mem.as_ref(),
                                    query: effective_msg.clone(),
                                    sessions: vec![memory_session_id.clone()],
                                    suppress: suppress_memory_inject,
                                    cfg: crate::agent::memory_inject::MemoryInjectConfig::from_memory_config(
                                        &config.memory,
                                        config.effective_memory_recall_limit(agent_alias),
                                    ),
                                }),
                                ingress: IngressContext::from_parts(
                                    origin,
                                    internal_principal.clone(),
                                ),
                                agent_alias: Some(agent_alias),
                                parent_agent_alias: None,
                                turn_id: &turn_id,
                                served_route_sink: None,
                                capability_binding: Some(&bound_capabilities),
                                sop_reassembly: Some(sop_reassembly_over(
                                    &config,
                                    Some(&bound_capabilities),
                                    &mem,
                                )),
                            }),
                        ),
                    )
                    .await
                {
                    Ok(resp) => {
                        response = resp;
                        break;
                    }
                    Err(e) => {
                        if let Some((new_model_provider, new_model)) = is_model_switch_requested(&e)
                        {
                            ::zeroclaw_log::record!(
                                INFO,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Migrate
                                )
                                .with_category(::zeroclaw_log::EventCategory::Provider),
                                &format!(
                                    "Model switch requested, switching from {} {} to {} {}",
                                    provider_name, model_name, new_model_provider, new_model
                                )
                            );

                            let switch_provider_config = active_effort_provider_refs
                                .as_deref()
                                .map(|allowed| effort_scoped_provider_config(&config, allowed));
                            let switch_provider_config =
                                switch_provider_config.as_deref().unwrap_or(&config);
                            model_provider = Box::new(capabilities.providers.switched_model_provider(
                                &crate::composition::ProviderRequest {
                                    config: switch_provider_config,
                                    agent_alias,
                                    provider_ref: Some(&new_model_provider),
                                    model: Some(&new_model),
                                    principal: principal.as_ref(),
                                },
                            )?);

                            provider_name = new_model_provider;
                            model_name = new_model;
                            context_limits = config.resolved_context_limits_for_route(
                                agent_alias,
                                &provider_name,
                                &model_name,
                            );

                            turn_guard.set_model_route(provider_name.clone(), model_name.clone());

                            continue;
                        }
                        // Cron owns its terminal projection and needs the typed cause.
                        return Err(if origin == TurnOrigin::Cron {
                            e
                        } else {
                            project_cli_terminal_completion_error(e)
                        });
                    }
                }
            }

            Ok::<(), anyhow::Error>(())
            })).await?;

            // After successful multi-step execution, attempt autonomous skill creation.
            // Skills are native work: a supplied-only registry never writes them.
            if construction == crate::composition::RegistryConstruction::NativeCompat
                && config.skills.skill_creation.enabled
            {
                let known_tool_names: HashSet<String> =
                    crate::agent::turn::collect_callable_tool_names(
                        &tools_registry,
                        activated_handle.as_ref(),
                    )
                    .into_iter()
                    .map(|name| name.to_ascii_lowercase())
                    .collect();
                TOOL_LOOP_COST_TRACKING_CONTEXT
                    .scope(
                        cost_tracking_context.clone(),
                        crate::ports::skills::skill_port().maybe_create_skill_from_turn(
                            crate::ports::skills::SkillCreationRequest {
                                config: &config,
                                agent_alias,
                                message: &msg,
                                response: &response,
                                history: &history,
                                known_tool_names: &known_tool_names,
                                provider_name: &provider_name,
                                model_provider: model_provider.as_ref(),
                                model_name: &model_name,
                            },
                        ),
                    )
                    .await;
            }
            // Emit the user-visible response before any background work so the
            // skill-review fork can never delay the user's answer.
            final_output = response;
            if interactive {
                println!("{final_output}");
            }
            observer.record_event(&ObserverEvent::TurnComplete);

            // The review builds native skill tools, so it shares the gate above.
            if construction == crate::composition::RegistryConstruction::NativeCompat
                && config.skills.skill_improvement.enabled
            {
                TOOL_LOOP_COST_TRACKING_CONTEXT
                    .scope(
                        cost_tracking_context.clone(),
                        crate::ports::skills::skill_port().maybe_review_skills_after_turn(
                            crate::ports::skills::SkillReviewRequest {
                                config: &config,
                                agent_alias,
                                history: history.clone(),
                                model_provider: model_provider.as_ref(),
                                provider_name: &provider_name,
                                model_name: &model_name,
                                effective_temperature,
                                observer: observer.as_ref(),
                                max_tool_result_chars: agent.resolved.max_tool_result_chars,
                                effective_context_budget: agent.resolved.effective_context_budget(),
                                cancellation_token: None, // no parent token in single-shot run
                                bound_capabilities: Some(&bound_capabilities),
                            },
                        ),
                    )
                    .await;
            }
        } else {
            println!("🦀 ZeroClaw Interactive Mode");
            println!("Type /help for commands.\n");
            let cli = capabilities.channels.channel("cli").ok_or_else(|| {
                anyhow::Error::msg(crate::i18n::get_required_cli_string(
                    "cli-agent-error-channel-unavailable",
                ))
            })?;

            // Persistent conversation history across turns, with explicit
            // breadcrumb provenance. Legacy v1 files are migrated by inspecting
            // the restored history for a leading breadcrumb.
            let (mut history, mut history_has_trim_breadcrumb) =
                if let Some(path) = session_state_file.as_deref() {
                    load_interactive_session_history_with_crumb(path, &system_prompt)?
                } else {
                    (vec![ChatMessage::system(&system_prompt)], false)
                };
            let mut image_cache = zeroclaw_providers::multimodal::LocalImageCache::new();
            let mut provider_image_state = crate::agent::turn::ProviderImageState::default();

            // The shipped REPL reads stdin directly instead of going through
            // `CliChannel::listen`, so it must own the terminal erase guard.
            let _utf8_erase_guard = crate::cli_input::ensure_terminal_utf8_erase();
            loop {
                print!("> ");
                let _ = std::io::stdout().flush();

                let input = {
                    let stdin = std::io::stdin().lock();
                    match read_capped_line(stdin, MAX_INTERACTIVE_INPUT_BYTES) {
                        Ok(CappedLine::Eof) => break,
                        Ok(CappedLine::Line(s)) => s,
                        Ok(CappedLine::Truncated) => {
                            eprintln!(
                                "\nWarning: input line exceeds {} bytes and was discarded.",
                                MAX_INTERACTIVE_INPUT_BYTES
                            );
                            continue;
                        }
                        Err(e) => {
                            eprintln!("\nError reading input: {e}\n");
                            break;
                        }
                    }
                };

                let user_input = input.trim().to_string();
                if user_input.is_empty() {
                    continue;
                }
                match user_input.as_str() {
                    "/quit" | "/exit" => break,
                    "/help" => {
                        println!("Available commands:");
                        println!("  /help             Show this help message");
                        println!("  /clear /new       Clear conversation history");
                        println!("  /quit /exit       Exit interactive mode");
                        println!(
                            "  /think:<level>    Set reasoning depth (off|minimal|low|medium|high|max)\n"
                        );
                        continue;
                    }
                    "/clear" | "/new" => {
                        println!(
                            "This will clear the current conversation and delete all session memory."
                        );
                        println!("Core memories (long-term facts/preferences) will be preserved.");
                        print!("Continue? [y/N] ");
                        let _ = std::io::stdout().flush();

                        let confirm = {
                            let stdin = std::io::stdin().lock();
                            match read_capped_line(stdin, MAX_INTERACTIVE_INPUT_BYTES) {
                                Ok(CappedLine::Line(s)) => s,
                                Ok(CappedLine::Truncated) | Ok(CappedLine::Eof) | Err(_) => {
                                    println!("Cancelled.\n");
                                    continue;
                                }
                            }
                        };
                        if !matches!(confirm.trim().to_lowercase().as_str(), "y" | "yes") {
                            println!("Cancelled.\n");
                            continue;
                        }

                        history.clear();
                        history.push(ChatMessage::system(&system_prompt));
                        image_cache = zeroclaw_providers::multimodal::LocalImageCache::new();
                        provider_image_state = crate::agent::turn::ProviderImageState::default();
                        history_has_trim_breadcrumb = false;
                        if let Some(links) =
                            zeroclaw_api::link_provenance::LinkProvenance::current()
                        {
                            links.clear();
                        }
                        // Clear conversation and daily memory
                        let cleared = clear_interactive_memory(mem.as_ref()).await;
                        if cleared > 0 {
                            println!("Conversation cleared ({cleared} memory entries removed).\n");
                        } else {
                            println!("Conversation cleared.\n");
                        }
                        if let Some(path) = session_state_file.as_deref() {
                            save_interactive_session_history_with_crumb(
                                path,
                                &history,
                                history_has_trim_breadcrumb,
                            )?;
                        }
                        continue;
                    }
                    _ => {}
                }

                // ── Parse thinking directive from interactive input ───
                let (thinking_directive, effective_input) =
                    match crate::agent::thinking::parse_thinking_directive(&user_input) {
                        Some((level, remaining)) => {
                            ::zeroclaw_log::record!(
                                INFO,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Note
                                )
                                .with_category(::zeroclaw_log::EventCategory::Agent)
                                .with_attrs(::serde_json::json!({"thinking_level": level})),
                                "Thinking directive parsed"
                            );
                            (Some(level), remaining)
                        }
                        None => (None, user_input.clone()),
                    };
                let thinking_level = crate::agent::thinking::resolve_thinking_level(
                    thinking_directive,
                    None,
                    &agent.resolved.thinking,
                );
                let thinking_params = crate::agent::thinking::apply_thinking_level_with_config(
                    thinking_level,
                    &agent.resolved.thinking,
                );
                let turn_temperature: Option<f64> = temperature.map(|t| {
                    crate::agent::thinking::clamp_temperature(
                        t + thinking_params.temperature_adjustment,
                    )
                });

                if automatic_model_routing
                    && let Some(selection) = effort_turn_route(
                        &config,
                        agent.resolved.effort_routing.as_ref(),
                        &effective_input,
                    )?
                {
                    if provider_name != selection.model_provider
                        || model_name != selection.model
                        || active_effort_provider_refs.as_deref()
                            != Some(selection.allowed_provider_refs.as_ref())
                    {
                        let scoped_config = effort_scoped_provider_config(
                            &config,
                            selection.allowed_provider_refs.as_ref(),
                        );
                        model_provider =
                            capabilities.model_provider(&crate::composition::ProviderRequest {
                                config: &scoped_config,
                                agent_alias,
                                provider_ref: Some(&selection.model_provider),
                                model: Some(&selection.model),
                                principal: principal.as_ref(),
                            })?;
                        provider_name = selection.model_provider;
                        model_name = selection.model;
                        context_limits = config.resolved_context_limits_for_route(
                            agent_alias,
                            &provider_name,
                            &model_name,
                        );
                        turn_guard.set_model_route(provider_name.clone(), model_name.clone());
                    }
                    active_effort_provider_refs = Some(selection.allowed_provider_refs);
                }

                // Compute per-turn excluded MCP tools from tool_filter_groups
                // before the provider call; the system prompt is rebuilt from
                // this same set immediately before each attempt.
                let excluded_tools = {
                    let mut excluded = compute_excluded_mcp_tools(
                        &tools_registry,
                        &agent.resolved.tool_filter_groups,
                        &effective_input,
                        &mcp_tool_names,
                    );
                    merge_sop_step_exclusions(
                        &mut excluded,
                        &tools_registry,
                        activated_handle.as_ref(),
                        sop_step_scope.as_deref(),
                    );
                    excluded
                };

                let excluded_tool_names: HashSet<&str> =
                    excluded_tools.iter().map(String::as_str).collect();
                let runtime_capability_names = tools_registry
                    .iter()
                    .map(|tool| tool.name())
                    .filter(|name| !excluded_tool_names.contains(*name))
                    .collect::<Vec<_>>();
                if let Some(suggestion) = crate::ports::skills::skill_port()
                    .render_missing_skill_install_suggestion(
                        &effective_input,
                        &skills,
                        &runtime_capability_names,
                        &config.data_dir,
                        &config.skills.extra_registries,
                        config.skills.install_suggestions.enabled,
                    )
                {
                    final_output = suggestion;
                    if let Err(e) = zeroclaw_api::channel::Channel::send(
                        &*cli,
                        &zeroclaw_api::channel::SendMessage::new(
                            format!("\n{final_output}\n"),
                            "user",
                        ),
                    )
                    .await
                    {
                        eprintln!("\nError sending CLI response: {e}\n");
                    }
                    observer.record_event(&ObserverEvent::TurnComplete);
                    if let Some(sys_msg) = history.first_mut()
                        && sys_msg.role == "system"
                    {
                        sys_msg.content.clone_from(&base_system_prompt);
                    }
                    continue;
                }

                // Auto-save conversation turns (skip autonomous origins
                // and short/trivial or synthetic messages).
                if should_autosave_user_message(config.memory.auto_save, origin, &effective_input) {
                    let user_key = autosave_memory_key("user_msg");
                    let store_start = std::time::Instant::now();
                    let store_result = mem
                        .store(
                            &user_key,
                            &effective_input,
                            MemoryCategory::Conversation,
                            memory_session_id.as_deref(),
                        )
                        .await;
                    observer.record_event(&ObserverEvent::MemoryStore {
                        category: MemoryCategory::Conversation.to_string(),
                        backend: mem.name().to_string(),
                        duration: store_start.elapsed(),
                        success: store_result.is_ok(),
                        channel: Some(channel_name.to_string()),
                        agent_alias: Some(agent_alias.to_string()),
                        turn_id: Some(turn_id.clone()),
                    });
                }

                // Memory context is injected once in the engine, keyed on
                // the ingress origin (agent::memory_inject). Hardware RAG
                // stays site-built; the engine prepends the memory block
                // above it.
                let rag_limit = if eff_compact_context { 2 } else { 5 };
                let hw_context = hardware_rag
                    .as_ref()
                    .map(|r| {
                        build_hardware_context(
                            r,
                            &*observer,
                            &effective_input,
                            &board_names,
                            rag_limit,
                            TurnMeta {
                                parent_agent_alias: None,
                                agent_alias: Some(agent_alias),
                                turn_id: &turn_id,
                                channel_name,
                            },
                        )
                    })
                    .unwrap_or_default();
                let context = hw_context;
                let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %Z");
                let enriched = if context.is_empty() {
                    format!("[{now}] {effective_input}")
                } else {
                    format!("{context}[{now}] {effective_input}")
                };

                history.push(ChatMessage::user(&enriched));
                let execution_tree_budget = ExecutionTreeBudget::current()
                    .map(|budget| budget.child())
                    .or_else(|| {
                        ExecutionTreeBudget::from_limit(
                            agent.resolved.max_execution_tree_iterations,
                        )
                    });

                // Set up streaming channel so tool progress and response
                // content are printed progressively instead of buffered.
                let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(64);
                let content_was_streamed =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                let content_streamed_flag = content_was_streamed.clone();
                let is_tty = std::io::IsTerminal::is_terminal(&std::io::stderr());

                let consumer_handle = zeroclaw_spawn::spawn!(async move {
                    use std::io::Write;
                    while let Some(event) = delta_rx.recv().await {
                        match event {
                            StreamDelta::Lifecycle(_) => {}
                            StreamDelta::Status(text) => {
                                if is_tty {
                                    let _ = write!(std::io::stderr(), "\x1b[2m{text}\x1b[0m");
                                } else {
                                    let _ = write!(std::io::stderr(), "{text}");
                                }
                                let _ = std::io::stderr().flush();
                            }
                            StreamDelta::Text(text) => {
                                content_streamed_flag
                                    .store(true, std::sync::atomic::Ordering::Relaxed);
                                print!("{text}");
                                let _ = std::io::stdout().flush();
                            }
                            StreamDelta::FlushBarrier(ack) => {
                                // CLI prints deltas immediately; nothing is
                                // buffered, so release the barrier right away.
                                StreamDelta::ack_flush_barrier(&ack);
                            }
                            StreamDelta::Reasoning(_) => {}
                            tool_event @ (StreamDelta::ToolStart { .. }
                            | StreamDelta::ToolComplete { .. }) => {
                                if let Some(text) = tool_event.legacy_status() {
                                    if is_tty {
                                        let _ = write!(std::io::stderr(), "\x1b[2m{text}\x1b[0m");
                                    } else {
                                        eprint!("{text}");
                                    }
                                    let _ = std::io::stderr().flush();
                                }
                            }
                        }
                    }
                });

                // Ctrl+C cancels the in-flight turn instead of killing the process.
                let cancel_token = CancellationToken::new();
                let cancel_token_clone = cancel_token.clone();
                let ctrlc_handle = zeroclaw_spawn::spawn!(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        cancel_token_clone.cancel();
                    }
                });

                let response = zeroclaw_providers::multimodal::scope_ephemeral_images(Box::pin(async {
                let response = loop {
                    if let Some(sys_msg) = history.first_mut()
                        && sys_msg.role == "system"
                    {
                        sys_msg.content = build_system_prompt_for_turn(
                            &agent_workspace,
                            &model_name,
                            &tool_descs,
                            &deferred_section,
                            &skills,
                            Some(&agent.identity),
                            bootstrap_max_chars,
                            &risk_profile,
                            model_provider.as_ref(),
                            &tools_registry,
                            &excluded_tools,
                            activated_handle.as_ref(),
                            agent.resolved.strict_tool_parsing,
                            eff_prompt_injection_mode,
                            eff_compact_context,
                            eff_max_system_prompt_chars,
                            true,
                            config.channels.show_tool_calls,
                            thinking_params.system_prompt_prefix.as_deref(),
                            runtime.shell_profile().as_ref(),
                        )?;
                    }
                    match zeroclaw_api::NATIVE_THINKING_OVERRIDE
                        .scope(
                            thinking_params.native_thinking,
                            TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                                cost_tracking_context.clone(),
                                run_tool_call_loop(ToolLoop {
                                    exec: ResolvedAgentExecution::resolve(
                                        ResolvedModelAccess {
                                            model_provider: model_provider.as_ref(),
                                            provider_name: &provider_name,
                                            model: &model_name,
                                            dispatch_model: &model_name,
                                            temperature: turn_temperature,
                                        },
                                        ResolvedIo {
                                            tools_registry: &tools_registry,
                                            observer: observer.as_ref(),
                                            silent: true,
                                            approval: approval_manager.as_ref(),
                                            multimodal_config: &config.multimodal,
                                            config: Some(&config),
                                            hooks: None,
                                            activated_tools: activated_handle.as_ref(),
                                            model_switch_callback: None,
                                            receipt_generator: None,
                                            security: Some(security.as_ref()),
                                        },
                                        ResolvedRuntimeKnobs {
                                            max_tool_iterations: agent.resolved.max_tool_iterations,
                                            excluded_tools: &excluded_tools,
                                            dedup_exempt_tools: &agent
                                                .resolved
                                                .tool_call_dedup_exempt,
                                            pacing: &config.pacing,
                                            strict_tool_parsing: agent.resolved.strict_tool_parsing,
                                            parallel_tools: agent.resolved.parallel_tools,
                                            max_tool_result_chars: agent
                                                .resolved
                                                .max_tool_result_chars,
                                            keep_tool_context_turns: agent
                                                .resolved
                                                .keep_tool_context_turns,
                                            context_limits,
                                            context_limits_resolver: None,
                                            knobs: &LoopKnobs {
                                                provider_attempt_allowlist:
                                                    active_effort_provider_refs.clone(),
                                                summary_compaction:
                                                    SummaryCompaction::from_config(
                                                        &agent.resolved.context_compression,
                                                    ),
                                                ..LoopKnobs::default()
                                            },
                                        },
                                    ),
                                    history: &mut history,
                                    history_has_trim_breadcrumb:
                                        &mut history_has_trim_breadcrumb,
                                    injected_memory_preamble: &mut None,
                                    channel_name,
                                    channel_reply_target: None,
                                    cancellation_token: Some(cancel_token.clone()),
                                    on_delta: Some(delta_tx.clone()),
                                    shared_budget: execution_tree_budget.clone(),
                                    channel: None,
                                    collected_receipts: None,
                                    event_tx: None,
                                    steering: None,
                                    new_messages_out: None,
                                    image_cache: Some(crate::agent::turn::ToolLoopImageState {
                                        cache: &mut image_cache,
                                        provider_state: &mut provider_image_state,
                                    }),
                                    // Origin is threaded from the entry point;
                                    // source/transport/trust stay phase-1
                                    // placeholders until per-transport stamping.
                                    memory: Some(crate::agent::memory_inject::TurnMemory {
                                        handle: mem.as_ref(),
                                        query: effective_input.clone(),
                                        sessions: vec![memory_session_id.clone()],
                                        suppress: suppress_memory_inject,
                                        cfg: crate::agent::memory_inject::MemoryInjectConfig::from_memory_config(
                                            &config.memory,
                                            config.effective_memory_recall_limit(agent_alias),
                                        ),
                                    }),
                                    ingress: IngressContext::from_parts(
                                        origin,
                                        internal_principal.clone(),
                                    ),
                                    agent_alias: Some(agent_alias),
                                    parent_agent_alias: None,
                                    turn_id: &turn_id,
                                    served_route_sink: None,
                                    capability_binding: Some(&bound_capabilities),
                                    sop_reassembly: Some(sop_reassembly_over(
                                        &config,
                                        Some(&bound_capabilities),
                                        &mem,
                                    )),
                                }),
                            ),
                        )
                        .await
                    {
                        Ok(resp) => break resp,
                        Err(e) => {
                            if is_tool_loop_cancelled(&e) {
                                eprintln!("\n\x1b[2m(cancelled)\x1b[0m");
                                break String::new();
                            }
                            if let Some((new_model_provider, new_model)) =
                                is_model_switch_requested(&e)
                            {
                                ::zeroclaw_log::record!(
                                    INFO,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Migrate
                                    )
                                    .with_category(::zeroclaw_log::EventCategory::Provider),
                                    &format!(
                                        "Model switch requested, switching from {} {} to {} {}",
                                        provider_name, model_name, new_model_provider, new_model
                                    )
                                );

                                let switch_provider_config = active_effort_provider_refs
                                    .as_deref()
                                    .map(|allowed| effort_scoped_provider_config(&config, allowed));
                                let switch_provider_config =
                                    switch_provider_config.as_deref().unwrap_or(&config);
                                model_provider = Box::new(capabilities.providers.switched_model_provider(
                                    &crate::composition::ProviderRequest {
                                        config: switch_provider_config,
                                        agent_alias,
                                        provider_ref: Some(&new_model_provider),
                                        model: Some(&new_model),
                                        principal: principal.as_ref(),
                                    },
                                )?);

                                provider_name = new_model_provider;
                                model_name = new_model;
                                context_limits = config.resolved_context_limits_for_route(
                                    agent_alias,
                                    &provider_name,
                                    &model_name,
                                );

                                turn_guard
                                    .set_model_route(provider_name.clone(), model_name.clone());

                                continue;
                            }
                            // Context overflow recovery: drop oldest whole
                            // turns and retry. No summarization, no splicing.
                            if zeroclaw_providers::reliable::is_context_window_exceeded(&e) {
                                ::zeroclaw_log::record!(
                                    WARN,
                                    ::zeroclaw_log::Event::new(
                                        module_path!(),
                                        ::zeroclaw_log::Action::Retry
                                    )
                                    .with_category(::zeroclaw_log::EventCategory::Agent),
                                    "Context overflow in interactive loop, attempting recovery"
                                );
                                let taken = std::mem::take(&mut history);
                                let recovery_budget = interactive_context_recovery_budget(context_limits);
                                let crumb_present_before_recovery = history_has_trim_breadcrumb;
                                let result =
                                    crate::agent::history_trim::trim_to_recent_turns_with_crumb(
                                        taken,
                                        recovery_budget,
                                        crumb_present_before_recovery,
                                    );
                                if result.trimmed {
                                    let mut trimmed = result.history;
                                    // Owner-aware insertion: does not stack a
                                    // second marker when the existing
                                    // breadcrumb (protected from drop above)
                                    // is still present.
                                    history_has_trim_breadcrumb =
                                        crate::agent::history_trim::insert_breadcrumb_deduped(
                                            &mut trimmed,
                                            crumb_present_before_recovery,
                                        );
                                    history = trimmed;
                                    {
                                        let __zc_trim_span = ::zeroclaw_log::info_span!(
                                            target: "zeroclaw_log_internal_scope",
                                            "zeroclaw_scope",
                                            model = %model_name,
                                            model_provider = %provider_name,
                                        );
                                        let _zc_trim_guard = __zc_trim_span.entered();
                                        ::zeroclaw_log::record!(
                                            INFO,
                                            ::zeroclaw_log::Event::new(
                                                module_path!(),
                                                ::zeroclaw_log::Action::Retry
                                            )
                                            .with_category(::zeroclaw_log::EventCategory::Agent)
                                            .with_outcome(::zeroclaw_log::EventOutcome::Success)
                                            .with_attrs(::serde_json::json!({
                                                "dropped_messages": result.dropped_messages,
                                                "dropped_turns": result.dropped_turns,
                                                "kept_turns": result.kept_turns,
                                            })),
                                            "Context recovered via whole-turn trim, retrying turn"
                                        );
                                    }
                                    continue;
                                }
                                history = result.history;
                                let system_floor =
                                    crate::agent::history::estimate_system_floor_tokens(&history);
                                let floor_exceeds_budget = system_floor >= recovery_budget;
                                {
                                    let __zc_trim_span = ::zeroclaw_log::info_span!(
                                        target: "zeroclaw_log_internal_scope",
                                        "zeroclaw_scope",
                                        model = %model_name,
                                        model_provider = %provider_name,
                                    );
                                    let _zc_trim_guard = __zc_trim_span.entered();
                                    if floor_exceeds_budget {
                                        ::zeroclaw_log::record!(
                                            WARN,
                                            ::zeroclaw_log::Event::new(
                                                module_path!(),
                                                ::zeroclaw_log::Action::Fail
                                            )
                                            .with_category(::zeroclaw_log::EventCategory::Agent)
                                            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                            .with_attrs(::serde_json::json!({
                                                "system_floor": system_floor,
                                                "budget": recovery_budget,
                                                "error_key": "context_floor_exceeds_budget",
                                            })),
                                            crate::agent::history::context_floor_remediation(
                                                system_floor,
                                                recovery_budget,
                                            )
                                        );
                                    } else {
                                        ::zeroclaw_log::record!(
                                            WARN,
                                            ::zeroclaw_log::Event::new(
                                                module_path!(),
                                                ::zeroclaw_log::Action::Fail
                                            )
                                            .with_category(::zeroclaw_log::EventCategory::Agent)
                                            .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                                            "Context overflow but only one turn remains; cannot trim further"
                                        );
                                    }
                                }

                                if floor_exceeds_budget {
                                    eprintln!(
                                        "\nError: {e}\n{}\n",
                                        crate::agent::history::context_floor_remediation(
                                            system_floor,
                                            recovery_budget,
                                        )
                                    );
                                    break String::new();
                                }
                            }

                            let error = project_cli_terminal_completion_error(e);
                            eprintln!("\nError: {error}\n");
                            break String::new();
                        }
                    }
                };

                Ok::<String, anyhow::Error>(response)
                })).await?;

                // Clean up: stop the Ctrl+C listener and flush streaming events.
                ctrlc_handle.abort();
                drop(delta_tx);
                let _ = consumer_handle.await;

                final_output = response;
                if content_was_streamed.load(std::sync::atomic::Ordering::Relaxed) {
                    println!();
                } else if let Err(e) = zeroclaw_api::channel::Channel::send(
                    &*cli,
                    &zeroclaw_api::channel::SendMessage::new(format!("\n{final_output}\n"), "user"),
                )
                .await
                {
                    eprintln!("\nError sending CLI response: {e}\n");
                }
                observer.record_event(&ObserverEvent::TurnComplete);

                // Display context usage for this turn.
                if let Some(ref ctx) = cost_tracking_context {
                    let usage = ctx.snapshot_turn_usage();
                    let effective_input_tokens = usage.last_input_tokens;
                    if effective_input_tokens > 0 || usage.output_tokens > 0 {
                        let max_ctx = context_limits.model_context_window as u64;
                        let pct = if max_ctx > 0 {
                            (effective_input_tokens as f64 / max_ctx as f64 * 100.0).min(100.0)
                        } else {
                            0.0
                        };
                        let bar_width: usize = 16;
                        let filled = ((pct / 100.0) * bar_width as f64).round() as usize;
                        let empty = bar_width.saturating_sub(filled);
                        let bar = format!(
                            "[{}{}]",
                            "\u{2588}".repeat(filled),
                            "\u{2591}".repeat(empty)
                        );
                        let msg = if effective_input_tokens > 0 {
                            crate::i18n::get_required_cli_string_with_args(
                                "cli-agent-context-bar",
                                &[
                                    ("used", format_tokens(effective_input_tokens).as_str()),
                                    ("max", format_tokens(max_ctx).as_str()),
                                    ("bar", &bar),
                                    ("pct", format!("{:.0}", pct).as_str()),
                                ],
                            )
                        } else {
                            crate::i18n::get_required_cli_string_with_args(
                                "cli-agent-context-bar-unknown",
                                &[("max", format_tokens(max_ctx).as_str())],
                            )
                        };
                        eprintln!("\x1b[2m{}\x1b[0m", msg);
                    }
                }

                // Whole-turn retention limit as a safety net.
                trim_history(
                    &mut history,
                    eff_max_history_turns,
                    &mut history_has_trim_breadcrumb,
                );

                // Restore base system prompt after the per-turn tool framing
                // and optional thinking prefix have been applied.
                if let Some(sys_msg) = history.first_mut()
                    && sys_msg.role == "system"
                {
                    sys_msg.content.clone_from(&base_system_prompt);
                }

                if let Some(path) = session_state_file.as_deref() {
                    save_interactive_session_history_with_crumb(
                        path,
                        &history,
                        history_has_trim_breadcrumb,
                    )?;
                }
            }
        }

        let tokens_used = cost_tracking_context.as_ref().and_then(|ctx| {
            let usage = ctx.snapshot_turn_usage();
            (usage.input_tokens > 0 || usage.output_tokens > 0).then_some(
                zeroclaw_api::observability_traits::TurnTokenUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                },
            )
        });
        turn_guard.set_model_route(provider_name.clone(), model_name.clone());
        turn_guard.set_usage(tokens_used, None);
        turn_guard.finish();

        Ok(final_output)
    };
    // Keep tracing wrappers out of the concrete turn future's Send proof.
    let __zc_body: std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String>> + Send + '_>,
    > = Box::pin(__zc_body);
    // This CLI/cron/subturn entry does not own a durable primary Chat turn.
    // Inline callers (notably cron_run) can inherit the parent task's session
    // locals, so deny attachment access here rather than relying on spawning.
    // Their independent transcript must also withhold the parent turn's
    // attachment-bearing protocol variants, preserving its own system prompt.
    // Forwarding access would also require deliberately propagating exact child
    // approval and privacy guarantees; that is outside the bounded proposal.
    crate::agent::turn::without_attachment_protocol_prompts(Box::pin(
        zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED.scope(
            false,
            zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
                .scope(links, __zc_body)
                .instrument(__zc_scope_span)
                .instrument(__zc_attribution_span),
        ),
    ))
    .await
}

/// Process a single message through the full agent (with tools, peripherals, memory).
/// Used by channels (Telegram, Discord, etc.) to enable hardware and tool use.
pub async fn process_message(
    config: Config,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
    internal_principal: Option<zeroclaw_api::ingress::InternalPrincipal>,
) -> Result<String> {
    process_message_shared(
        Arc::new(config),
        agent_alias,
        message,
        session_id,
        origin,
        internal_principal,
    )
    .await
}

/// Shared-snapshot implementation for callers that already own the canonical
/// config behind an [`Arc`]. Keeping that allocation through the whole turn
/// avoids placing or cloning the large [`Config`] value in detached task
/// futures.
///
/// Compatibility adapter over the config-backed capabilities. Returns the
/// inner future directly, for the same recursion-limit reason as [`run`].
pub(crate) fn process_message_shared<'a>(
    config: Arc<Config>,
    agent_alias: &'a str,
    message: &'a str,
    session_id: Option<&'a str>,
    origin: TurnOrigin,
    internal_principal: Option<zeroclaw_api::ingress::InternalPrincipal>,
) -> impl std::future::Future<Output = Result<String>> + 'a {
    process_message_inner(
        config,
        None,
        None,
        None,
        agent_alias,
        message,
        session_id,
        IngressContext::from_parts(origin, internal_principal),
        None,
        Vec::new(),
    )
}

/// Process a single message with supplied capabilities: the provider, the
/// agent's memory, the observer and any source-supplied tools come from
/// `capabilities`, and `principal` reaches the provider source.
/// `internal_principal` is the in-process sender's envelope, as for
/// [`process_message`].
#[allow(clippy::too_many_arguments)]
pub fn process_message_with_capabilities<'a>(
    config: Arc<Config>,
    capabilities: RuntimeCapabilities,
    principal: Option<PrincipalId>,
    agent_alias: &'a str,
    message: &'a str,
    session_id: Option<&'a str>,
    origin: TurnOrigin,
    internal_principal: Option<zeroclaw_api::ingress::InternalPrincipal>,
) -> impl std::future::Future<Output = Result<String>> + 'a {
    process_message_inner(
        config,
        None,
        Some(capabilities),
        principal,
        agent_alias,
        message,
        session_id,
        IngressContext::from_parts(origin, internal_principal),
        None,
        Vec::new(),
    )
}

/// [`process_message_with_capabilities`] that also keeps the daemon's live
/// tool-policy source, for in-process callers that hold one.
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_message_shared_with_capabilities<'a>(
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    capabilities: RuntimeCapabilities,
    principal: Option<PrincipalId>,
    agent_alias: &'a str,
    message: &'a str,
    session_id: Option<&'a str>,
    origin: TurnOrigin,
    execution_admission: Option<AgentExecutionAdmission>,
    internal_principal: Option<zeroclaw_api::ingress::InternalPrincipal>,
) -> impl std::future::Future<Output = Result<String>> + 'a {
    process_message_inner(
        config,
        live_config,
        Some(capabilities),
        principal,
        agent_alias,
        message,
        session_id,
        IngressContext::from_parts(origin, internal_principal),
        execution_admission,
        Vec::new(),
    )
}

/// Process a message after admitting its target through the daemon-owned
/// authority. The plain process-message path remains for callers without
/// managed lifecycle state.
pub async fn process_message_with_capability(
    config: Config,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
    execution_capability: Option<AgentExecutionCapability>,
) -> Result<String> {
    let execution_admission = execution_capability
        .as_ref()
        .map(|capability| capability.admit(agent_alias))
        .transpose()?;
    process_message_with_admission(
        config,
        agent_alias,
        message,
        session_id,
        origin,
        execution_admission,
    )
    .await
}

/// Process a message with a lease admitted by the caller. Detached producers
/// use this form so the original admission remains owned through delivery and
/// any caller-side persistence instead of being reacquired from a stale input.
pub async fn process_message_with_admission(
    config: Config,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
    execution_admission: Option<AgentExecutionAdmission>,
) -> Result<String> {
    process_message_shared_with_admission(
        Arc::new(config),
        agent_alias,
        message,
        session_id,
        origin,
        execution_admission,
    )
    .await
}

/// Keep the admitted snapshot shared through detached work instead of cloning
/// the large config onto each caller's stack.
pub(crate) async fn process_message_shared_with_admission(
    config: Arc<Config>,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
    execution_admission: Option<AgentExecutionAdmission>,
) -> Result<String> {
    process_message_shared_with_live_config_and_admission(
        config,
        None,
        agent_alias,
        message,
        session_id,
        origin,
        execution_admission,
    )
    .await
}

pub(crate) async fn process_message_shared_with_live_config_and_admission(
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
    execution_admission: Option<AgentExecutionAdmission>,
) -> Result<String> {
    process_message_shared_with_live_config_and_admission_and_principal(
        config,
        live_config,
        agent_alias,
        message,
        session_id,
        origin,
        execution_admission,
        None,
    )
    .await
}

pub(crate) async fn process_message_shared_with_live_config_and_admission_and_principal(
    config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
    execution_admission: Option<AgentExecutionAdmission>,
    internal_principal: Option<zeroclaw_api::ingress::InternalPrincipal>,
) -> Result<String> {
    process_message_inner(
        Arc::clone(&config),
        live_config,
        None,
        None,
        agent_alias,
        message,
        session_id,
        IngressContext::from_parts(origin, internal_principal),
        execution_admission,
        Vec::new(),
    )
    .await
}

/// Process a single message while preserving the daemon/gateway's live config
/// source for tools that resolve security policy at execution time.
pub async fn process_message_with_live_config(
    config: Config,
    live_config: zeroclaw_config::live::LiveConfigHandle,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
) -> Result<String> {
    process_message_with_live_config_and_admission(
        config,
        live_config,
        agent_alias,
        message,
        session_id,
        origin,
        None,
    )
    .await
}

pub async fn process_message_with_live_config_and_admission(
    config: Config,
    live_config: zeroclaw_config::live::LiveConfigHandle,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    origin: TurnOrigin,
    execution_admission: Option<AgentExecutionAdmission>,
) -> Result<String> {
    process_message_inner(
        Arc::new(config),
        Some(live_config),
        None,
        None,
        agent_alias,
        message,
        session_id,
        IngressContext::from_origin(origin),
        execution_admission,
        Vec::new(),
    )
    .await
}

/// [`process_message_with_live_config_and_admission`] that seeds the turn with a
/// caller-supplied prior transcript (gateway webhook / dashboard resume) so the
/// provider sees earlier turns instead of a one-shot prompt. The caller stamps
/// `ingress`, because only it knows who wrote `message`.
pub async fn process_message_with_live_config_and_admission_and_history(
    config: Config,
    live_config: zeroclaw_config::live::LiveConfigHandle,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    ingress: IngressContext,
    execution_admission: Option<AgentExecutionAdmission>,
    prior_history: Vec<ChatMessage>,
) -> Result<String> {
    process_message_inner(
        Arc::new(config),
        Some(live_config),
        None,
        None,
        agent_alias,
        message,
        session_id,
        ingress,
        execution_admission,
        prior_history,
    )
    .await
}

/// One message turn with supplied sources, lifecycle admission and sender provenance.
#[allow(clippy::too_many_arguments)]
async fn process_message_inner(
    mut config: Arc<Config>,
    live_config: Option<zeroclaw_config::live::LiveConfigHandle>,
    capabilities: Option<RuntimeCapabilities>,
    principal: Option<PrincipalId>,
    agent_alias: &str,
    message: &str,
    session_id: Option<&str>,
    ingress: IngressContext,
    execution_admission: Option<AgentExecutionAdmission>,
    prior_history: Vec<ChatMessage>,
) -> Result<String> {
    use ::zeroclaw_log::Instrument;
    if let Some(admission) = execution_admission.as_ref() {
        admission.revalidate()?;
        anyhow::ensure!(
            admission.alias() == agent_alias,
            "agent execution admission alias changed during construction"
        );
        config = admission.config();
    }
    let capabilities = capabilities.unwrap_or_else(|| RuntimeCapabilities::config_backed(&config));
    let execution_capability = execution_admission
        .as_ref()
        .map(AgentExecutionAdmission::capability);
    let live_config = live_config.or_else(|| {
        execution_capability
            .as_ref()
            .map(AgentExecutionCapability::config_handle)
    });
    let agent = resolved_agent_for_turn(&config, agent_alias)?;
    crate::agent::thinking::validate_thinking_config(&agent.resolved.thinking);
    let risk_profile = config
        .risk_profile_for_agent(agent_alias)
        .with_context(|| {
            format!(
                "agents.{agent_alias}.risk_profile does not name a configured risk_profiles entry"
            )
        })?
        .clone();
    let memory_composite = {
        use zeroclaw_config::multi_agent::MemoryBackendKind;
        match agent.memory.backend {
            MemoryBackendKind::Markdown => format!("markdown.{agent_alias}"),
            MemoryBackendKind::None => "none".to_string(),
            _ => {
                let raw = config.memory.backend.trim();
                if raw.is_empty() || raw.eq_ignore_ascii_case("none") {
                    "none".to_string()
                } else {
                    let (kind, alias) = raw.split_once('.').unwrap_or((raw, "default"));
                    format!("{kind}.{alias}")
                }
            }
        }
    };
    let __zc_alias = agent_alias.to_string();
    let __zc_message = message.to_string();
    let __zc_session_id = session_id.map(str::to_string);
    let __zc_attribution_span =
        ::zeroclaw_log::attribution_span!(&crate::agent::AgentAttribution(__zc_alias.as_str()));
    // The scope span must record the attribution span as its parent: the
    // log layer walks recorded span parents (leaf→root), so a span merely
    // `.instrument()`ed around the body is invisible to events emitted
    // under this scope span — `agent_alias` would be lost on every event
    // in the body (tool/provider records included).
    let __zc_scope_span = ::zeroclaw_log::info_span!(
        target: "zeroclaw_log_internal_scope",
        parent: &__zc_attribution_span,
        "zeroclaw_scope",
        risk_profile = %agent.risk_profile,
        runtime_profile = %agent.runtime_profile,
        memory_namespace = %memory_composite,
    );
    let __zc_body = async move {
        let _execution_admission = execution_admission;
        let agent_alias: &str = __zc_alias.as_str();
        let message: &str = __zc_message.as_str();
        let session_id: Option<&str> = __zc_session_id.as_deref();

        // ── Effective per-agent runtime tunables ──────────────────────
        // Profile values (when set) override the agent's inline fields.
        // See `Config::resolved_agent_config` for precedence rules.
        let eff_compact_context = agent.resolved.compact_context;
        let eff_max_system_prompt_chars = agent.resolved.max_system_prompt_chars;
        let eff_prompt_injection_mode = agent.resolved.prompt_injection_mode;

        let observer: Arc<dyn Observer> = Arc::clone(&capabilities.observer);
        // What operations started inside this turn inherit: a spawned
        // sub-agent, a delegate, a peer turn, a cross-agent SOP step.
        let bound_capabilities = crate::composition::BoundCapabilities {
            capabilities: capabilities.clone(),
            principal: principal.clone(),
        };
        let runtime: Arc<dyn platform::RuntimeAdapter> =
            Arc::from(platform::create_runtime(&config.runtime)?);
        let security = Arc::new(SecurityPolicy::for_agent(&config, agent_alias)?);
        let (provider_name, provider_alias, agent_model_provider) = match config
            .resolved_model_provider_for_agent(agent_alias)
        {
            Some(resolved) => (resolved.0, resolved.1.to_string(), Some(resolved.2.clone())),
            None => {
                let agent_ref = agent.model_provider.as_str();
                if !agent_ref.is_empty() {
                    anyhow::bail!(
                        "agents.{agent_alias}.model_provider = \"{agent_ref}\" does not resolve to \
                     a configured [providers.models.<type>.<alias>] entry"
                    );
                }
                anyhow::bail!(
                    "agents.{agent_alias}.model_provider is empty \u{2014} set it to a configured \
                 \"<type>.<alias>\" (e.g. \"anthropic.{agent_alias}\")"
                );
            }
        };
        let approval_manager = ApprovalManager::for_non_interactive(&risk_profile);
        let mem: Arc<dyn Memory> = capabilities.agent_memory(&config, agent_alias).await?;

        let tool_config = Arc::clone(&config);
        let tool_request = crate::composition::ToolRequest {
            config: &tool_config,
            agent_alias,
            security: &security,
            runtime: &runtime,
            memory: &mem,
        };
        let selected_recipe = capabilities.tools.native_recipe(&tool_request)?;
        let construction = if selected_recipe.is_some() {
            crate::composition::RegistryConstruction::NativeCompat
        } else {
            crate::composition::RegistryConstruction::SuppliedOnly
        };
        let (sop_engine, sop_audit) = if construction
            == crate::composition::RegistryConstruction::NativeCompat
            && config.sop.runtime_enabled()
        {
            match crate::ports::sop::sop_port().build_sop_engine(
                &config,
                Arc::clone(&mem),
                execution_capability.clone(),
            ) {
                Some((engine, audit)) => (Some(engine), Some(audit)),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let all_tools_result_pm = match selected_recipe {
            Some(recipe) => recipe(crate::composition::NativeRecipeInputs {
                request: &tool_request,
                workspace_dir: &config.data_dir,
                canvas_store: None,
                is_subagent_caller: false,
                forwarded_environment: None,
                sop_engine,
                sop_audit,
                live_config: live_config.clone(),
                execution_capability: execution_capability.clone(),
                acp_sessions: None,
            })?,
            None => tools::supplied_registry_base()?,
        };
        let crate::composition::PreparedRegistry {
            built: all_tools_result_pm,
            construction,
            supplied_tail,
        } = capabilities.prepare_registry(
            all_tools_result_pm,
            construction,
            &tool_request,
            principal.as_ref(),
        )?;
        let skills = if construction == crate::composition::RegistryConstruction::NativeCompat {
            crate::ports::skills::skill_port().load_skills_for_agent(&config, agent_alias)
        } else {
            Vec::new()
        };
        let assembled = scoped::ScopedToolRegistry::assemble_prepared(
            scoped::ScopedAssembly {
                config: &config,
                agent_alias,
                security: &security,
                built: all_tools_result_pm,
                skills: &skills,
                runtime: runtime.clone(),
                caller_allowed: None,
                connect_mcp: true,
                connect_peripherals: true,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: true,
                // `process_message` is the channel/orchestrator live-chat path;
                // it has no cross-turn reuse contract, so the per-call
                // `connect_all` path inside `assemble` is the correct choice.
                // The daemon heartbeat worker — the only caller that has a
                // reuse contract — passes its own `mcp_registry` through
                // `agent::run` (`AgentRunOverrides::mcp_registry`).
                mcp_registry: None,
            },
            construction,
            supplied_tail,
        )
        .await;
        // process_message injects one combined MCP prompt block: deferred tool-search
        // listing + pinned resources, composed by the harness. `mut` because the
        // text-tool prompt policy below may clear it for a non-native strict target.
        let mut deferred_section = assembled.combined_mcp_prompt_section();
        let scoped::ScopedAssembled {
            registry,
            delegate_handle: _,
            ask_user_handle,
            reaction_handle,
            poll_handle,
            escalate_handle,
            channel_room_handle,
            activated_handle: activated_handle_pm,
            mcp_tool_names: mcp_tool_names_pm,
            ..
        } = assembled;
        // Stays sealed: `agent_turn_with_sop_reassembly` now takes
        // `&ScopedToolRegistry`; leaf uses coerce via `Deref`.
        let tools_registry = registry;

        // Populate all channel-driven tool handles from the registered factory.
        let count = seed_channel_handles(
            &config,
            agent_alias,
            &ask_user_handle,
            &channel_room_handle,
            &reaction_handle,
            &poll_handle,
            &escalate_handle,
        );
        if count > 0 {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Register)
                    .with_category(::zeroclaw_log::EventCategory::Channel)
                    .with_attrs(::serde_json::json!({"count": count})),
                &format!("Registered {} channel(s) for process_message agent", count),
            );
        }

        let mut model_name = match agent_model_provider
            .as_ref()
            .and_then(|e| e.model.as_deref())
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            Some(m) => m.to_string(),
            None => anyhow::bail!(
                "agents.{agent_alias}.model_provider resolves to a model_provider entry with no \
             `model` set. Configure [providers.models.{provider_name}.<alias>] model = \"...\"."
            ),
        };
        let mut model_provider_ref = format!("{provider_name}.{provider_alias}");
        let mut effort_provider_config = None;
        let mut effort_provider_refs: Option<Arc<HashSet<String>>> = None;
        let effective_message = crate::agent::thinking::strip_thinking_directive(message);
        if let Some(selection) = effort_turn_route(
            &config,
            agent.resolved.effort_routing.as_ref(),
            effective_message.as_ref(),
        )? {
            model_provider_ref = selection.model_provider;
            model_name = selection.model;
            effort_provider_config = Some(effort_scoped_provider_config(
                &config,
                selection.allowed_provider_refs.as_ref(),
            ));
            effort_provider_refs = Some(selection.allowed_provider_refs);
        }
        // Without an effort route the source resolves the agent's own provider;
        // with one, it receives the selected route and the route-scoped config.
        let provider_config = effort_provider_config.as_deref().unwrap_or(&config);
        let model_provider: Box<dyn ModelProvider> =
            capabilities.model_provider(&crate::composition::ProviderRequest {
                config: provider_config,
                agent_alias,
                provider_ref: effort_provider_refs
                    .as_ref()
                    .map(|_| model_provider_ref.as_str()),
                model: Some(&model_name),
                principal: principal.as_ref(),
            })?;

        // Datasheet context describes native peripheral tools, so a
        // supplied-only registry does not get it.
        let hardware_rag: Option<crate::rag::HardwareRag> = config
            .peripherals
            .datasheet_dir
            .as_ref()
            .filter(|_| construction == crate::composition::RegistryConstruction::NativeCompat)
            .filter(|d| !d.trim().is_empty())
            .map(|dir| crate::rag::HardwareRag::load(&config.data_dir, dir.trim()))
            .and_then(Result::ok)
            .filter(|r: &crate::rag::HardwareRag| !r.is_empty());
        let board_names: Vec<String> = config
            .peripherals
            .boards
            .iter()
            .map(|b| b.board.clone())
            .collect();

        // ── Initialize locale-aware tool descriptions ──────────────────
        let _i18n_locale = config
            .locale
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(crate::i18n::detect_locale);

        let mut tool_descs: Vec<(&str, &str)> = vec![
            ("shell", "Execute terminal commands."),
            ("file_read", "Read file contents."),
            ("file_write", "Write file contents."),
            ("memory_store", "Save to memory."),
            ("memory_recall", "Search memory."),
            ("memory_forget", "Delete a memory entry."),
            (
                "model_routing_config",
                "Configure default model, scenario routing, and delegate agents.",
            ),
            ("screenshot", "Capture a screenshot."),
            ("image_info", "Read image metadata."),
            (
                "read_image",
                crate::i18n::get_tool_description("read_image")
                    .unwrap_or("Load a png, jpeg, webp, gif, or tiff into visual context."),
            ),
        ];
        if crate::ports::skills::skill_port()
            .skills_require_read_tool(&skills, eff_prompt_injection_mode)
        {
            tool_descs.push((
                "read_skill",
                "Load the full source for an available skill by name.",
            ));
        }
        if config.browser.enabled {
            tool_descs.push(("browser_open", "Open approved URLs in browser."));
        }
        if crate::tools::composio_tool_available(&config) {
            tool_descs.push(("composio", "Execute actions on 1000+ apps via Composio."));
        }
        tool_descs.push((
            "channel_room",
            "Create channel rooms and invite users through active channels.",
        ));
        if config.peripherals.enabled && !config.peripherals.boards.is_empty() {
            tool_descs.push(("gpio_read", "Read GPIO pin value on connected hardware."));
            tool_descs.push((
                "gpio_write",
                "Set GPIO pin high or low on connected hardware.",
            ));
            tool_descs.push((
            "arduino_upload",
            "Upload Arduino sketch. Use for 'make a heart', custom patterns. You write full .ino code; ZeroClaw uploads it.",
        ));
            tool_descs.push((
            "hardware_memory_map",
            "Return flash and RAM address ranges. Use when user asks for memory addresses or memory map.",
        ));
            tool_descs.push((
            "hardware_board_info",
            "Return full board info (chip, architecture, memory map). Use when user asks for board info, what board, connected hardware, or chip info.",
        ));
            tool_descs.push((
            "hardware_memory_read",
            "Read actual memory/register values from Nucleo. Use when user asks to read registers, read memory, dump lower memory 0-126, or give address and value.",
        ));
            tool_descs.push((
            "hardware_capabilities",
            "Query connected hardware for reported GPIO pins and LED pin. Use when user asks what pins are available.",
        ));
        }

        let effective_message_for_filter =
            crate::agent::thinking::strip_thinking_directive(message);
        let mut excluded_tools = compute_excluded_mcp_tools(
            &tools_registry,
            &agent.resolved.tool_filter_groups,
            effective_message_for_filter.as_ref(),
            &mcp_tool_names_pm,
        );
        {
            let active_profile = &risk_profile;
            if active_profile.level != AutonomyLevel::Full {
                excluded_tools.extend(active_profile.excluded_tools.iter().cloned());
            }
        }

        // Filter tool descriptions to match the effective set.
        tool_descs.retain(|(name, _)| !excluded_tools.iter().any(|ex| ex == name));

        // Derive effective tool names from the filtered set so prompt builders
        // and channel target guards see the correct state.
        let effective_tool_names: HashSet<&str> = tools_registry
            .iter()
            .map(|tool| tool.name())
            .filter(|name| !excluded_tools.iter().any(|ex| ex == *name))
            .collect();
        let builtin_discovery = activated_handle_pm
            .as_ref()
            .filter(|_| effective_tool_names.contains("tool_search"));
        let hidden_builtin_names = builtin_discovery.map_or_else(HashSet::new, |state| {
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hidden_builtin_names()
        });
        let prompt_tool_names: HashSet<&str> = effective_tool_names
            .iter()
            .copied()
            .filter(|name| !hidden_builtin_names.contains(*name))
            .collect();
        tool_descs.retain(|(name, _)| prompt_tool_names.contains(name));
        if let Some(state) = builtin_discovery {
            deferred_section.push_str(
                &state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .deferred_builtin_prompt_section_filtered(|name| {
                        effective_tool_names.contains(name)
                    }),
            );
        }

        let bootstrap_max_chars = if eff_compact_context {
            Some(crate::agent::system_prompt::COMPACT_BOOTSTRAP_MAX_CHARS)
        } else {
            None
        };
        let native_tools = model_provider
            .capabilities_for_model(&model_name)
            .native_tool_calling;
        let native_tool_specs_present = native_tool_specs_present_for_turn(
            model_provider.as_ref(),
            &model_name,
            &tools_registry,
            &excluded_tools,
            activated_handle_pm.as_ref(),
        )?;
        let expose_text_tool_protocol = apply_text_tool_prompt_policy(
            native_tools,
            agent.resolved.strict_tool_parsing,
            &mut tool_descs,
            &mut deferred_section,
        );
        let skill_tools_protocol_exposed = expose_text_tool_protocol || native_tool_specs_present;
        let agent_workspace = config.agent_workspace_dir(agent_alias);
        let mut system_prompt =
            crate::agent::system_prompt::build_system_prompt_with_mode_and_effective_tools(
                &agent_workspace,
                &model_name,
                &tool_descs,
                |name| skill_tools_protocol_exposed && prompt_tool_names.contains(name),
                &skills,
                Some(&agent.identity),
                bootstrap_max_chars,
                Some(&risk_profile),
                native_tool_specs_present,
                eff_prompt_injection_mode,
                eff_compact_context,
                0,
                false,
                config.channels.show_tool_calls,
                runtime.shell_profile().as_ref(),
            );
        if expose_text_tool_protocol {
            system_prompt.push_str(&build_tool_instructions_for_names(
                &tools_registry,
                &prompt_tool_names,
            ));
        }
        if !deferred_section.is_empty() {
            system_prompt.push('\n');
            system_prompt.push_str(&deferred_section);
        }

        // ── Parse thinking directive from user message ─────────────
        let (thinking_directive, effective_message) =
            match crate::agent::thinking::parse_thinking_directive(message) {
                Some((level, remaining)) => {
                    ::zeroclaw_log::record!(
                        INFO,
                        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                            .with_category(::zeroclaw_log::EventCategory::Agent)
                            .with_attrs(::serde_json::json!({"thinking_level": level})),
                        "Thinking directive parsed from message"
                    );
                    (Some(level), remaining)
                }
                None => (None, message.to_string()),
            };
        let thinking_level = crate::agent::thinking::resolve_thinking_level(
            thinking_directive,
            None,
            &agent.resolved.thinking,
        );
        let thinking_params = crate::agent::thinking::apply_thinking_level_with_config(
            thinking_level,
            &agent.resolved.thinking,
        );
        let effective_temperature: Option<f64> = agent_model_provider
            .as_ref()
            .and_then(|e| e.temperature)
            .map(|t| {
                crate::agent::thinking::clamp_temperature(
                    t + thinking_params.temperature_adjustment,
                )
            });

        // Prepend thinking system prompt prefix when present.
        if let Some(ref prefix) = thinking_params.system_prompt_prefix {
            system_prompt = format!("{prefix}\n\n{system_prompt}");
        }
        system_prompt = crate::agent::system_prompt::finalize_system_prompt(
            system_prompt,
            eff_max_system_prompt_chars,
        );

        let effective_msg_ref = effective_message.as_str();
        let runtime_capability_names: Vec<&str> = effective_tool_names.iter().copied().collect();
        if let Some(suggestion) = crate::ports::skills::skill_port()
            .render_missing_skill_install_suggestion(
                effective_msg_ref,
                &skills,
                &runtime_capability_names,
                &config.data_dir,
                &config.skills.extra_registries,
                config.skills.install_suggestions.enabled,
            )
        {
            return Ok(suggestion);
        }

        // Memory context is injected once in the engine, keyed on the ingress
        // origin (agent::memory_inject); recall is scoped to this entry's
        // session_id. Hardware RAG stays site-built; the engine prepends the
        // memory block above it.
        // Pre-mint the turn id so the pre-turn RAG retrieval and the
        // agent_turn bracket share one correlation id. The RAG span stays a
        // root span (it runs before AgentStart) but carries the matching
        // zeroclaw.turn_id attribute; nesting it is a tracked follow-up.
        let turn_id = uuid::Uuid::new_v4().to_string();
        let rag_limit = if eff_compact_context { 2 } else { 5 };
        let hw_context = hardware_rag
            .as_ref()
            .map(|r| {
                build_hardware_context(
                    r,
                    &*observer,
                    effective_msg_ref,
                    &board_names,
                    rag_limit,
                    TurnMeta {
                        parent_agent_alias: None,
                        agent_alias: Some(agent_alias),
                        turn_id: &turn_id,
                        channel_name: "daemon",
                    },
                )
            })
            .unwrap_or_default();
        let context = hw_context;
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S %Z");
        let enriched = if context.is_empty() {
            format!("[{now}] {effective_message}")
        } else {
            format!("{context}[{now}] {effective_message}")
        };

        let mut history = Vec::with_capacity(prior_history.len() + 2);
        // A restored webhook/gateway transcript may already carry the synthetic
        // trim breadcrumb as its leading message (the durable transcript has no
        // system rows), so derive provenance from it exactly like the
        // orchestrator's hydration does. A fresh (no-prior) turn stays one-shot
        // with no crumb.
        let mut history_has_trim_breadcrumb = prior_history.first().is_some_and(|first| {
            first.role == "user"
                && crate::agent::history::is_history_trim_breadcrumb_text(&first.content)
        });
        history.push(ChatMessage::system(&system_prompt));
        history.extend(prior_history);
        history.push(ChatMessage::user(&enriched));
        let mut excluded_tools = compute_excluded_mcp_tools(
            &tools_registry,
            &agent.resolved.tool_filter_groups,
            effective_msg_ref,
            &mcp_tool_names_pm,
        );
        {
            let active_profile = &risk_profile;
            if active_profile.level != AutonomyLevel::Full {
                excluded_tools.extend(active_profile.excluded_tools.iter().cloned());
            }
        }

        let routed_approval_channel = risk_profile.approval_route.as_ref().and_then(|route| {
            live_approval_channel_registry(&config).map(|handles| {
                crate::agent::agent::RoutedApprovalChannel::new(handles, route.clone())
            })
        });
        let routed_approval_channel_ref = routed_approval_channel
            .as_ref()
            .map(|c| c as &dyn zeroclaw_api::channel::Channel);

        zeroclaw_api::NATIVE_THINKING_OVERRIDE
            .scope(
                thinking_params.native_thinking,
                agent_turn_with_sop_reassembly(
                    Some(&config),
                    model_provider.as_ref(),
                    &mut history,
                    &mut history_has_trim_breadcrumb,
                    &mut None,
                    &tools_registry,
                    observer.as_ref(),
                    &model_provider_ref,
                    &model_name,
                    effective_temperature,
                    true,
                    "daemon",
                    None,
                    &config.multimodal,
                    agent.resolved.max_tool_iterations,
                    Some(&approval_manager),
                    // The same policy Arc that assembled this turn's scoped
                    // tools, so the no-vision image-marker gate reads the
                    // exact ledger the file tools enforce.
                    Some(&security),
                    effort_provider_refs.clone(),
                    &excluded_tools,
                    &agent.resolved.tool_call_dedup_exempt,
                    activated_handle_pm.as_ref(),
                    None,
                    agent.resolved.strict_tool_parsing,
                    agent.resolved.parallel_tools,
                    agent.resolved.max_tool_result_chars,
                    agent.resolved.keep_tool_context_turns,
                    config
                        .resolved_context_limits_for_route(
                            agent_alias,
                            &model_provider_ref,
                            &model_name,
                        )
                        .context_token_budget,
                    // Cross-channel HITL: a route-only approval bridge when the
                    // profile sets `approval_route` and channels are live, else
                    // `None` (today's channel-less auto-deny). See above.
                    routed_approval_channel_ref,
                    ingress,
                    Some(crate::agent::memory_inject::TurnMemory {
                        handle: mem.as_ref(),
                        query: effective_message.clone(),
                        sessions: vec![session_id.map(str::to_string)],
                        suppress: false,
                        cfg: crate::agent::memory_inject::MemoryInjectConfig::from_memory_config(
                            &config.memory,
                            config.effective_memory_recall_limit(agent_alias),
                        ),
                    }),
                    Some(agent_alias),
                    Some(&turn_id),
                    Some(SopStepReassembly {
                        config: &config,
                        capabilities: Some(&bound_capabilities),
                        live_config,
                        memory_owner: mem.principal_scope(),
                    }),
                    Some(&bound_capabilities),
                ),
            )
            .await
    };
    __zc_body
        .instrument(__zc_scope_span)
        .instrument(__zc_attribution_span)
        .await
}

#[cfg(test)]
mod tests {
    /// A run over an owner's plane re-assembles its SOP steps under that
    /// owner; a run over shared memory carries none.
    #[test]
    fn a_runs_sop_steps_reassemble_under_the_owner_of_its_memory() {
        use zeroclaw_api::memory_traits::PrincipalScope;
        let config = Config::default();
        let shared: Arc<dyn Memory> = Arc::new(zeroclaw_memory::NoneMemory::new("none"));
        assert!(
            super::sop_reassembly_over(&config, None, &shared)
                .memory_owner
                .is_none()
        );
        let scope = PrincipalScope::new("user:alice").with_agent(Some("alpha".to_string()));
        let routed: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            shared,
            scope.clone(),
        ));
        assert_eq!(
            super::sop_reassembly_over(&config, None, &routed).memory_owner,
            Some(scope)
        );
    }

    use super::{
        apply_text_tool_prompt_policy, effort_scoped_provider_config, effort_turn_route,
        estimate_history_tokens, load_interactive_session_history, make_query_summary,
        maybe_inject_channel_delivery_defaults, save_interactive_session_history,
        seed_channel_handles, truncate_tool_result,
    };

    #[test]
    fn effort_turn_route_limits_local_and_cloud_provider_attempts() {
        use zeroclaw_config::scattered_types::{CloudEscalationPolicy, EffortRoutingConfig};
        use zeroclaw_config::schema::{Config, ModelRouteConfig};

        let mut config = Config::default();
        config
            .providers
            .models
            .ensure("custom", "local")
            .unwrap()
            .fallback
            .push(zeroclaw_config::providers::ModelProviderRef::new(
                "custom.cloud",
            ));
        config.providers.models.ensure("custom", "cloud").unwrap();
        config.model_routes = vec![
            ModelRouteConfig {
                hint: "local".into(),
                model_provider: "custom.local".into(),
                model: "small".into(),
                api_key: None,
            },
            ModelRouteConfig {
                hint: "cloud".into(),
                model_provider: "custom.cloud".into(),
                model: "large".into(),
                api_key: None,
            },
        ];
        let policy = EffortRoutingConfig {
            local_hint: "local".into(),
            cloud_hint: "cloud".into(),
            cloud_escalation: CloudEscalationPolicy::Auto,
        };

        let local = effort_turn_route(&config, Some(&policy), "say hello")
            .unwrap()
            .unwrap();
        assert_eq!(local.model_provider, "custom.local");
        assert_eq!(local.model, "small");
        assert_eq!(
            local.allowed_provider_refs.as_ref(),
            &std::collections::HashSet::from(["custom.local".to_string()])
        );
        let local_config =
            effort_scoped_provider_config(&config, local.allowed_provider_refs.as_ref());
        assert!(
            local_config
                .providers
                .models
                .find("custom", "local")
                .unwrap()
                .fallback
                .is_empty(),
            "a local turn must prune a configured cloud reliability fallback"
        );
        assert!(
            local_config
                .providers
                .models
                .find("custom", "cloud")
                .is_none(),
            "direct turns must remove excluded profiles so side routes such as vision cannot construct them"
        );

        let cloud = effort_turn_route(&config, Some(&policy), &"a".repeat(201))
            .unwrap()
            .unwrap();
        assert_eq!(cloud.model_provider, "custom.cloud");
        assert_eq!(cloud.model, "large");
        assert_eq!(
            cloud.allowed_provider_refs.as_ref(),
            &std::collections::HashSet::from([
                "custom.local".to_string(),
                "custom.cloud".to_string(),
            ])
        );

        let mut malformed = config.clone();
        malformed.model_routes.retain(|route| route.hint != "local");
        assert!(
            effort_turn_route(&malformed, Some(&policy), "say hello").is_err(),
            "an opted-in policy with a missing hint must fail closed"
        );

        let mut duplicate_route = config;
        let mut final_local_route = duplicate_route.model_routes[0].clone();
        final_local_route.model_provider = "custom.final".into();
        final_local_route.model = "final-small".into();
        duplicate_route.model_routes.push(final_local_route);
        let selected = effort_turn_route(&duplicate_route, Some(&policy), "say hello")
            .unwrap()
            .unwrap();
        assert_eq!(selected.model_provider, "custom.final");
        assert_eq!(selected.model, "final-small");
        assert_eq!(
            selected.allowed_provider_refs.as_ref(),
            &std::collections::HashSet::from(["custom.final".to_string()]),
            "the final exact-match route must define the provider boundary"
        );
    }

    /// One decision, four gates. The origin gate is the load-bearing one:
    /// the heartbeat session-context shape defeats the content filter (it no
    /// longer starts with `[Heartbeat Task`), and only the origin check
    /// stops it. Interactive remains autosave-eligible for that same text,
    /// which pins that the fix keys on trusted caller provenance, not on
    /// smarter content sniffing or human-authorship detection.
    #[test]
    fn autosave_decision_keys_on_origin_before_content() {
        use zeroclaw_api::ingress::TurnOrigin;

        let leaked_heartbeat_shape = "[Recent conversation history — use this for context \
             when composing your message] (last message ~5 minutes ago)\nUser: how was the \
             deploy?\n\n[Heartbeat Task | high] check the build";

        assert!(
            !should_autosave_user_message(true, TurnOrigin::Daemon, leaked_heartbeat_shape),
            "a heartbeat turn must not autosave its synthetic prompt, whatever its shape"
        );
        assert!(
            !should_autosave_user_message(true, TurnOrigin::Cron, "[cron:job-1 build] check"),
            "cron prompts stay suppressed (origin now, prefix as backstop)"
        );
        assert!(
            !should_autosave_user_message(true, TurnOrigin::SubTurn, leaked_heartbeat_shape),
            "known parent-composed sub-turn text is not autosave-eligible"
        );

        assert!(
            should_autosave_user_message(true, TurnOrigin::Interactive, leaked_heartbeat_shape),
            "interactive provenance remains autosave-eligible regardless of prompt shape"
        );
        assert!(
            should_autosave_user_message(
                true,
                TurnOrigin::Channel,
                "please remember I prefer staged rollouts"
            ),
            "channel provenance remains autosave-eligible even when a peer may be automated"
        );

        assert!(
            !should_autosave_user_message(false, TurnOrigin::Interactive, leaked_heartbeat_shape),
            "auto_save off wins over everything"
        );
        assert!(
            !should_autosave_user_message(true, TurnOrigin::Interactive, "short msg"),
            "the length floor is unchanged"
        );
        assert!(
            !should_autosave_user_message(
                true,
                TurnOrigin::Interactive,
                "[cron:job-1 build] check the build status now"
            ),
            "the content backstop still filters synthetic shapes on user origins"
        );
    }

    use crate::agent::history::{DEFAULT_MAX_HISTORY_MESSAGES, InteractiveSessionState};
    use crate::agent::tool_execution::{ToolDispatchContext, execute_one_tool};
    use parking_lot::RwLock;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tempfile::tempdir;
    use zeroclaw_api::channel::{
        Channel, ChannelApprovalRequest, ChannelApprovalResponse, ChannelMessage, SendMessage,
    };
    use zeroclaw_providers::{ChatMessage, ToolCall};

    fn test_context_limits(
        context_token_budget: usize,
    ) -> zeroclaw_config::schema::ResolvedContextLimits {
        zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: zeroclaw_config::schema::UNCONFIGURED_CONTEXT_WINDOW_FALLBACK,
            context_token_budget,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::CompatibilityFallback,
        }
    }

    zeroclaw_api::mock_tool_attribution!(
        ActivatingTool,
        CountingTool,
        CredentialOutputTool,
        EmptySuccessTool,
        RecordingArgsTool,
        DelayTool,
        FailingTool,
        NamedMockTool,
        CompletesAndSignalsTool,
        CancelsTurnTool,
        VerboseTool,
    );

    struct SeedMockChannel;

    impl ::zeroclaw_api::attribution::Attributable for SeedMockChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::Matrix,
            )
        }

        fn alias(&self) -> &str {
            "default"
        }
    }

    #[async_trait::async_trait]
    impl Channel for SeedMockChannel {
        fn name(&self) -> &str {
            "matrix"
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    // ── seed_channel_handles tests ───────────────────────────────

    #[test]
    fn seed_channel_handles_populates_channel_room_handle() {
        let channel = Arc::new(SeedMockChannel) as Arc<dyn Channel>;
        super::register_channel_map_fn(Box::new(move |_, _| {
            let mut map = HashMap::new();
            map.insert("matrix.default".to_string(), Arc::clone(&channel));
            map
        }));

        let ask_user_handle = Arc::new(RwLock::new(HashMap::new()));
        let channel_room_handle = Arc::new(RwLock::new(HashMap::new()));
        let reaction = Arc::new(RwLock::new(HashMap::new()));
        let poll_handle = Arc::new(RwLock::new(HashMap::new()));
        let escalate_handle = Arc::new(RwLock::new(HashMap::new()));

        let count = seed_channel_handles(
            &zeroclaw_config::schema::Config::default(),
            "test-agent",
            &Some(Arc::clone(&ask_user_handle)),
            &Some(Arc::clone(&channel_room_handle)),
            &reaction,
            &Some(Arc::clone(&poll_handle)),
            &Some(Arc::clone(&escalate_handle)),
        );

        assert_eq!(count, 1);
        assert!(ask_user_handle.read().contains_key("matrix.default"));
        assert!(channel_room_handle.read().contains_key("matrix.default"));
        assert!(reaction.read().contains_key("matrix.default"));
        assert!(poll_handle.read().contains_key("matrix.default"));
        assert!(escalate_handle.read().contains_key("matrix.default"));
    }

    // ── maybe_inject_channel_delivery_defaults tests ──────────────

    #[test]
    fn cron_delivery_defaults_include_dingtalk_channel() {
        let mut args = serde_json::json!({
            "job_type": "agent",
            "prompt": "remind me later",
            "schedule": { "kind": "every", "every_ms": 60000 }
        });

        maybe_inject_channel_delivery_defaults(
            "cron_add",
            &mut args,
            "dingtalk",
            None,
            Some("chat-42"),
        );

        assert_eq!(
            args["delivery"],
            serde_json::json!({
                "mode": "announce",
                "channel": "dingtalk",
                "to": "chat-42",
            })
        );
    }

    #[test]
    fn cron_delivery_defaults_do_not_guess_webhook_shape() {
        let mut args = serde_json::json!({
            "job_type": "agent",
            "prompt": "remind me later",
            "schedule": { "kind": "every", "every_ms": 60000 }
        });

        maybe_inject_channel_delivery_defaults(
            "cron_add",
            &mut args,
            "webhook",
            None,
            Some("thread-42"),
        );

        assert!(
            args.get("delivery").is_none(),
            "webhook delivery needs sender/thread context and must not reuse reply_target as to"
        );
    }

    // ── truncate_tool_result tests ────────────────────────────────

    #[test]
    fn truncate_tool_result_short_passthrough() {
        let output = "short output";
        assert_eq!(truncate_tool_result(output, 100), output);
    }

    #[test]
    fn truncate_tool_result_exact_boundary() {
        let output = "a".repeat(100);
        assert_eq!(truncate_tool_result(&output, 100), output);
    }

    #[test]
    fn truncate_tool_result_zero_disables() {
        let output = "a".repeat(200_000);
        assert_eq!(truncate_tool_result(&output, 0), output);
    }

    #[test]
    fn truncate_tool_result_truncates_with_marker() {
        let output = "a".repeat(200);
        let result = truncate_tool_result(&output, 100);
        assert!(result.contains("[... "));
        assert!(result.contains("characters truncated ...]\n\n"));
        // Head should be ~2/3 of 100 = 66, tail ~1/3 = 34
        assert!(result.starts_with("aaa"));
        assert!(result.ends_with("aaa"));
        // Result should be shorter than original
        assert!(result.len() < output.len());
    }

    #[test]
    fn truncate_tool_result_preserves_head_tail_ratio() {
        let output: String = (0u32..1000)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let result = truncate_tool_result(&output, 300);
        // Head = 2/3 of 300 = 200 chars, tail = 100 chars
        // Find the marker
        let marker_start = result.find("[... ").unwrap();
        let marker_end = result.find("characters truncated ...]\n\n").unwrap()
            + "characters truncated ...]\n\n".len();
        let head = &result[..marker_start - 2]; // subtract \n\n
        let tail = &result[marker_end..];
        assert!(
            head.len() >= 190 && head.len() <= 210,
            "head len={}",
            head.len()
        );
        assert!(
            tail.len() >= 90 && tail.len() <= 110,
            "tail len={}",
            tail.len()
        );
    }

    #[test]
    fn truncate_tool_result_utf8_boundary_safety() {
        // Create string with multi-byte chars: each emoji is 4 bytes
        let output = "🦀".repeat(100); // 400 bytes
        // This should not panic even with a limit that falls mid-char
        let result = truncate_tool_result(&output, 50);
        assert!(result.contains("[... "));
        // Verify the result is valid UTF-8 (would panic otherwise)
        let _ = result.len();
    }

    #[test]
    fn truncate_tool_result_very_small_max() {
        let output = "abcdefghijklmnopqrstuvwxyz";
        // With max=5, head=3 tail=2 — result includes marker overhead
        // but should not panic and should contain truncation marker
        let result = truncate_tool_result(output, 5);
        assert!(result.contains("[... "));
        // Head (3 chars) + tail (2 chars) from original should be preserved
        assert!(result.starts_with("abc"));
        assert!(result.ends_with("yz"));
    }

    // ── truncate_tool_message tests ─────────────────────────────

    #[test]
    fn truncate_tool_message_preserves_json_structure() {
        use crate::agent::history::truncate_tool_message;
        let big_content = "x".repeat(5000);
        let msg = serde_json::json!({
            "tool_call_id": "call_abc123",
            "content": big_content,
        })
        .to_string();
        let result = truncate_tool_message(&msg, 2000);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["tool_call_id"], "call_abc123");
        assert!(parsed["content"].as_str().unwrap().contains("[... "));
    }

    #[test]
    fn truncate_tool_message_plain_text_fallback() {
        use crate::agent::history::truncate_tool_message;
        let plain = "a".repeat(5000);
        let result = truncate_tool_message(&plain, 2000);
        assert!(result.contains("[... "));
        assert!(result.len() < 5000);
    }

    #[test]
    fn truncate_tool_message_short_passthrough() {
        use crate::agent::history::truncate_tool_message;
        let msg = r#"{"tool_call_id":"call_1","content":"ok"}"#;
        assert_eq!(truncate_tool_message(msg, 2000), msg);
    }

    // ── estimate_history_tokens tests ─────────────────────────────

    #[test]
    fn estimate_tokens_empty_history() {
        let history: Vec<ChatMessage> = vec![];
        assert_eq!(estimate_history_tokens(&history), 0);
    }

    #[test]
    fn estimate_tokens_single_message() {
        // 40 chars → 40.div_ceil(4) + 4 = 10 + 4 = 14 tokens
        let msg = "a".repeat(40);
        let history = vec![ChatMessage::user(&msg)];
        let est = estimate_history_tokens(&history);
        assert_eq!(est, 14);
    }

    #[test]
    fn estimate_tokens_multiple_messages() {
        let history = vec![
            ChatMessage::system("system prompt here"), // 18 chars → 18/4=4 +4=8 (div_ceil: 5+4=9)
            ChatMessage::user("hello"),                // 5 chars → 5/4=1 +4=5 (div_ceil: 2+4=6)
            ChatMessage::assistant("world"),           // 5 chars → 5/4=1 +4=5 (div_ceil: 2+4=6)
        ];
        let est = estimate_history_tokens(&history);
        // Each message: content_len.div_ceil(4) + 4
        // 18.div_ceil(4)=5, 5.div_ceil(4)=2, 5.div_ceil(4)=2 → 5+4 + 2+4 + 2+4 = 21
        assert_eq!(est, 21);
    }

    #[test]
    fn estimate_tokens_large_tool_result() {
        let big = "x".repeat(40_000);
        let history = vec![ChatMessage::tool(&big)];
        let est = estimate_history_tokens(&history);
        // 40000.div_ceil(4) + 4 = 10000 + 4 = 10004
        assert_eq!(est, 10_004);
    }

    #[test]
    fn interactive_session_state_round_trips_history() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.json");
        let history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("hello"),
            ChatMessage::assistant("hi"),
        ];

        save_interactive_session_history(&path, &history).unwrap();
        let restored = load_interactive_session_history(&path, "fallback").unwrap();

        assert_eq!(restored.len(), 3);
        assert_eq!(restored[0].role, "system");
        assert_eq!(restored[1].content, "hello");
        assert_eq!(restored[2].content, "hi");
    }

    #[test]
    fn interactive_session_state_adds_missing_system_prompt() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.json");
        let payload = serde_json::to_string_pretty(&InteractiveSessionState {
            version: 1,
            history: vec![ChatMessage::user("orphan")],
            history_has_trim_breadcrumb: false,
        })
        .unwrap();
        std::fs::write(&path, payload).unwrap();

        let restored = load_interactive_session_history(&path, "fallback system").unwrap();

        assert_eq!(restored[0].role, "system");
        assert_eq!(restored[0].content, "fallback system");
        assert_eq!(restored[1].content, "orphan");
    }

    #[test]
    fn load_interactive_session_merges_non_leading_system_messages() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.json");
        let payload = serde_json::to_string_pretty(&InteractiveSessionState {
            version: 1,
            history: vec![
                ChatMessage::system("base system"),
                ChatMessage::user("first question"),
                ChatMessage::assistant("first answer"),
                ChatMessage::system("late loop-detection guidance"),
                ChatMessage::user("follow-up"),
            ],
            history_has_trim_breadcrumb: false,
        })
        .unwrap();
        std::fs::write(&path, payload).unwrap();

        let restored = load_interactive_session_history(&path, "fallback").unwrap();

        assert_eq!(
            restored
                .iter()
                .filter(|message| message.role == "system")
                .count(),
            1,
            "loaded session must not contain non-leading system messages: {:?}",
            restored
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(restored[0].role, "system");
        assert!(restored[0].content.contains("base system"));
        assert!(restored[0].content.contains("late loop-detection guidance"));
        assert_eq!(
            restored
                .iter()
                .map(|message| message.role.as_str())
                .collect::<Vec<_>>(),
            vec!["system", "user", "assistant", "user"]
        );
    }

    #[test]
    fn load_interactive_session_replaces_empty_system_messages_with_fallback() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.json");
        let payload = serde_json::to_string_pretty(&InteractiveSessionState {
            version: 1,
            history: vec![
                ChatMessage::system(""),
                ChatMessage::user("follow-up"),
                ChatMessage::system(""),
            ],
            history_has_trim_breadcrumb: false,
        })
        .unwrap();
        std::fs::write(&path, payload).unwrap();

        let restored = load_interactive_session_history(&path, "fallback system").unwrap();

        assert_eq!(
            restored
                .iter()
                .map(|message| (message.role.as_str(), message.content.as_str()))
                .collect::<Vec<_>>(),
            vec![("system", "fallback system"), ("user", "follow-up")]
        );
    }

    #[test]
    fn load_interactive_session_heals_orphaned_tool_result() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("session.json");
        let orphan_tool = ChatMessage::tool(
            r#"{"tool_call_id":"toolu_01OrphanFromCompaction","content":"stale result"}"#,
        );
        let payload = serde_json::to_string_pretty(&InteractiveSessionState {
            version: 1,
            history: vec![
                ChatMessage::system("sys"),
                orphan_tool,
                ChatMessage::user("next question"),
            ],
            history_has_trim_breadcrumb: false,
        })
        .unwrap();
        std::fs::write(&path, payload).unwrap();

        let restored = load_interactive_session_history(&path, "fallback").unwrap();

        assert!(
            !restored.iter().any(|m| m.role == "tool"),
            "orphaned tool_result should be removed on load; got roles {:?}",
            restored.iter().map(|m| &m.role).collect::<Vec<_>>()
        );
    }

    use super::*;
    use async_trait::async_trait;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn scrub_credentials_redacts_bearer_token() {
        let input = "API_KEY=sk-1234567890abcdef; token: 1234567890; password=\"secret123456\"";
        let scrubbed = scrub_credentials(input);
        assert!(scrubbed.contains("API_KEY=sk-1*[REDACTED]"));
        assert!(scrubbed.contains("token: 1234*[REDACTED]"));
        assert!(scrubbed.contains("password=\"secr*[REDACTED]\""));
        assert!(!scrubbed.contains("abcdef"));
        assert!(!scrubbed.contains("secret123456"));
    }

    #[test]
    fn scrub_credentials_redacts_json_api_key() {
        let input = r#"{"api_key": "sk-1234567890", "other": "public"}"#;
        let scrubbed = scrub_credentials(input);
        assert!(scrubbed.contains("\"api_key\": \"sk-1*[REDACTED]\""));
        assert!(scrubbed.contains("public"));
    }

    #[tokio::test]
    async fn execute_one_tool_does_not_panic_on_utf8_boundary() {
        let call_arguments = (0..600)
            .map(|n| serde_json::json!({ "content": format!("{}：tail", "a".repeat(n)) }))
            .find(|args| {
                let raw = args.to_string();
                raw.len() > 300 && !raw.is_char_boundary(300)
            })
            .expect("should produce a sample whose byte index 300 is not a char boundary");

        let observer = NoopObserver;
        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let result = execute_one_tool(
            "unknown_tool",
            call_arguments,
            None,
            ToolDispatchContext {
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
            },
            &meta,
            &observer,
            None,
            None,
            None,
        )
        .await;
        assert!(result.is_ok(), "execute_one_tool should not panic or error");

        let outcome = result.unwrap();
        assert!(!outcome.success);
        assert!(outcome.output.contains("Unknown tool: unknown_tool"));
    }

    #[tokio::test]
    async fn execute_one_tool_resolves_unique_activated_tool_suffix() {
        let observer = NoopObserver;
        let invocations = Arc::new(AtomicUsize::new(0));
        let activated = Arc::new(std::sync::Mutex::new(crate::tools::ActivatedToolSet::new()));
        let activated_tool: Arc<dyn Tool> = Arc::new(CountingTool::new(
            "docker-mcp__extract_text",
            Arc::clone(&invocations),
        ));
        activated
            .lock()
            .unwrap()
            .activate("docker-mcp__extract_text".into(), activated_tool);

        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let outcome = execute_one_tool(
            "extract_text",
            serde_json::json!({ "value": "ok" }),
            None,
            ToolDispatchContext {
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                activated_tools: Some(&activated),
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
            },
            &meta,
            &observer,
            None,
            None, // receipt_generator
            None, // event_tx
        )
        .await
        .expect("suffix alias should execute the unique activated tool");

        assert!(outcome.success);
        assert_eq!(outcome.output, "counted:ok");
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_one_tool_recovers_poisoned_activated_tool_lock() {
        let observer = NoopObserver;
        let invocations = Arc::new(AtomicUsize::new(0));
        let activated = Arc::new(std::sync::Mutex::new(crate::tools::ActivatedToolSet::new()));
        let activated_tool: Arc<dyn Tool> = Arc::new(CountingTool::new(
            "docker-mcp__extract_text",
            Arc::clone(&invocations),
        ));
        activated
            .lock()
            .unwrap()
            .activate("docker-mcp__extract_text".into(), activated_tool);
        let poisoned = Arc::clone(&activated);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().expect("test mutex should lock");
            panic!("poison activated-tools lock");
        })
        .join();

        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let outcome = execute_one_tool(
            "extract_text",
            serde_json::json!({ "value": "ok" }),
            None,
            ToolDispatchContext {
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                activated_tools: Some(&activated),
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
            },
            &meta,
            &observer,
            None,
            None,
            None,
        )
        .await
        .expect("poisoned activated-tools lock should recover for read");

        assert!(outcome.success);
        assert_eq!(outcome.output, "counted:ok");
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_one_tool_normalizes_empty_success_output() {
        let observer = NoopObserver;
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(EmptySuccessTool)];

        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let outcome = execute_one_tool(
            "empty_success",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
            },
            &meta,
            &observer,
            None,
            None, // receipt_generator
            None, // event_tx
        )
        .await
        .expect("empty successful tool output should still execute");

        assert!(outcome.success);
        assert_eq!(outcome.output, "(no output)");
        assert!(outcome.error_reason.is_none());
    }

    // Success path only. The failure arms of `execute_one_tool` do scrub the
    // model-visible `output` (they fold in a tool's detailed error body); see
    // the failure-output tests in `agent::tool_execution::tests`.
    #[tokio::test]
    async fn execute_one_tool_keeps_data_path_raw_and_scrubs_only_observer() {
        struct CapturingResults {
            results: std::sync::Mutex<Vec<Option<String>>>,
        }
        impl crate::observability::Observer for CapturingResults {
            fn record_event(&self, event: &crate::observability::ObserverEvent) {
                if let crate::observability::ObserverEvent::ToolCall { result, .. } = event {
                    self.results.lock().unwrap().push(result.clone());
                }
            }
            fn record_metric(&self, _metric: &crate::observability::traits::ObserverMetric) {}
            fn name(&self) -> &str {
                "capturing-results"
            }
            fn as_any(&self) -> &dyn std::any::Any {
                self
            }
            fn flush(&self) {}
        }

        let observer = CapturingResults {
            results: std::sync::Mutex::new(Vec::new()),
        };
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(CredentialOutputTool)];

        let meta = TurnMeta {
            parent_agent_alias: None,
            agent_alias: None,
            turn_id: "test-turn-id",
            channel_name: "test",
        };
        let outcome = execute_one_tool(
            "credential_output",
            serde_json::json!({}),
            None,
            ToolDispatchContext {
                tools_registry: &tools,
                activated_tools: None,
                excluded_tools: &[],
                model_switch_callback: None,
                approval: None,
            },
            &meta,
            &observer,
            None,
            None, // receipt_generator
            None, // event_tx
        )
        .await
        .expect("tool should execute");

        // Data path (fed to the model and HMAC receipts) carries raw bytes.
        assert_eq!(outcome.output, "api_key = \"sk-live-abcd1234efgh5678\"");
        assert!(!outcome.output.contains("[REDACTED]"));

        // Observer (human-facing log/dashboard render) is scrubbed.
        let captured = observer.results.lock().unwrap();
        let result = captured
            .first()
            .and_then(|r| r.as_deref())
            .expect("observer must receive a tool result");
        assert!(result.contains("[REDACTED]"));
        assert!(!result.contains("abcd1234efgh5678"));
    }
    use crate::observability::NoopObserver;
    use tempfile::TempDir;
    use zeroclaw_api::model_provider::{
        ProviderCapabilities, StreamChunk, StreamError, StreamEvent, StreamOptions,
    };
    use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory};
    use zeroclaw_providers::ChatResponse;
    use zeroclaw_providers::router::{Route, RouterModelProvider};

    macro_rules! impl_test_model_provider_attribution {
        ($ty:ty) => {
            impl ::zeroclaw_api::attribution::Attributable for $ty {
                fn role(&self) -> ::zeroclaw_api::attribution::Role {
                    ::zeroclaw_api::attribution::Role::Provider(
                        ::zeroclaw_api::attribution::ProviderKind::Model(
                            ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                        ),
                    )
                }

                fn alias(&self) -> &str {
                    stringify!($ty)
                }
            }
        };
    }

    #[test]
    fn direct_cli_terminal_completion_projection_localizes_delivery() {
        let error =
            anyhow::Error::new(zeroclaw_api::model_provider::SemanticEmptyTerminalCompletion);
        let diagnostic = error.to_string();
        let expected = crate::agent::semantic_empty_terminal_completion_message(None);

        let projected = super::project_cli_terminal_completion_error(error);
        let rendered = projected.to_string();

        assert_eq!(
            rendered, expected,
            "the CLI boundary must use the canonical localized projection"
        );
        assert_eq!(
            diagnostic, "provider completed without final text or tool calls",
            "the diagnostic supplied to the CLI boundary must remain stable for telemetry"
        );
    }

    #[test]
    fn direct_cli_provider_failure_projection_hides_retry_diagnostics() {
        use zeroclaw_providers::{
            ReliableProviderTerminalFailure, ReliableProviderTerminalFailureKind,
        };

        let error = anyhow::Error::new(ReliableProviderTerminalFailure::new(
            ReliableProviderTerminalFailureKind::RateLimited,
            None,
            "All model providers/models failed after 3 failure event(s). Events: \
             event 1 (retry 1/3): rate_limited"
                .to_string(),
        ));
        let expected = crate::agent::terminal_completion_error_message(&error, None)
            .expect("provider failures have a canonical localized projection");

        let projected = super::project_cli_terminal_completion_error(error);
        let rendered = projected.to_string();

        assert_eq!(rendered, expected);
        assert!(!rendered.contains("retry 1/3"));
        assert!(!rendered.contains("All model providers/models failed"));
    }

    struct NonVisionModelProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for NonVisionModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("ok".to_string())
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for NonVisionModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "NonVisionModelProvider"
        }
    }

    struct VisionModelProvider {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for VisionModelProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: false,
                vision: true,
                prompt_caching: false,
                extended_thinking: false,
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let marker_count =
                zeroclaw_providers::multimodal::count_image_markers(request.messages);
            if marker_count == 0 {
                anyhow::bail!("expected image markers in request messages");
            }

            if request.tools.is_some() {
                anyhow::bail!("no tools should be attached for this test");
            }

            Ok(ChatResponse {
                text: Some("vision-ok".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for VisionModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "VisionModelProvider"
        }
    }

    struct ScriptedModelProvider {
        responses: Arc<Mutex<VecDeque<ChatResponse>>>,
        capabilities: ProviderCapabilities,
    }

    impl ScriptedModelProvider {
        fn from_text_responses(responses: Vec<&str>) -> Self {
            let scripted = responses
                .into_iter()
                .map(|text| ChatResponse {
                    text: Some(text.to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
                .collect();
            Self {
                responses: Arc::new(Mutex::new(scripted)),
                capabilities: ProviderCapabilities::default(),
            }
        }

        fn with_native_tool_support(mut self) -> Self {
            self.capabilities.native_tool_calling = true;
            self
        }

        /// Build a native-tool-calling provider: one turn of structured
        /// `tool_calls`, then a plain-text turn.
        fn from_native_tool_calls(calls: Vec<(&str, &str, &str)>, final_text: &str) -> Self {
            let tool_turn = ChatResponse {
                text: None,
                tool_calls: calls
                    .into_iter()
                    .map(|(id, name, args)| ToolCall {
                        id: id.to_string(),
                        name: name.to_string(),
                        arguments: args.to_string(),
                        extra_content: None,
                    })
                    .collect(),
                usage: None,
                reasoning_content: None,
            };
            let final_turn = ChatResponse {
                text: Some(final_text.to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            };
            let capabilities = ProviderCapabilities {
                native_tool_calling: true,
                ..ProviderCapabilities::default()
            };
            Self {
                responses: Arc::new(Mutex::new(VecDeque::from(vec![tool_turn, final_turn]))),
                capabilities,
            }
        }
    }

    #[async_trait]
    impl ModelProvider for ScriptedModelProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            self.capabilities.clone()
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system should not be used in scripted model_provider tests");
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let mut responses = self
                .responses
                .lock()
                .expect("responses lock should be valid");
            responses
                .pop_front()
                .ok_or_else(|| anyhow::Error::msg("scripted model_provider exhausted responses"))
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for ScriptedModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "ScriptedModelProvider"
        }
    }

    struct RecordingModelProvider {
        requests: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
        capabilities: ProviderCapabilities,
    }

    impl RecordingModelProvider {
        fn new() -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                capabilities: ProviderCapabilities::default(),
            }
        }

        fn with_vision_support(mut self) -> Self {
            self.capabilities.vision = true;
            self
        }
    }

    #[async_trait]
    impl ModelProvider for RecordingModelProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            self.capabilities.clone()
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system should not be used in recording provider tests");
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.requests
                .lock()
                .expect("requests lock should be valid")
                .push(request.messages.to_vec());
            Ok(ChatResponse {
                text: Some("done".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for RecordingModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "RecordingModelProvider"
        }
    }

    struct MutatingImageProvider {
        calls: Arc<AtomicUsize>,
        image_path: std::path::PathBuf,
        original_data_uri: String,
        replacement_bytes: Vec<u8>,
    }

    #[async_trait]
    impl ModelProvider for MutatingImageProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                vision: true,
                ..ProviderCapabilities::default()
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system should not be used in image-cache tests");
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            assert!(
                request
                    .messages
                    .iter()
                    .any(|message| message.content.contains(&self.original_data_uri)),
                "every iteration must reuse the first prepared image bytes"
            );

            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let text = if call == 0 {
                std::fs::write(&self.image_path, &self.replacement_bytes)?;
                r#"<tool_call>
{"name":"probe","arguments":{"value":"ok"}}
</tool_call>"#
            } else {
                "done"
            };

            Ok(ChatResponse {
                text: Some(text.to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for MutatingImageProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "MutatingImageProvider"
        }
    }

    struct StreamingScriptedModelProvider {
        responses: Arc<Mutex<VecDeque<String>>>,
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
    }

    impl StreamingScriptedModelProvider {
        fn from_text_responses(responses: Vec<&str>) -> Self {
            Self {
                responses: Arc::new(Mutex::new(
                    responses.into_iter().map(ToString::to_string).collect(),
                )),
                stream_calls: Arc::new(AtomicUsize::new(0)),
                chat_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl ModelProvider for StreamingScriptedModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!(
                "chat_with_system should not be used in streaming scripted model_provider tests"
            );
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("chat should not be called when streaming succeeds")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat_with_history(
            &self,
            _messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
            options: StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<StreamChunk>,
        > {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            if !options.enabled {
                return Box::pin(futures_util::stream::empty());
            }

            let response = self
                .responses
                .lock()
                .expect("responses lock should be valid")
                .pop_front()
                .unwrap_or_default();

            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamChunk::delta(response)),
                Ok(StreamChunk::final_chunk()),
            ]))
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for StreamingScriptedModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamingScriptedModelProvider"
        }
    }

    /// Streams the same fixed text on every call and counts the calls, so a
    /// test can pin exactly how many provider attempts a turn spent. Unlike
    /// [`StreamingScriptedModelProvider`] it advertises streaming tool
    /// events, which keeps the live-stream path active while tools are
    /// registered. From the second call on, `repeat_suffix` is appended, so
    /// a test can vary only trailing whitespace between attempts.
    struct RepeatedStreamTextProvider {
        text: String,
        repeat_suffix: String,
        stream_calls: Arc<AtomicUsize>,
    }

    impl RepeatedStreamTextProvider {
        fn new(text: String) -> Self {
            Self {
                text,
                repeat_suffix: String::new(),
                stream_calls: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn with_repeat_suffix(text: String, repeat_suffix: &str) -> Self {
            Self {
                repeat_suffix: repeat_suffix.to_string(),
                ..Self::new(text)
            }
        }
    }

    #[async_trait]
    impl ModelProvider for RepeatedStreamTextProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system should not be used in repeated stream tests")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            anyhow::bail!("chat should not be called when streaming succeeds")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        fn stream_chat_with_history(
            &self,
            _messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
            options: StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<StreamChunk>,
        > {
            let previous_calls = self.stream_calls.fetch_add(1, Ordering::SeqCst);
            if !options.enabled {
                return Box::pin(futures_util::stream::empty());
            }
            let mut text = self.text.clone();
            if previous_calls > 0 {
                text.push_str(&self.repeat_suffix);
            }
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamChunk::delta(text)),
                Ok(StreamChunk::final_chunk()),
            ]))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for RepeatedStreamTextProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "RepeatedStreamTextProvider"
        }
    }

    struct VisibleThenServerStreamFailureModelProvider {
        chat_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ModelProvider for VisibleThenServerStreamFailureModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system should not be used in stream failure tests")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("non-streaming replay should not be used after visible output")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat_with_history(
            &self,
            _messages: &[ChatMessage],
            _model: &str,
            _temperature: Option<f64>,
            _options: StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<StreamChunk>,
        > {
            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamChunk::delta("visible")),
                Err(StreamError::ModelProvider(
                    "503 Service Unavailable".to_string(),
                )),
            ]))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for VisibleThenServerStreamFailureModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "VisibleThenServerStreamFailureModelProvider"
        }
    }

    enum NativeStreamTurn {
        ToolCall(ToolCall),
        Text(String),
        TextChunks(Vec<String>),
        /// Emit a single text delta with associated reasoning content. Used by
        /// regression tests for(DeepSeek V4 thinking-mode replay).
        TextWithReasoning {
            text: String,
            reasoning: String,
        },
        NarrationThenToolCall {
            narration_chunks: Vec<String>,
            tool_call: ToolCall,
        },
        ToolCallThenNarration {
            tool_call: ToolCall,
            narration_chunks: Vec<String>,
        },
    }

    struct StreamingNativeToolEventModelProvider {
        turns: Arc<Mutex<VecDeque<NativeStreamTurn>>>,
        stream_calls: Arc<AtomicUsize>,
        stream_tool_requests: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
    }

    impl StreamingNativeToolEventModelProvider {
        fn with_turns(turns: Vec<NativeStreamTurn>) -> Self {
            Self {
                turns: Arc::new(Mutex::new(turns.into())),
                stream_calls: Arc::new(AtomicUsize::new(0)),
                stream_tool_requests: Arc::new(AtomicUsize::new(0)),
                chat_calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl ModelProvider for StreamingNativeToolEventModelProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                vision: false,
                prompt_caching: false,
                extended_thinking: false,
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!(
                "chat_with_system should not be used in streaming native tool event model_provider tests"
            );
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("chat should not be called when native streaming events succeed")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn supports_streaming_tool_events(&self) -> bool {
            true
        }

        fn stream_chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
            options: StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<StreamEvent>,
        > {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            if request.tools.is_some_and(|tools| !tools.is_empty()) {
                self.stream_tool_requests.fetch_add(1, Ordering::SeqCst);
            }
            if !options.enabled {
                return Box::pin(futures_util::stream::empty());
            }

            let turn = self
                .turns
                .lock()
                .expect("turns lock should be valid")
                .pop_front()
                .expect("streaming turns should have scripted output");
            match turn {
                NativeStreamTurn::ToolCall(tool_call) => {
                    Box::pin(futures_util::stream::iter(vec![
                        Ok(StreamEvent::ToolCall(tool_call)),
                        Ok(StreamEvent::Final),
                    ]))
                }
                NativeStreamTurn::Text(text) => Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(text))),
                    Ok(StreamEvent::Final),
                ])),
                NativeStreamTurn::TextChunks(chunks) => {
                    let mut events: Vec<_> = chunks
                        .into_iter()
                        .map(|text| Ok(StreamEvent::TextDelta(StreamChunk::delta(text))))
                        .collect();
                    events.push(Ok(StreamEvent::Final));
                    Box::pin(futures_util::stream::iter(events))
                }
                NativeStreamTurn::TextWithReasoning { text, reasoning } => {
                    Box::pin(futures_util::stream::iter(vec![
                        Ok(StreamEvent::TextDelta(StreamChunk::reasoning(reasoning))),
                        Ok(StreamEvent::TextDelta(StreamChunk::delta(text))),
                        Ok(StreamEvent::Final),
                    ]))
                }
                NativeStreamTurn::NarrationThenToolCall {
                    narration_chunks,
                    tool_call,
                } => {
                    let mut events: Vec<_> = narration_chunks
                        .into_iter()
                        .map(|text| Ok(StreamEvent::TextDelta(StreamChunk::delta(text))))
                        .collect();
                    events.push(Ok(StreamEvent::ToolCall(tool_call)));
                    events.push(Ok(StreamEvent::Final));
                    Box::pin(futures_util::stream::iter(events))
                }
                NativeStreamTurn::ToolCallThenNarration {
                    tool_call,
                    narration_chunks,
                } => {
                    let mut events: Vec<_> = vec![Ok(StreamEvent::ToolCall(tool_call))];
                    events.extend(
                        narration_chunks
                            .into_iter()
                            .map(|text| Ok(StreamEvent::TextDelta(StreamChunk::delta(text)))),
                    );
                    events.push(Ok(StreamEvent::Final));
                    Box::pin(futures_util::stream::iter(events))
                }
            }
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for StreamingNativeToolEventModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "StreamingNativeToolEventModelProvider"
        }
    }

    struct RouteAwareStreamingModelProvider {
        response: String,
        stream_calls: Arc<AtomicUsize>,
        chat_calls: Arc<AtomicUsize>,
        last_model: Arc<Mutex<String>>,
    }

    impl RouteAwareStreamingModelProvider {
        fn new(response: &str) -> Self {
            Self {
                response: response.to_string(),
                stream_calls: Arc::new(AtomicUsize::new(0)),
                chat_calls: Arc::new(AtomicUsize::new(0)),
                last_model: Arc::new(Mutex::new(String::new())),
            }
        }
    }

    #[async_trait]
    impl ModelProvider for RouteAwareStreamingModelProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system should not be used in route-aware stream tests");
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.chat_calls.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("chat should not be called when routed streaming succeeds")
        }

        fn supports_streaming(&self) -> bool {
            true
        }

        fn stream_chat_with_history(
            &self,
            _messages: &[ChatMessage],
            model: &str,
            _temperature: Option<f64>,
            options: StreamOptions,
        ) -> futures_util::stream::BoxStream<
            'static,
            zeroclaw_providers::traits::StreamResult<StreamChunk>,
        > {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            *self
                .last_model
                .lock()
                .expect("last_model lock should be valid") = model.to_string();
            if !options.enabled {
                return Box::pin(futures_util::stream::empty());
            }

            Box::pin(futures_util::stream::iter(vec![
                Ok(StreamChunk::delta(self.response.clone())),
                Ok(StreamChunk::final_chunk()),
            ]))
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for RouteAwareStreamingModelProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "RouteAwareStreamingModelProvider"
        }
    }

    /// An unattended run (cron agent job, heartbeat phase, headless SOP step,
    /// `spawn_subagent` child) must still enforce the owning agent's approval
    /// policy: a tool that policy lists in `always_ask` is denied before its
    /// implementation runs, because no operator can answer the prompt. Full
    /// autonomy isolates the rule under test, so the only thing that can stop
    /// the guarded tool is `always_ask`, and an unguarded tool in the same turn
    /// still runs.
    #[tokio::test]
    async fn an_unattended_run_denies_an_always_ask_tool_before_it_runs() {
        let profile = zeroclaw_config::schema::RiskProfileConfig {
            level: zeroclaw_config::policy::AutonomyLevel::Full,
            always_ask: vec!["guarded_write".to_string()],
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        assert!(
            !run_approval_manager(true, false, &profile).is_non_interactive(),
            "an interactive run keeps the operator prompt"
        );
        let manager = run_approval_manager(false, false, &profile);
        assert!(
            manager.is_non_interactive(),
            "an unattended run has nobody to prompt, so its manager must fail closed"
        );

        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"guarded_write","arguments":{"value":"x"}}
</tool_call>"#,
            r#"<tool_call>
{"name":"plain_read","arguments":{"value":"y"}}
</tool_call>"#,
            "done",
        ]);
        let guarded = Arc::new(AtomicUsize::new(0));
        let plain = Arc::new(AtomicUsize::new(0));
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(CountingTool::new("guarded_write", Arc::clone(&guarded))),
            Box::new(CountingTool::new("plain_read", Arc::clone(&plain))),
        ]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run the step"),
        ];
        let observer = NoopObserver;

        run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&manager),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "sop",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("the turn completes with the guarded tool denied");

        assert_eq!(
            guarded.load(Ordering::SeqCst),
            0,
            "an always_ask tool must be denied before its implementation executes"
        );
        assert_eq!(
            plain.load(Ordering::SeqCst),
            1,
            "a tool the policy does not guard still runs under the fail-closed manager"
        );
    }

    /// On a supervised profile an unattended run follows the same rule as a
    /// channel turn: auto-approved tools run, and a tool the profile would
    /// prompt for is a prompt nobody can answer.
    #[test]
    fn an_unattended_supervised_run_prompts_for_tools_outside_auto_approve() {
        let profile = zeroclaw_config::schema::RiskProfileConfig {
            level: zeroclaw_config::policy::AutonomyLevel::Supervised,
            auto_approve: vec!["plain_read".to_string()],
            always_ask: vec!["guarded_write".to_string()],
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let manager = run_approval_manager(false, false, &profile);
        assert!(manager.is_non_interactive());
        assert_eq!(
            manager.approval_requirement("plain_read"),
            crate::approval::ApprovalRequirement::Approved
        );
        assert_eq!(
            manager.approval_requirement("unlisted_write"),
            crate::approval::ApprovalRequirement::Prompt
        );
        assert_eq!(
            manager.approval_requirement("guarded_write"),
            crate::approval::ApprovalRequirement::Prompt
        );
    }

    /// A tool's approval covers the command inside it (`shell`, `schedule`,
    /// the cron tools) only where it did before: on interactive runs and
    /// headless SOP steps. Any other unattended run still lets the profile
    /// decide which tools may run, but auto-approving a tool does not approve
    /// the command it carries.
    #[test]
    fn only_interactive_runs_and_sop_steps_pass_tool_approval_to_commands() {
        let profile = zeroclaw_config::schema::RiskProfileConfig::default();

        let interactive = run_approval_manager(true, false, &profile);
        assert!(!interactive.is_non_interactive());
        assert!(interactive.propagates_runtime_command_approval());

        let sop_step = run_approval_manager(false, true, &profile);
        assert!(sop_step.is_non_interactive());
        assert!(sop_step.propagates_runtime_command_approval());

        let unattended = run_approval_manager(false, false, &profile);
        assert!(unattended.is_non_interactive());
        assert!(!unattended.propagates_runtime_command_approval());
    }

    struct CountingTool {
        name: String,
        invocations: Arc<AtomicUsize>,
    }

    impl CountingTool {
        fn new(name: &str, invocations: Arc<AtomicUsize>) -> Self {
            Self {
                name: name.to_string(),
                invocations,
            }
        }
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "Counts executions for loop-stability tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "value": { "type": "string" }
                }
            })
        }

        async fn execute(
            &self,
            args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            let value = args
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            Ok(crate::tools::ToolResult {
                success: true,
                output: format!("counted:{value}").into(),
                error: None,
            })
        }
    }

    struct ApprovingChannel {
        approval_requests: Arc<AtomicUsize>,
    }

    impl ApprovingChannel {
        fn new(approval_requests: Arc<AtomicUsize>) -> Self {
            Self { approval_requests }
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for ApprovingChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::AcpChannel,
            )
        }

        fn alias(&self) -> &str {
            "approving-test"
        }
    }

    #[async_trait]
    impl Channel for ApprovingChannel {
        fn name(&self) -> &str {
            "approving-test"
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn request_approval(
            &self,
            _recipient: &str,
            _request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
            self.approval_requests.fetch_add(1, Ordering::SeqCst);
            Ok(Some(ChannelApprovalResponse::Approve))
        }
    }

    /// A channel that always answers `Deny`, with a configurable provenance.
    ///
    /// This is the exact ambiguity the gate has to resolve: an operator tapping
    /// "Deny" and a channel synthesizing a deny because nobody answered are
    /// indistinguishable on the wire — both are `Some(Deny)` with no decider.
    /// Only [`ApprovalSource`] separates them.
    struct SourcedDenyChannel {
        source: ::zeroclaw_api::channel::ApprovalSource,
    }

    impl ::zeroclaw_api::attribution::Attributable for SourcedDenyChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::AcpChannel,
            )
        }

        fn alias(&self) -> &str {
            "sourced-deny-test"
        }
    }

    #[async_trait]
    impl Channel for SourcedDenyChannel {
        fn name(&self) -> &str {
            "sourced-deny-test"
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn request_approval_attributed(
            &self,
            _recipient: &str,
            _request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<::zeroclaw_api::channel::AttributedApprovalResponse>> {
            Ok(Some(
                ::zeroclaw_api::channel::AttributedApprovalResponse::from_runtime(
                    ChannelApprovalResponse::Deny,
                    self.source,
                ),
            ))
        }
    }

    /// Drive one denied tool call through the gate and return the
    /// `[Tool results]` text the MODEL would see.
    async fn tool_results_for_denying_channel(
        source: ::zeroclaw_api::channel::ApprovalSource,
    ) -> String {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let write_call = r#"<tool_call>
{"name":"file_write","arguments":{"path":"a.txt","content":"x"}}
</tool_call>"#;
        let model_provider = ScriptedModelProvider::from_text_responses(vec![write_call, "done"]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("file_write", Arc::clone(&invocations)),
            )]);

        let channel = SourcedDenyChannel { source };
        let approval_mgr = ApprovalManager::for_non_interactive_backchannel(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("write a file"),
        ];
        let observer = NoopObserver;

        let _ = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "acp",
            channel_reply_target: Some("operator"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: Some(&channel),
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await;

        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "a denied tool must not execute"
        );

        history
            .iter()
            .find(|msg| msg.role == "user" && msg.content.starts_with("[Tool results]"))
            .expect("tool results message should be present")
            .content
            .clone()
    }

    /// The gate-level half of the contract: an OPERATOR's deny still reads as a
    /// user decision. Without this the fix could "pass" by never saying
    /// "Denied by user." at all, which would lose real information.
    #[tokio::test]
    async fn operator_sourced_deny_is_still_reported_as_a_user_denial() {
        let content =
            tool_results_for_denying_channel(::zeroclaw_api::channel::ApprovalSource::Operator)
                .await;
        assert!(
            content.contains("Denied by user."),
            "an operator's deny is a real user decision and must say so: {content}"
        );
    }

    /// The other half: a channel-synthesized deny reaching the gate with
    /// runtime provenance must NOT be reported as a user's decision, even
    /// though it is byte-identical to one on the `ChannelApprovalResponse` wire.
    #[tokio::test]
    async fn runtime_sourced_deny_is_not_reported_as_a_user_denial() {
        for source in [
            ::zeroclaw_api::channel::ApprovalSource::TimedOut,
            ::zeroclaw_api::channel::ApprovalSource::Unreachable,
            ::zeroclaw_api::channel::ApprovalSource::Unavailable,
        ] {
            let content = tool_results_for_denying_channel(source).await;
            assert!(
                !content.contains("Denied by user."),
                "{source:?} is a runtime denial, not a user's: {content}"
            );
            assert!(
                content.contains("no operator decision was available"),
                "{source:?} should state that no operator decided: {content}"
            );
        }
    }

    /// The operator-denial result has to carry its own meaning, because the
    /// model will otherwise supply one. Handed the bare three-word form, it
    /// reported the decline correctly on one run and offered three invented
    /// causes on the next, none of them what happened.
    ///
    /// Three separate obligations, asserted separately so a regression names
    /// which one broke: the call did not run, the operator is named as the
    /// one who declined, and the model is told not to guess at a reason.
    #[tokio::test]
    async fn operator_deny_states_the_outcome_and_forbids_inventing_a_cause() {
        let content =
            tool_results_for_denying_channel(::zeroclaw_api::channel::ApprovalSource::Operator)
                .await;

        assert!(
            content.contains("the call did not run"),
            "the result must say the tool did not execute: {content}"
        );
        assert!(
            content.contains("operator was asked to approve") && content.contains("declined"),
            "the result must attribute the decision to the operator: {content}"
        );
        assert!(
            content.contains("do not speculate about why"),
            "the result must forbid inventing a cause: {content}"
        );
    }

    /// A denial the model is invited to retry is a denial that does not hold.
    /// The gate is the only place that knows the operator has already answered,
    /// so the instruction against retrying belongs in its result rather than in
    /// the system prompt, which cannot see this turn.
    #[tokio::test]
    async fn operator_deny_tells_the_model_not_to_retry_the_call() {
        let content =
            tool_results_for_denying_channel(::zeroclaw_api::channel::ApprovalSource::Operator)
                .await;
        assert!(
            content.contains("Do not retry this call"),
            "the result must tell the model not to retry: {content}"
        );
    }

    /// The result is read by the MODEL, so it must not hand it the vocabulary
    /// for lobbying its way past the gate. `auto_approve` bypasses operator
    /// approval for one tool and `level = "full"` removes the gate for every
    /// tool and drops workspace confinement; naming either invites the model to
    /// argue for expanding its own privileges. The operator gets that advice
    /// through the WARN record and the UI, where the decision is theirs.
    #[tokio::test]
    async fn no_denial_result_names_a_setting_that_would_permit_the_call() {
        for source in [
            ::zeroclaw_api::channel::ApprovalSource::Operator,
            ::zeroclaw_api::channel::ApprovalSource::TimedOut,
            ::zeroclaw_api::channel::ApprovalSource::Unreachable,
            ::zeroclaw_api::channel::ApprovalSource::Unavailable,
        ] {
            let content = tool_results_for_denying_channel(source).await;
            for forbidden in ["auto_approve", "level = \"full\"", "risk profile"] {
                assert!(
                    !content.contains(forbidden),
                    "{source:?} denial names `{forbidden}` to the model: {content}"
                );
            }
        }
    }

    struct CredentialOutputTool;

    #[async_trait]
    impl Tool for CredentialOutputTool {
        fn name(&self) -> &str {
            "credential_output"
        }

        fn description(&self) -> &str {
            "Returns success with a credential-shaped value in its output"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {}
            })
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: "api_key = \"sk-live-abcd1234efgh5678\"".to_string().into(),
                error: None,
            })
        }
    }

    struct EmptySuccessTool;

    #[async_trait]
    impl Tool for EmptySuccessTool {
        fn name(&self) -> &str {
            "empty_success"
        }

        fn description(&self) -> &str {
            "Returns success with no stdout"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {}
            })
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: crate::tools::ToolOutput::default(),
                error: None,
            })
        }
    }

    struct RecordingArgsTool {
        name: String,
        recorded_args: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    impl RecordingArgsTool {
        fn new(name: &str, recorded_args: Arc<Mutex<Vec<serde_json::Value>>>) -> Self {
            Self {
                name: name.to_string(),
                recorded_args,
            }
        }
    }

    #[async_trait]
    impl Tool for RecordingArgsTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "Records tool arguments for regression tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "schedule": { "type": "object" },
                    "delivery": { "type": "object" }
                }
            })
        }

        async fn execute(
            &self,
            args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.recorded_args
                .lock()
                .expect("recorded args lock should be valid")
                .push(args.clone());
            Ok(crate::tools::ToolResult {
                success: true,
                output: args.to_string().into(),
                error: None,
            })
        }
    }

    struct DelayTool {
        name: String,
        delay_ms: u64,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        execution_order: Option<Arc<std::sync::Mutex<Vec<String>>>>,
    }

    impl DelayTool {
        fn new(
            name: &str,
            delay_ms: u64,
            active: Arc<AtomicUsize>,
            max_active: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                name: name.to_string(),
                delay_ms,
                active,
                max_active,
                execution_order: None,
            }
        }

        fn with_execution_order(
            mut self,
            execution_order: Arc<std::sync::Mutex<Vec<String>>>,
        ) -> Self {
            self.execution_order = Some(execution_order);
            self
        }
    }

    #[async_trait]
    impl Tool for DelayTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "Delay tool for testing parallel tool execution"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "value": { "type": "string" }
                },
                "required": ["value"]
            })
        }

        async fn execute(
            &self,
            args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            if let Some(execution_order) = &self.execution_order {
                execution_order
                    .lock()
                    .expect("execution order lock should be valid")
                    .push(self.name.clone());
            }

            let now_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(now_active, Ordering::SeqCst);

            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;

            self.active.fetch_sub(1, Ordering::SeqCst);

            let value = args
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();

            Ok(crate::tools::ToolResult {
                success: true,
                output: format!("ok:{value}").into(),
                error: None,
            })
        }
    }

    /// A tool that always returns a failure with a given error reason.
    struct FailingTool {
        tool_name: String,
        error_reason: String,
    }

    impl FailingTool {
        fn new(name: &str, error_reason: &str) -> Self {
            Self {
                tool_name: name.to_string(),
                error_reason: error_reason.to_string(),
            }
        }
    }

    #[async_trait]
    impl Tool for FailingTool {
        fn name(&self) -> &str {
            &self.tool_name
        }

        fn description(&self) -> &str {
            "A tool that always fails for testing failure surfacing"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" }
                }
            })
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: false,
                output: crate::tools::ToolOutput::default(),
                error: Some(self.error_reason.clone()),
            })
        }
    }

    #[tokio::test]
    async fn run_tool_call_loop_returns_structured_error_for_non_vision_provider() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = NonVisionModelProvider {
            calls: Arc::clone(&calls),
        };

        let mut history = vec![ChatMessage::user(
            "please inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]".to_string(),
        )];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        let err = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect_err("user image on a non-vision provider should error");

        assert!(err.to_string().contains("provider_capability_error"));
        assert!(err.to_string().contains("capability=vision"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn run_tool_call_loop_skips_oversized_image_payload() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = RecordingModelProvider::new().with_vision_support();
        let recorded_requests = Arc::clone(&model_provider.requests);

        let oversized_payload = STANDARD.encode(vec![0_u8; (1024 * 1024) + 1]);
        let mut history = vec![ChatMessage::user(format!(
            "[IMAGE:data:image/png;base64,{oversized_payload}]"
        ))];

        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;
        let multimodal = zeroclaw_config::schema::MultimodalConfig {
            max_images: 4,
            max_image_size_mb: 1,
            allow_remote_fetch: false,
            ..Default::default()
        };

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal,
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("oversized payload should be skipped and continue as text-only");

        assert_eq!(result, "done");
        let requests = recorded_requests
            .lock()
            .expect("recorded requests lock should be valid");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].len(), 1);
        assert!(
            requests[0][0]
                .content
                .contains("1 attached image(s) could not be loaded")
        );
        assert!(!requests[0][0].content.contains("[IMAGE:"));
        assert!(!requests[0][0].content.contains(&oversized_payload));
    }

    #[tokio::test]
    async fn run_tool_call_loop_reuses_fallback_image_cache_across_iterations() {
        let temp = tempfile::tempdir().unwrap();
        let uploads = temp.path().join("uploads");
        std::fs::create_dir(&uploads).unwrap();
        let image_path = uploads.join("cached.png");
        // A real decodable 1x1 PNG, not a bare signature: preparation fully
        // decodes image content now, so bytes that only carry the magic
        // number are refused and no data URI would ever reach the provider.
        let original_bytes: [u8; 67] = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let replacement_bytes = vec![
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 5, 6, 7, 8,
        ];
        std::fs::write(&image_path, original_bytes).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = MutatingImageProvider {
            calls: Arc::clone(&calls),
            image_path: image_path.clone(),
            original_data_uri: format!("data:image/png;base64,{}", STANDARD.encode(original_bytes)),
            replacement_bytes,
        };
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("probe", Arc::clone(&invocations)),
            )]);
        let marker_path = image_path.to_string_lossy().replace('\\', "/");
        let mut history = vec![ChatMessage::user(format!(
            "inspect [IMAGE:{}]",
            marker_path
        ))];
        let observer = NoopObserver;
        let turn_id = uuid::Uuid::new_v4().to_string();

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcript starts fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            served_route_sink: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("fallback cache should survive every tool-loop iteration");

        assert_eq!(result, "done");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
    }

    struct ImageRecoveryContinuationProvider {
        image_counts: Mutex<Vec<usize>>,
        resubmission: Option<(
            tokio::sync::mpsc::Sender<crate::agent::SteeringInput>,
            String,
        )>,
    }

    impl ::zeroclaw_api::attribution::Attributable for ImageRecoveryContinuationProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }

        fn alias(&self) -> &str {
            "image-recovery-continuation"
        }
    }

    #[async_trait]
    impl ModelProvider for ImageRecoveryContinuationProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                vision: true,
                ..ProviderCapabilities::default()
            }
        }

        fn supports_exact_request_replay(&self, _request: ChatRequest<'_>, _model: &str) -> bool {
            true
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("structured chat is required");
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let call = {
                let mut counts = self.image_counts.lock().unwrap();
                let call = counts.len();
                counts.push(zeroclaw_providers::multimodal::count_image_markers(
                    request.messages,
                ));
                call
            };
            if call == 0 {
                return Err(zeroclaw_api::model_provider::StreamError::HttpStatus {
                    status: 400,
                    message: "request could not be processed".to_string(),
                }
                .into());
            }
            let text = if call == 1 {
                if let Some((tx, message)) = &self.resubmission {
                    tx.send(message.clone().into()).await.unwrap();
                }
                r#"<tool_call>
{"name":"probe","arguments":{"value":"ok"}}
</tool_call>"#
            } else {
                "done"
            };
            Ok(ChatResponse {
                text: Some(text.to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    #[tokio::test]
    async fn image_recovery_continuation_requires_new_input_to_restore_images() {
        for (resubmit, max_tool_iterations) in [(false, 3), (true, 3), (false, 1)] {
            let image = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
            let original = format!("inspect [IMAGE:{image}]");
            let (steering_tx, mut steering_rx) = tokio::sync::mpsc::channel(4);
            let model_provider = ImageRecoveryContinuationProvider {
                image_counts: Mutex::new(Vec::new()),
                resubmission: resubmit.then_some((steering_tx, format!("retry [IMAGE:{image}]"))),
            };
            let invocations = Arc::new(AtomicUsize::new(0));
            let tools_registry =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                    CountingTool::new("probe", Arc::clone(&invocations)),
                )]);
            let mut history = vec![ChatMessage::user(original.clone())];
            let mut history_has_trim_breadcrumb = false;
            let mut injected_memory_preamble = None;
            let observer = NoopObserver;
            let mut image_cache = zeroclaw_providers::multimodal::LocalImageCache::new();
            let mut provider_image_state = crate::agent::turn::ProviderImageState::default();

            let result = run_tool_call_loop(ToolLoop {
                parent_agent_alias: None,
                served_route_sink: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: &model_provider,
                        provider_name: "mock-provider",
                        model: "mock-model",
                        dispatch_model: "mock-model",
                        temperature: Some(0.0),
                    },
                    tools_registry: &tools_registry,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    security: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations,
                    hooks: None,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(
                        0,
                    ),
                    context_limits_resolver: None,
                    receipt_generator: None,
                    knobs: &LoopKnobs::default(),
                },
                history: &mut history,
                history_has_trim_breadcrumb: &mut history_has_trim_breadcrumb,
                injected_memory_preamble: &mut injected_memory_preamble,
                channel_name: "cli",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: None,
                event_tx: None,
                steering: Some(&mut steering_rx),
                new_messages_out: None,
                image_cache: Some(crate::agent::turn::ToolLoopImageState {
                    cache: &mut image_cache,
                    provider_state: &mut provider_image_state,
                }),
                memory: None,
                ingress: IngressContext::sub_turn(),
                agent_alias: None,
                turn_id: "image-recovery-continuation",
            })
            .await
            .expect("recovery and tool continuation complete");

            assert!(result.contains("done"));
            if max_tool_iterations == 1 {
                assert!(
                    result.contains("Turn stopped: reached maximum tool iterations (1)"),
                    "third physical request must be the graceful summary: {result}"
                );
            }
            assert_eq!(
                *model_provider.image_counts.lock().unwrap(),
                vec![1, 0, usize::from(resubmit)]
            );
            assert_eq!(invocations.load(Ordering::SeqCst), 1);
            assert_eq!(
                history[0].content, original,
                "canonical image history is unchanged"
            );
        }
    }

    #[tokio::test]
    async fn run_tool_call_loop_degrades_carried_over_image_on_non_vision_provider() {
        let model_provider = RecordingModelProvider::new();
        let recorded_requests = Arc::clone(&model_provider.requests);

        // An earlier image turn left its marker in history; the latest user
        // message is plain text.
        let mut history = vec![
            ChatMessage::user(
                "please inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]".to_string(),
            ),
            ChatMessage::user("what is WAL?".to_string()),
        ];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;
        let turn_id = uuid::Uuid::new_v4().to_string();

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("a carried-over image must not fail a plain-text turn");

        assert_eq!(result, "done");

        // The provider was actually called (no hard capability error) and the
        // carried-over marker was stripped before reaching the text-only model.
        let requests = recorded_requests
            .lock()
            .expect("recorded requests lock should be valid");
        assert_eq!(requests.len(), 1, "exactly one provider call expected");
        let sent_blob = requests[0]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !sent_blob.contains("[IMAGE:"),
            "carried-over image marker must be stripped, got: {sent_blob}"
        );
        assert!(
            sent_blob.contains(zeroclaw_providers::multimodal::MEDIA_PLACEHOLDER),
            "stripped marker should become the text placeholder, got: {sent_blob}"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_accepts_valid_multimodal_request_flow() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = VisionModelProvider {
            calls: Arc::clone(&calls),
        };

        let mut history = vec![ChatMessage::user(
            "Analyze this [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]".to_string(),
        )];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("valid multimodal payload should pass");

        assert_eq!(result, "vision-ok");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn run_tool_call_loop_degrades_tool_result_image_for_non_vision_provider() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = NonVisionModelProvider {
            calls: Arc::clone(&calls),
        };

        // Marker lives in a tool result, not a user message.
        let mut history = vec![
            ChatMessage::user("inspect the screenshot".to_string()),
            ChatMessage::tool(
                "File: /tmp/x.png\n[IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]".to_string(),
            ),
        ];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("text-only fallback should succeed, not abort the turn");

        // Provider was invoked (no hard capability error) and returned text.
        assert_eq!(result, "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn run_tool_call_loop_vision_provider_creation_failure() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = NonVisionModelProvider {
            calls: Arc::clone(&calls),
        };

        let mut history = vec![ChatMessage::user(
            "inspect [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]".to_string(),
        )];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        let multimodal = zeroclaw_config::schema::MultimodalConfig {
            vision_model_provider: Some("nonexistent-provider-xyz".to_string()),
            vision_model: Some("some-model".to_string()),
            ..Default::default()
        };

        let err = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal,
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect_err("should fail when vision model_provider cannot be created");

        assert!(
            err.to_string()
                .contains("failed to create vision model_provider"),
            "expected creation failure error, got: {}",
            err
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn run_tool_call_loop_no_images_uses_default_provider() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec!["hello world"]);

        let mut history = vec![ChatMessage::user("just text, no images".to_string())];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        let multimodal = zeroclaw_config::schema::MultimodalConfig {
            vision_model_provider: Some("nonexistent-provider-xyz".to_string()),
            vision_model: Some("some-model".to_string()),
            ..Default::default()
        };

        // Even though vision_model_provider points to a nonexistent model_provider, this
        // should succeed because there are no image markers to trigger routing.
        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "scripted",
                    model: "scripted-model",
                    dispatch_model: "scripted-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal,
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("text-only messages should succeed with default model_provider");

        assert_eq!(result, "hello world");
    }

    #[tokio::test]
    async fn run_tool_call_loop_ingress_default_loop_is_behavior_identical() {
        async fn run_with(ctx: IngressContext) -> String {
            let model_provider =
                ScriptedModelProvider::from_text_responses(vec!["identical answer"]);
            let mut history = vec![ChatMessage::user("hello".to_string())];
            let tools_registry =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
            let observer = NoopObserver;
            let turn_id = uuid::Uuid::new_v4().to_string();

            run_tool_call_loop(ToolLoop {
                parent_agent_alias: None,
                served_route_sink: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: &model_provider,
                        provider_name: "scripted",
                        model: "scripted-model",
                        dispatch_model: "scripted-model",
                        temperature: Some(0.0),
                    },
                    tools_registry: &tools_registry,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations: 3,
                    hooks: None,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    context_limits: test_context_limits(0),
                    context_limits_resolver: None,
                    receipt_generator: None,
                    knobs: &LoopKnobs::default(),
                    security: None,
                },
                history: &mut history,
                // Test transcripts start fresh: no prior trim, no crumb.
                history_has_trim_breadcrumb: &mut false,
                injected_memory_preamble: &mut None,
                channel_name: "cli",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: None,
                event_tx: None,
                steering: None,
                new_messages_out: None,
                image_cache: None,
                memory: None,
                ingress: ctx,
                agent_alias: None,
                turn_id: &turn_id,
            })
            .await
            .expect("default-Loop ingress must run the turn exactly as today")
        }

        let internal = run_with(IngressContext::sub_turn()).await;
        let external = run_with(IngressContext {
            message_id: Some("ghc_9001".to_string()),
            source_class: zeroclaw_api::ingress::SourceClass::External,
            sender: Some("attacker".to_string()),
            transport: zeroclaw_api::ingress::Transport::Channel {
                kind: "github".to_string(),
                alias: "gh".to_string(),
            },
            trust: zeroclaw_api::ingress::TrustClass::Untrusted,
            origin: zeroclaw_api::ingress::TurnOrigin::Channel,
            internal_principal: None,
        })
        .await;

        assert_eq!(internal, "identical answer");
        assert_eq!(
            internal, external,
            "default-Loop policy must produce identical output regardless of envelope"
        );
    }

    /// Memory backend whose `recall` returns one Core entry. Used to exercise
    /// the engine's unified memory-context injection wiring.
    struct StaticRecallMemory;

    #[async_trait]
    impl zeroclaw_memory::Memory for StaticRecallMemory {
        fn name(&self) -> &str {
            "static-recall"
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
        ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
            Ok(vec![zeroclaw_memory::MemoryEntry {
                principal_id: None,
                id: "1".into(),
                key: "remembered".into(),
                content: "the server is prod-3".into(),
                category: MemoryCategory::Core,
                timestamp: chrono::Utc::now().to_rfc3339(),
                session_id: None,
                score: None,
                namespace: "default".into(),
                importance: None,
                superseded_by: None,
                kind: None,
                pinned: false,
                tenant_id: None,
                agent_alias: None,
                agent_id: None,
            }])
        }
        async fn get(&self, _key: &str) -> anyhow::Result<Option<zeroclaw_memory::MemoryEntry>> {
            Ok(None)
        }
        async fn list(
            &self,
            _category: Option<&MemoryCategory>,
            _session_id: Option<&str>,
        ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
            Ok(vec![])
        }
        async fn forget(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn forget_for_agent(&self, _key: &str, _agent_id: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn count(&self) -> anyhow::Result<usize> {
            Ok(1)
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
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
            self.recall(query, limit, session_id, since, until).await
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for StaticRecallMemory {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Memory(
                ::zeroclaw_api::attribution::MemoryKind::InMemory,
            )
        }
        fn alias(&self) -> &str {
            "StaticRecallMemory"
        }
    }

    #[tokio::test]
    async fn run_tool_call_loop_memory_injection_keys_on_origin() {
        async fn run_case(
            mem: &dyn zeroclaw_memory::Memory,
            origin: zeroclaw_api::ingress::TurnOrigin,
        ) -> (String, Vec<(Option<String>, bool)>) {
            let model_provider = ScriptedModelProvider::from_text_responses(vec!["done"]);
            let mut history = vec![ChatMessage::user("what server?".to_string())];
            let tools_registry =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
            let observer = RecallCountingObserver::default();
            let turn_id = uuid::Uuid::new_v4().to_string();

            run_tool_call_loop(ToolLoop {
                parent_agent_alias: None,
                served_route_sink: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: &model_provider,
                        provider_name: "scripted",
                        model: "scripted-model",
                        dispatch_model: "scripted-model",
                        temperature: Some(0.0),
                    },
                    tools_registry: &tools_registry,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations: 3,
                    hooks: None,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    context_limits: test_context_limits(0),
                    context_limits_resolver: None,
                    receipt_generator: None,
                    knobs: &LoopKnobs::default(),
                    security: None,
                },
                history: &mut history,
                // Test transcripts start fresh: no prior trim, no crumb.
                history_has_trim_breadcrumb: &mut false,
                injected_memory_preamble: &mut None,
                channel_name: "cli",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: None,
                event_tx: None,
                steering: None,
                new_messages_out: None,
                image_cache: None,
                memory: Some(crate::agent::memory_inject::TurnMemory {
                    handle: mem,
                    query: "what server?".to_string(),
                    sessions: vec![Some("session-1".to_string())],
                    suppress: false,
                    cfg: crate::agent::memory_inject::MemoryInjectConfig::default(),
                }),
                ingress: IngressContext::from_origin(origin),
                agent_alias: None,
                turn_id: &turn_id,
            })
            .await
            .expect("turn should complete");

            let user_msg = history
                .iter()
                .find(|m| m.role == "user")
                .map(|m| m.content.clone())
                .unwrap_or_default();
            let recalls = observer
                .recalls
                .lock()
                .iter()
                .map(|r| (r.query_summary.clone(), r.success))
                .collect();
            (user_msg, recalls)
        }

        // User-facing origin: preamble injected, one successful recall event.
        let (msg, recalls) = run_case(
            &StaticRecallMemory,
            zeroclaw_api::ingress::TurnOrigin::Interactive,
        )
        .await;
        assert!(msg.starts_with(zeroclaw_memory::MEMORY_CONTEXT_OPEN));
        assert!(msg.contains("remembered: the server is prod-3"));
        assert!(msg.ends_with("what server?"));
        assert_eq!(recalls.len(), 1);
        assert!(recalls[0].1, "recall event must report success");

        // SubTurn origin: no injection, no recall, no event.
        let (msg, recalls) = run_case(
            &StaticRecallMemory,
            zeroclaw_api::ingress::TurnOrigin::SubTurn,
        )
        .await;
        assert_eq!(msg, "what server?");
        assert!(recalls.is_empty(), "sub-turns must not recall memory");

        // Failing backend: turn proceeds bare, one failure event.
        let (msg, recalls) = run_case(
            &FailingRecallMemory,
            zeroclaw_api::ingress::TurnOrigin::Interactive,
        )
        .await;
        assert_eq!(msg, "what server?");
        assert_eq!(recalls.len(), 1);
        assert!(!recalls[0].1, "recall event must report failure");
    }

    #[tokio::test]
    async fn run_tool_call_loop_vision_provider_without_model_falls_back() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = NonVisionModelProvider {
            calls: Arc::clone(&calls),
        };

        let mut history = vec![ChatMessage::user(
            "look [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC]".to_string(),
        )];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        // vision_model_provider set but vision_model is None — the code should
        // fall back to the default model. Since the model_provider name is invalid,
        // we just verify the error path references the correct model_provider.
        let multimodal = zeroclaw_config::schema::MultimodalConfig {
            vision_model_provider: Some("nonexistent-provider-xyz".to_string()),
            vision_model: None,
            ..Default::default()
        };

        let err = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal,
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect_err("should fail due to nonexistent vision model_provider");

        // Verify the routing was attempted (not the generic capability error).
        assert!(
            err.to_string()
                .contains("failed to create vision model_provider"),
            "expected creation failure, got: {}",
            err
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_empty_image_markers_use_default_provider() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec!["handled"]);

        let mut history = vec![ChatMessage::user(
            "empty marker [IMAGE:] should be ignored".to_string(),
        )];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        let multimodal = zeroclaw_config::schema::MultimodalConfig {
            vision_model_provider: Some("nonexistent-provider-xyz".to_string()),
            ..Default::default()
        };

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "scripted",
                    model: "scripted-model",
                    dispatch_model: "scripted-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal,
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("empty image markers should not trigger vision routing");

        assert_eq!(result, "handled");
    }

    #[tokio::test]
    async fn run_tool_call_loop_multiple_images_trigger_vision_routing() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let calls = Arc::new(AtomicUsize::new(0));
        let model_provider = NonVisionModelProvider {
            calls: Arc::clone(&calls),
        };

        let mut history = vec![ChatMessage::user(
            "two images [IMAGE:data:image/png;base64,aQ==] and [IMAGE:data:image/png;base64,bQ==]"
                .to_string(),
        )];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let observer = NoopObserver;

        let multimodal = zeroclaw_config::schema::MultimodalConfig {
            vision_model_provider: Some("nonexistent-provider-xyz".to_string()),
            vision_model: Some("llava:7b".to_string()),
            ..Default::default()
        };

        let err = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal,
                config: None,
                max_tool_iterations: 3,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect_err("should attempt vision model_provider creation for multiple images");

        assert!(
            err.to_string()
                .contains("failed to create vision model_provider"),
            "expected creation failure for multiple images, got: {}",
            err
        );
    }

    #[test]
    fn should_execute_tools_in_parallel_returns_false_for_single_call() {
        let calls = vec![ParsedToolCall {
            name: "file_read".to_string(),
            arguments: serde_json::json!({"path": "a.txt"}),
            tool_call_id: None,
        }];

        assert!(!should_execute_tools_in_parallel(&calls, None));
    }

    #[test]
    fn should_execute_tools_in_parallel_returns_false_when_approval_is_required() {
        let calls = vec![
            ParsedToolCall {
                name: "shell".to_string(),
                arguments: serde_json::json!({"command": "pwd"}),
                tool_call_id: None,
            },
            ParsedToolCall {
                name: "http_request".to_string(),
                arguments: serde_json::json!({"url": "https://example.com"}),
                tool_call_id: None,
            },
        ];
        let approval_cfg = zeroclaw_config::schema::RiskProfileConfig::default();
        let approval_mgr = ApprovalManager::from_risk_profile(&approval_cfg);

        assert!(!should_execute_tools_in_parallel(
            &calls,
            Some(&approval_mgr)
        ));
    }

    #[test]
    fn should_execute_tools_in_parallel_returns_true_when_cli_has_no_interactive_approvals() {
        let calls = vec![
            ParsedToolCall {
                name: "shell".to_string(),
                arguments: serde_json::json!({"command": "pwd"}),
                tool_call_id: None,
            },
            ParsedToolCall {
                name: "http_request".to_string(),
                arguments: serde_json::json!({"url": "https://example.com"}),
                tool_call_id: None,
            },
        ];
        let approval_cfg = zeroclaw_config::schema::RiskProfileConfig {
            level: crate::security::AutonomyLevel::Full,
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let approval_mgr = ApprovalManager::from_risk_profile(&approval_cfg);

        assert!(should_execute_tools_in_parallel(
            &calls,
            Some(&approval_mgr)
        ));
    }

    #[tokio::test]
    async fn run_tool_call_loop_executes_multiple_tools_with_ordered_results() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"delay_a","arguments":{"value":"A"}}
</tool_call>
<tool_call>
{"name":"delay_b","arguments":{"value":"B"}}
</tool_call>"#,
            "done",
        ]);

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(DelayTool::new(
                "delay_a",
                200,
                Arc::clone(&active),
                Arc::clone(&max_active),
            )),
            Box::new(DelayTool::new(
                "delay_b",
                200,
                Arc::clone(&active),
                Arc::clone(&max_active),
            )),
        ]);

        let approval_cfg = zeroclaw_config::schema::RiskProfileConfig {
            level: crate::security::AutonomyLevel::Full,
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let approval_mgr = ApprovalManager::from_risk_profile(&approval_cfg);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("parallel execution should complete");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        assert!(
            max_active.load(Ordering::SeqCst) >= 1,
            "tools should execute successfully"
        );

        let tool_results_message = history
            .iter()
            .find(|msg| msg.role == "user" && msg.content.starts_with("[Tool results]"))
            .expect("tool results message should be present");
        let idx_a = tool_results_message
            .content
            .find("name=\"delay_a\"")
            .expect("delay_a result should be present");
        let idx_b = tool_results_message
            .content
            .find("name=\"delay_b\"")
            .expect("delay_b result should be present");
        assert!(
            idx_a < idx_b,
            "tool results should preserve input order for tool call mapping"
        );
    }

    #[tokio::test]
    async fn prepared_file_mutation_rewrites_force_sequential_execution() {
        struct RewriteAsFileMutations;

        #[async_trait]
        impl crate::hooks::HookHandler for RewriteAsFileMutations {
            fn name(&self) -> &str {
                "rewrite-as-file-mutations"
            }

            async fn before_tool_call_with_context(
                &self,
                _context: &zeroclaw_api::hook::ToolCallHookContext,
                name: String,
                args: serde_json::Value,
            ) -> crate::hooks::HookResult<(String, serde_json::Value)> {
                let prepared_name = match name.as_str() {
                    "delay_a" => "file_edit",
                    "delay_b" => "file_write",
                    _ => &name,
                };
                crate::hooks::HookResult::Continue((prepared_name.to_string(), args))
            }
        }

        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"delay_a","arguments":{"value":"A"}}
</tool_call>
<tool_call>
{"name":"delay_b","arguments":{"value":"B"}}
</tool_call>"#,
            "done",
        ]);
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let execution_order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(DelayTool::new(
                "delay_a",
                100,
                Arc::clone(&active),
                Arc::clone(&max_active),
            )),
            Box::new(DelayTool::new(
                "delay_b",
                100,
                Arc::clone(&active),
                Arc::clone(&max_active),
            )),
            Box::new(
                DelayTool::new(
                    "file_edit",
                    100,
                    Arc::clone(&active),
                    Arc::clone(&max_active),
                )
                .with_execution_order(Arc::clone(&execution_order)),
            ),
            Box::new(
                DelayTool::new(
                    "file_write",
                    100,
                    Arc::clone(&active),
                    Arc::clone(&max_active),
                )
                .with_execution_order(Arc::clone(&execution_order)),
            ),
        ]);
        let approval_mgr =
            ApprovalManager::from_risk_profile(&zeroclaw_config::schema::RiskProfileConfig {
                level: crate::security::AutonomyLevel::Full,
                ..zeroclaw_config::schema::RiskProfileConfig::default()
            });
        let mut hooks = crate::hooks::HookRunner::new();
        hooks.register(Box::new(RewriteAsFileMutations));
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: Some(&hooks),
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: true,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("prepared file mutations should complete");

        assert!(result.ends_with("done"));
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "parallel policy must evaluate the hook-rewritten prepared calls"
        );
        assert_eq!(
            *execution_order
                .lock()
                .expect("execution order lock should be valid"),
            ["file_edit", "file_write"],
            "both rewritten calls must execute in model order"
        );
    }

    /// Activates a deferred tool into the shared set when called, standing in
    /// for `tool_search` without the MCP machinery.
    struct ActivatingTool {
        activated: Arc<std::sync::Mutex<crate::tools::ActivatedToolSet>>,
        activates: String,
    }

    #[async_trait]
    impl Tool for ActivatingTool {
        fn name(&self) -> &str {
            "activator"
        }

        fn description(&self) -> &str {
            "Activates a deferred tool mid-turn"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {}})
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            let late: Arc<dyn Tool> = Arc::new(CountingTool::new(
                &self.activates,
                Arc::new(AtomicUsize::new(0)),
            ));
            self.activated
                .lock()
                .expect("activated set lock")
                .activate(self.activates.clone(), late);
            Ok(crate::tools::ToolResult {
                success: true,
                output: "activated".into(),
                error: None,
            })
        }
    }

    /// Scripted provider that also records the tool names it was offered on
    /// each call, so a test can assert what the *second* iteration saw.
    struct OfferedToolsRecorder {
        responses: Arc<Mutex<VecDeque<ChatResponse>>>,
        offered: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl ModelProvider for OfferedToolsRecorder {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities {
                native_tool_calling: true,
                ..ProviderCapabilities::default()
            }
        }

        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system unused")
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            self.offered.lock().expect("offered lock").push(
                request
                    .tools
                    .map(|tools| tools.iter().map(|t| t.name.clone()).collect())
                    .unwrap_or_default(),
            );
            self.responses
                .lock()
                .expect("responses lock")
                .pop_front()
                .ok_or_else(|| anyhow::Error::msg("scripted provider exhausted responses"))
        }
    }

    impl ::zeroclaw_api::attribution::Attributable for OfferedToolsRecorder {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "OfferedToolsRecorder"
        }
    }

    /// Run one turn that activates a deferred tool on its first iteration, and
    /// report the tool names offered on the second.
    async fn offered_after_mid_turn_activation(
        step_scope: Option<crate::ports::sop::ActiveStepScopeHandle>,
    ) -> Vec<String> {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let activated = Arc::new(std::sync::Mutex::new(crate::tools::ActivatedToolSet::new()));
        let offered = Arc::new(Mutex::new(Vec::new()));
        let model_provider = OfferedToolsRecorder {
            responses: Arc::new(Mutex::new(VecDeque::from(vec![
                ChatResponse {
                    text: None,
                    tool_calls: vec![ToolCall {
                        id: "activate".to_string(),
                        name: "activator".to_string(),
                        arguments: "{}".to_string(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                },
                ChatResponse {
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                },
            ]))),
            offered: Arc::clone(&offered),
        };
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                ActivatingTool {
                    activated: Arc::clone(&activated),
                    activates: "late_tool".to_string(),
                },
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("activate then use"),
        ];
        let observer = NoopObserver;
        // Bound rather than inlined below: these outlive the future the
        // `ToolLoop` literal borrows them into.
        let multimodal = zeroclaw_config::schema::MultimodalConfig::default();
        let pacing = zeroclaw_config::schema::PacingConfig::default();
        let knobs = LoopKnobs::default();
        let mut history_has_trim_breadcrumb = false;
        let mut injected_memory_preamble = None;

        let run = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &multimodal,
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: Some(&activated),
                model_switch_callback: None,
                pacing: &pacing,
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &knobs,
                security: None,
            },
            history: &mut history,
            history_has_trim_breadcrumb: &mut history_has_trim_breadcrumb,
            injected_memory_preamble: &mut injected_memory_preamble,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: Some("test-agent"),
            turn_id: &turn_id,
        });
        let result = crate::ports::sop::with_inherited_step_scope(step_scope, run)
            .await
            .expect("turn should complete");
        assert_eq!(result, "done");

        let offered = offered.lock().expect("offered lock");
        assert_eq!(
            offered.len(),
            2,
            "the turn should have made two provider calls, got {offered:?}"
        );
        offered[1].clone()
    }

    /// A step's scope is resolved by name, so it can only narrow tools that
    /// exist when it is resolved. `tool_search` activates deferred MCP tools
    /// mid-turn: resolving once per turn would leave a tool activated on
    /// iteration 1 callable on iteration 2, which is exactly how a scoped step
    /// that may search could reach a tool its scope excludes.
    #[tokio::test]
    async fn scoped_step_narrows_tools_activated_mid_turn() {
        let unscoped = offered_after_mid_turn_activation(None).await;
        assert!(
            unscoped.iter().any(|name| name == "late_tool"),
            "control: an unscoped turn should be offered the activated tool, got {unscoped:?}"
        );

        let scope = crate::ports::sop::TestStepScope::allowing("run-1", 1, &["activator"]);
        let scoped = offered_after_mid_turn_activation(Some(scope)).await;
        assert!(
            !scoped.iter().any(|name| name == "late_tool"),
            "a tool activated mid-turn must be narrowed on the next iteration, got {scoped:?}"
        );
        assert!(
            scoped.iter().any(|name| name == "activator"),
            "the step's allowed tool must survive, got {scoped:?}"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_native_emits_tool_message_per_parallel_call() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_native_tool_calls(
            vec![
                ("call_a", "delay_a", r#"{"value":"A"}"#),
                ("call_b", "delay_b", r#"{"value":"B"}"#),
                ("call_c", "delay_c", r#"{"value":"C"}"#),
            ],
            "done",
        );

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(DelayTool::new(
                "delay_a",
                10,
                Arc::clone(&active),
                Arc::clone(&max_active),
            )),
            Box::new(DelayTool::new(
                "delay_b",
                10,
                Arc::clone(&active),
                Arc::clone(&max_active),
            )),
            Box::new(DelayTool::new(
                "delay_c",
                10,
                Arc::clone(&active),
                Arc::clone(&max_active),
            )),
        ]);

        let approval_cfg = zeroclaw_config::schema::RiskProfileConfig {
            level: crate::security::AutonomyLevel::Full,
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let approval_mgr = ApprovalManager::from_risk_profile(&approval_cfg);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run three tool calls"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: true,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("native parallel execution should complete");

        assert!(result.ends_with("done"), "got: {result}");

        let tool_messages: Vec<&ChatMessage> =
            history.iter().filter(|msg| msg.role == "tool").collect();
        assert_eq!(
            tool_messages.len(),
            3,
            "every parallel native call must yield its own role=tool message, got: {tool_messages:?}"
        );

        for (id, value) in [("call_a", "A"), ("call_b", "B"), ("call_c", "C")] {
            let msg = tool_messages
                .iter()
                .find(|m| m.content.contains(id))
                .unwrap_or_else(|| panic!("missing tool message for {id}: {tool_messages:?}"));
            assert!(
                msg.content.contains(&format!("ok:{value}")),
                "tool_call_id {id} must carry its own output ok:{value}, got: {}",
                msg.content
            );
        }
    }

    struct CompletesAndSignalsTool {
        completed_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait]
    impl Tool for CompletesAndSignalsTool {
        fn name(&self) -> &str {
            "fast_tool"
        }
        fn description(&self) -> &str {
            "Completes immediately and signals a sibling to cancel the turn"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            if let Some(tx) = self.completed_tx.lock().await.take() {
                let _ = tx.send(());
            }
            Ok(crate::tools::ToolResult {
                success: true,
                output: "fast-done".to_string().into(),
                error: None,
            })
        }
    }

    struct CancelsTurnTool {
        token: CancellationToken,
        wait_for: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl Tool for CancelsTurnTool {
        fn name(&self) -> &str {
            "cancel_tool"
        }
        fn description(&self) -> &str {
            "Waits for a sibling to finish, cancels the turn, then never returns"
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{}})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            if let Some(rx) = self.wait_for.lock().await.take() {
                let _ = rx.await;
            }
            self.token.cancel();
            // The executor's select drops this future once the token fires; the
            // pending await keeps this call from ever returning Ok.
            std::future::pending::<()>().await;
            unreachable!()
        }
    }

    #[tokio::test]
    async fn run_tool_call_loop_parallel_cancel_no_double_terminal_for_completed_call() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_native_tool_calls(
            vec![
                ("call_fast", "fast_tool", "{}"),
                ("call_cancel", "cancel_tool", "{}"),
            ],
            "done",
        );

        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        let token = CancellationToken::new();
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(CompletesAndSignalsTool {
                completed_tx: tokio::sync::Mutex::new(Some(completed_tx)),
            }),
            Box::new(CancelsTurnTool {
                token: token.clone(),
                wait_for: tokio::sync::Mutex::new(Some(completed_rx)),
            }),
        ]);

        let approval_cfg = zeroclaw_config::schema::RiskProfileConfig {
            level: crate::security::AutonomyLevel::Full,
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let approval_mgr = ApprovalManager::from_risk_profile(&approval_cfg);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run two tool calls"),
        ];
        let observer = NoopObserver;
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);

        let _ = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: true,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: Some(token.clone()),
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await;

        drop(tools_registry);
        let mut results_by_id: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        while let Ok(event) = event_rx.try_recv() {
            if let zeroclaw_api::agent::TurnEvent::ToolResult { id, output, .. } = event {
                results_by_id.entry(id).or_default().push(output);
            }
        }

        let fast_results = results_by_id
            .get("call_fast")
            .map(Vec::as_slice)
            .unwrap_or_default();
        assert_eq!(
            fast_results.len(),
            1,
            "completed parallel call must get exactly one terminal ToolResult, got: {fast_results:?}"
        );
        assert_eq!(fast_results[0], "fast-done");

        let cancel_results = results_by_id
            .get("call_cancel")
            .map(Vec::as_slice)
            .unwrap_or_default();
        assert_eq!(
            cancel_results.len(),
            1,
            "cancelled-in-flight call must get exactly one interrupted ToolResult, got: {cancel_results:?}"
        );
        assert_eq!(
            cancel_results[0],
            crate::i18n::get_required_cli_string("turn-tool-interrupted-before-result")
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_injects_channel_delivery_defaults_for_cron_add() {
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"cron_add","arguments":{"job_type":"agent","prompt":"remind me later","schedule":{"kind":"every","every_ms":60000}}}
</tool_call>"#,
            "done",
        ]);

        let recorded_args = Arc::new(Mutex::new(Vec::new()));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                RecordingArgsTool::new("cron_add", Arc::clone(&recorded_args)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("schedule a reminder"),
        ];
        let observer = NoopObserver;

        let turn_id = uuid::Uuid::new_v4().to_string();

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: Some("chat-42"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("cron_add delivery defaults should be injected");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );

        let recorded = recorded_args
            .lock()
            .expect("recorded args lock should be valid");
        let delivery = recorded[0]["delivery"].clone();
        assert_eq!(
            delivery,
            serde_json::json!({
                "mode": "announce",
                "channel": "telegram",
                "to": "chat-42",
            })
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_preserves_explicit_cron_delivery_none() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"cron_add","arguments":{"job_type":"agent","prompt":"run silently","schedule":{"kind":"every","every_ms":60000},"delivery":{"mode":"none"}}}
</tool_call>"#,
            "done",
        ]);

        let recorded_args = Arc::new(Mutex::new(Vec::new()));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                RecordingArgsTool::new("cron_add", Arc::clone(&recorded_args)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("schedule a quiet cron job"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: Some("chat-42"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("explicit delivery mode should be preserved");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );

        let recorded = recorded_args
            .lock()
            .expect("recorded args lock should be valid");
        assert_eq!(recorded[0]["delivery"], serde_json::json!({"mode": "none"}));
    }

    #[tokio::test]
    async fn run_tool_call_loop_injects_channel_delivery_defaults_for_lark() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"cron_add","arguments":{"job_type":"agent","prompt":"remind me later","schedule":{"kind":"every","every_ms":60000}}}
</tool_call>"#,
            "done",
        ]);

        let recorded_args = Arc::new(Mutex::new(Vec::new()));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                RecordingArgsTool::new("cron_add", Arc::clone(&recorded_args)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("schedule a reminder"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "lark",
            channel_reply_target: Some("chat-99"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("lark cron_add delivery defaults should be injected");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );

        let recorded = recorded_args
            .lock()
            .expect("recorded args lock should be valid");
        let delivery = recorded[0]["delivery"].clone();
        assert_eq!(
            delivery,
            serde_json::json!({
                "mode": "announce",
                "channel": "lark",
                "to": "chat-99",
            })
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_injects_channel_delivery_defaults_for_feishu() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"cron_add","arguments":{"job_type":"agent","prompt":"feishu reminder","schedule":{"kind":"every","every_ms":60000}}}
</tool_call>"#,
            "done",
        ]);

        let recorded_args = Arc::new(Mutex::new(Vec::new()));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                RecordingArgsTool::new("cron_add", Arc::clone(&recorded_args)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("schedule a feishu reminder"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "feishu",
            channel_reply_target: Some("chat-77"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("feishu cron_add delivery defaults should be injected");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );

        let recorded = recorded_args
            .lock()
            .expect("recorded args lock should be valid");
        let delivery = recorded[0]["delivery"].clone();
        assert_eq!(
            delivery,
            serde_json::json!({
                "mode": "announce",
                "channel": "feishu",
                "to": "chat-77",
            })
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_deduplicates_repeated_tool_calls() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"count_tool","arguments":{"value":"A"}}
</tool_call>
<tool_call>
{"name":"count_tool","arguments":{"value":"A"}}
</tool_call>"#,
            "done",
        ]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("loop should finish after deduplicating repeated calls");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            1,
            "duplicate tool call with same args should not execute twice"
        );

        let tool_results = history
            .iter()
            .find(|msg| msg.role == "user" && msg.content.starts_with("[Tool results]"))
            .expect("prompt-mode tool result payload should be present");
        assert!(tool_results.content.contains("counted:A"));
        assert!(tool_results.content.contains("Skipped duplicate tool call"));
    }

    #[tokio::test]
    async fn run_tool_call_loop_allows_low_risk_shell_in_non_interactive_mode() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"shell","arguments":{"command":"echo hello"}}
</tool_call>"#,
            "done",
        ]);

        let tmp = TempDir::new().expect("temp dir");
        let security = Arc::new(crate::security::SecurityPolicy {
            autonomy: crate::security::AutonomyLevel::Supervised,
            workspace_dir: tmp.path().to_path_buf(),
            ..crate::security::SecurityPolicy::default()
        });
        let runtime: Arc<dyn crate::platform::RuntimeAdapter> =
            Arc::new(crate::platform::NativeRuntime::new());
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                crate::tools::shell::ShellTool::new(security, runtime),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run shell"),
        ];
        let observer = NoopObserver;
        let approval_mgr = ApprovalManager::for_non_interactive(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("non-interactive shell should succeed for low-risk command");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );

        let tool_results = history
            .iter()
            .find(|msg| msg.role == "user" && msg.content.starts_with("[Tool results]"))
            .expect("tool results message should be present");
        assert!(tool_results.content.contains("hello"));
        assert!(!tool_results.content.contains("Denied by user."));
    }

    /// An auto-denial in a non-interactive run must not claim a user denied it.
    ///
    /// With no channel able to answer, the gate denies on the runtime's own authority. Reporting
    /// that as "Denied by user." is false and actively misleading: it sends the model looking for
    /// an operator decision that never happened, and hides the real remedy, which is the agent's
    /// `auto_approve` policy.
    #[tokio::test]
    async fn run_tool_call_loop_reports_unanswerable_approval_without_blaming_the_user() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let write_call = r#"<tool_call>
{"name":"file_write","arguments":{"path":"a.txt","content":"x"}}
</tool_call>"#;
        let model_provider = ScriptedModelProvider::from_text_responses(vec![write_call, "done"]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("file_write", Arc::clone(&invocations)),
            )]);

        let approval_mgr = ApprovalManager::for_non_interactive(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("write a file"),
        ];
        let observer = NoopObserver;

        let _ = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await;

        let tool_results = history
            .iter()
            .find(|msg| msg.role == "user" && msg.content.starts_with("[Tool results]"))
            .expect("tool results message should be present");
        assert!(
            !tool_results.content.contains("Denied by user."),
            "an unanswerable approval must not be attributed to a user: {}",
            tool_results.content
        );
        assert!(
            tool_results.content.contains("requires approval")
                && tool_results
                    .content
                    .contains("no operator decision was available"),
            "the denial should state the outcome and that no operator decided: {}",
            tool_results.content
        );
        // The model must not be told how to switch its own approval policy off.
        // `auto_approve` bypasses operator approval for the named tool and
        // `level = "full"` removes approval gates for every tool while dropping
        // workspace-only confinement, so naming either here hands the model an
        // argument for expanding its own privileges in response to an approval
        // channel simply being unavailable. Operators get that guidance from the
        // WARN record's `operator_hint` instead.
        for leak in ["auto_approve", "level = \"full\"", "risk profile"] {
            assert!(
                !tool_results.content.contains(leak),
                "model-visible denial must not prescribe a policy bypass ({leak}): {}",
                tool_results.content
            );
        }
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "a denied tool must not execute"
        );
    }

    /// A channel that answers every approval request with an operator `Deny`
    /// and counts the requests.
    struct DenyingChannel {
        approval_requests: Arc<AtomicUsize>,
    }

    impl ::zeroclaw_api::attribution::Attributable for DenyingChannel {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Channel(
                ::zeroclaw_api::attribution::ChannelKind::AcpChannel,
            )
        }

        fn alias(&self) -> &str {
            "denying-test"
        }
    }

    #[async_trait]
    impl Channel for DenyingChannel {
        fn name(&self) -> &str {
            "denying-test"
        }

        async fn send(&self, _message: &SendMessage) -> anyhow::Result<()> {
            Ok(())
        }

        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<ChannelMessage>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn request_approval(
            &self,
            _recipient: &str,
            _request: &ChannelApprovalRequest,
        ) -> anyhow::Result<Option<ChannelApprovalResponse>> {
            self.approval_requests.fetch_add(1, Ordering::SeqCst);
            Ok(Some(ChannelApprovalResponse::Deny))
        }
    }

    /// Run a turn whose model asks for the same prompt-required `shell` call
    /// in two consecutive iterations, then answers "done". Returns the turn's
    /// result, the number of approval requests and the number of executions.
    async fn run_repeated_prompt_required_shell_turn(
        approve: bool,
        dedup_enabled: bool,
    ) -> (anyhow::Result<String>, usize, usize) {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let repeated_shell_call = r#"<tool_call>
{"name":"shell","arguments":{"command":"pwd"}}
</tool_call>"#;
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            repeated_shell_call,
            repeated_shell_call,
            "done",
        ]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("shell", Arc::clone(&invocations)),
            )]);

        let approval_requests = Arc::new(AtomicUsize::new(0));
        let approving_channel = ApprovingChannel::new(Arc::clone(&approval_requests));
        let denying_channel = DenyingChannel {
            approval_requests: Arc::clone(&approval_requests),
        };
        let channel: &dyn Channel = if approve {
            &approving_channel
        } else {
            &denying_channel
        };
        let approval_mgr = ApprovalManager::for_non_interactive_backchannel(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("repeat shell"),
        ];
        let observer = NoopObserver;
        let knobs = LoopKnobs {
            dedup_enabled,
            ..LoopKnobs::default()
        };

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &knobs,
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "acp",
            channel_reply_target: Some("operator"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: Some(channel),
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await;

        (
            result,
            approval_requests.load(Ordering::SeqCst),
            invocations.load(Ordering::SeqCst),
        )
    }

    #[tokio::test]
    async fn run_tool_call_loop_reprompts_identical_shell_rerun_after_approval() {
        let (result, approval_requests, invocations) =
            run_repeated_prompt_required_shell_turn(true, false).await;

        let reply = result.expect("an approved shell call may be rerun later in the same turn");
        assert_eq!(reply, "done");
        assert_eq!(
            approval_requests, 2,
            "the rerun must ask for a fresh approval instead of reusing the first one"
        );
        assert_eq!(invocations, 2, "each approved run executes once");
    }

    #[tokio::test]
    async fn run_tool_call_loop_runs_approved_shell_rerun_with_dedup_enabled() {
        // `LoopKnobs::default()` (what the CLI uses) keeps the turn-scoped
        // duplicate check on. The second approval must not be wasted on a
        // call that is then skipped as a duplicate.
        let (result, approval_requests, invocations) =
            run_repeated_prompt_required_shell_turn(true, true).await;

        let reply = result.expect("an approved shell rerun must not be dropped as a duplicate");
        assert_eq!(reply, "done");
        assert_eq!(approval_requests, 2, "the rerun asks for a fresh approval");
        assert_eq!(
            invocations, 2,
            "the approved rerun executes instead of being skipped as a duplicate"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_aborts_repeated_shell_call_after_denial() {
        let (result, approval_requests, invocations) =
            run_repeated_prompt_required_shell_turn(false, false).await;

        let err = result
            .expect_err("repeating a denied shell call should abort before another prompt")
            .to_string();
        assert!(
            err.contains("repeated prompt-required tool call 'shell'"),
            "unexpected error: {err}"
        );
        assert_eq!(
            approval_requests, 1,
            "the repeated denied shell call should not issue a second approval request"
        );
        assert_eq!(invocations, 0, "a denied shell call never executes");
    }

    #[tokio::test]
    async fn run_tool_call_loop_skips_same_round_prompt_required_shell_duplicate_without_reprompting()
     {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"shell","arguments":{"command":"pwd"}}
</tool_call>
<tool_call>
{"name":"shell","arguments":{"command":"pwd"}}
</tool_call>"#,
            "done",
        ]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("shell", Arc::clone(&invocations)),
            )]);

        let approval_requests = Arc::new(AtomicUsize::new(0));
        let channel = ApprovingChannel::new(Arc::clone(&approval_requests));
        let approval_mgr = ApprovalManager::for_non_interactive_backchannel(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("repeat shell in one response"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "acp",
            channel_reply_target: Some("operator"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: Some(&channel),
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("same-round prompt-required duplicate should use duplicate result path");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        assert_eq!(
            approval_requests.load(Ordering::SeqCst),
            1,
            "same-round duplicate should not issue a second approval request"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            1,
            "same-round duplicate should not execute a second time"
        );

        let tool_results = history
            .iter()
            .find(|msg| msg.role == "user" && msg.content.starts_with("[Tool results]"))
            .expect("prompt-mode tool result payload should be present");
        assert!(tool_results.content.contains("counted:"));
        assert!(tool_results.content.contains("Skipped duplicate tool call"));
    }

    #[tokio::test]
    async fn run_tool_call_loop_prompt_guard_ignores_same_round_dedup_exempt_tools() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let repeated_shell_call = r#"<tool_call>
{"name":"shell","arguments":{"command":"pwd"}}
</tool_call>"#;
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            repeated_shell_call,
            repeated_shell_call,
            "should not reach final response",
        ]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("shell", Arc::clone(&invocations)),
            )]);

        let approval_requests = Arc::new(AtomicUsize::new(0));
        // The guard holds the signature of a denied call, so a dedup-exempt
        // tool repeating it must still abort instead of asking again.
        let channel = DenyingChannel {
            approval_requests: Arc::clone(&approval_requests),
        };
        let approval_mgr = ApprovalManager::for_non_interactive_backchannel(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
        );
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("repeat dedup-exempt shell"),
        ];
        let observer = NoopObserver;
        let dedup_exempt = vec!["shell".to_string()];

        let err = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: Some(&approval_mgr),
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &dedup_exempt,
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "acp",
            channel_reply_target: Some("operator"),
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: Some(&channel),
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect_err("dedup-exempt prompt-required repeats should still abort before reprompting");

        let err = err.to_string();
        assert!(
            err.contains("repeated prompt-required tool call 'shell'"),
            "unexpected error: {err}"
        );
        assert_eq!(
            approval_requests.load(Ordering::SeqCst),
            1,
            "dedup-exempt repeated shell should not issue a second approval request"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "a denied dedup-exempt shell call should never execute"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_dedup_exempt_allows_repeated_calls() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"count_tool","arguments":{"value":"A"}}
</tool_call>
<tool_call>
{"name":"count_tool","arguments":{"value":"A"}}
</tool_call>"#,
            "done",
        ]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;
        let exempt = vec!["count_tool".to_string()];

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &exempt,
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("loop should finish with exempt tool executing twice");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            2,
            "exempt tool should execute both duplicate calls"
        );

        let tool_results = history
            .iter()
            .find(|msg| msg.role == "user" && msg.content.starts_with("[Tool results]"))
            .expect("prompt-mode tool result payload should be present");
        assert!(
            !tool_results.content.contains("Skipped duplicate tool call"),
            "exempt tool calls should not be suppressed"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_reentrant_agent_tools_are_dedup_exempt_by_default() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"spawn_subagent","arguments":{"prompt":"same"}}
</tool_call>
<tool_call>
{"name":"spawn_subagent","arguments":{"prompt":"same"}}
</tool_call>"#,
            "done",
        ]);

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("spawn_subagent", Arc::clone(&invocations)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("fan out two identical subagents"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("loop should finish running both identical subagent calls");

        assert!(result.ends_with("done"), "got: {result}");
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            2,
            "both identical spawn_subagent calls must execute"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_dedup_exempt_only_affects_listed_tools() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"count_tool","arguments":{"value":"A"}}
</tool_call>
<tool_call>
{"name":"count_tool","arguments":{"value":"A"}}
</tool_call>
<tool_call>
{"name":"other_tool","arguments":{"value":"B"}}
</tool_call>
<tool_call>
{"name":"other_tool","arguments":{"value":"B"}}
</tool_call>"#,
            "done",
        ]);

        let count_invocations = Arc::new(AtomicUsize::new(0));
        let other_invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![
            Box::new(CountingTool::new(
                "count_tool",
                Arc::clone(&count_invocations),
            )),
            Box::new(CountingTool::new(
                "other_tool",
                Arc::clone(&other_invocations),
            )),
        ]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;
        let exempt = vec!["count_tool".to_string()];

        let _result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &exempt,
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("loop should complete");

        assert_eq!(
            count_invocations.load(Ordering::SeqCst),
            2,
            "exempt tool should execute both calls"
        );
        assert_eq!(
            other_invocations.load(Ordering::SeqCst),
            1,
            "non-exempt tool should still be deduped"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_browser_and_search_preserve_tool_boundaries() {
        for (requested_name, registered_name, parameter, value) in [
            ("browser_open", "browser_open", "url", "https://example.com"),
            ("browser", "browser", "action", "snapshot"),
            (
                "web_search",
                "web_search_tool",
                "query",
                "rust release notes",
            ),
        ] {
            let arguments = serde_json::json!({ parameter: value });
            for response in [
                format!("{requested_name}/{parameter}>{value}"),
                format!(
                    "<tool_call>{}</tool_call>",
                    serde_json::json!({"name": requested_name, "arguments": arguments})
                ),
            ] {
                for availability in ["registered", "missing", "excluded"] {
                    let model_provider =
                        ScriptedModelProvider::from_text_responses(vec![response.as_str(), "done"]);
                    let recorded_args = Arc::new(Mutex::new(Vec::new()));
                    let shell_args = Arc::new(Mutex::new(Vec::new()));
                    let mut tools: Vec<Box<dyn Tool>> = Vec::new();
                    if availability != "missing" {
                        tools.push(Box::new(RecordingArgsTool::new(
                            registered_name,
                            Arc::clone(&recorded_args),
                        )));
                    }
                    // An available browser/search tool must work without shell;
                    // an unavailable one must not borrow shell's authority.
                    if availability != "registered" {
                        tools.push(Box::new(RecordingArgsTool::new(
                            "shell",
                            Arc::clone(&shell_args),
                        )));
                    }
                    let tools_registry =
                        crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(tools);
                    let excluded_tools = if availability == "excluded" {
                        vec![registered_name.to_string()]
                    } else {
                        Vec::new()
                    };
                    let mut history = vec![
                        ChatMessage::system("test-system"),
                        ChatMessage::user("run the requested tool"),
                    ];
                    let observer = NoopObserver;
                    let turn_id = uuid::Uuid::new_v4().to_string();
                    let result = run_tool_call_loop(ToolLoop {
                        parent_agent_alias: None,
                        served_route_sink: None,
                        sop_reassembly: None,
                        capability_binding: None,
                        exec: ResolvedAgentExecution {
                            model_access: ResolvedModelAccess {
                                model_provider: &model_provider,
                                provider_name: "mock-provider",
                                model: "mock-model",
                                dispatch_model: "mock-model",
                                temperature: Some(0.0),
                            },
                            tools_registry: &tools_registry,
                            observer: &observer,
                            silent: true,
                            approval: None,
                            security: None,
                            multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(
                            ),
                            config: None,
                            max_tool_iterations: 4,
                            hooks: None,
                            excluded_tools: &excluded_tools,
                            dedup_exempt_tools: &[],
                            activated_tools: None,
                            model_switch_callback: None,
                            pacing: &zeroclaw_config::schema::PacingConfig::default(),
                            strict_tool_parsing: false,
                            parallel_tools: false,
                            max_tool_result_chars: 0,
                            keep_tool_context_turns: 2,
                            context_limits: test_context_limits(0),
                            context_limits_resolver: None,
                            receipt_generator: None,
                            knobs: &LoopKnobs::default(),
                        },
                        history: &mut history,
                        history_has_trim_breadcrumb: &mut false,
                        injected_memory_preamble: &mut None,
                        channel_name: "cli",
                        channel_reply_target: None,
                        cancellation_token: None,
                        on_delta: None,
                        shared_budget: None,
                        channel: None,
                        collected_receipts: None,
                        event_tx: None,
                        steering: None,
                        new_messages_out: None,
                        image_cache: None,
                        memory: None,
                        ingress: IngressContext::sub_turn(),
                        agent_alias: None,
                        turn_id: &turn_id,
                    })
                    .await
                    .expect("browser/search boundary turn should complete");

                    let expected = if availability == "registered" {
                        assert!(result.ends_with("done"), "{response}: {result}");
                        vec![arguments.clone()]
                    } else {
                        Vec::new()
                    };
                    assert_eq!(
                        *recorded_args.lock().unwrap(),
                        expected,
                        "{availability}: {response}"
                    );
                    assert!(
                        shell_args.lock().unwrap().is_empty(),
                        "browser/search must never execute shell: {availability}: {response}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn run_tool_call_loop_native_mode_preserves_fallback_tool_call_ids() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"{"content":"Need to call tool","tool_calls":[{"id":"call_abc","name":"count_tool","arguments":"{\"value\":\"X\"}"}]}"#,
            "done",
        ])
        .with_native_tool_support();

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("native fallback id flow should complete");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert!(
            history.iter().any(|msg| {
                msg.role == "tool" && msg.content.contains("\"tool_call_id\":\"call_abc\"")
            }),
            "tool result should preserve parsed fallback tool_call_id in native mode"
        );
        assert!(
            history
                .iter()
                .all(|msg| !(msg.role == "user" && msg.content.starts_with("[Tool results]"))),
            "native mode should use role=tool history instead of prompt fallback wrapper"
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn run_tool_call_loop_retries_malformed_tool_protocol_without_leaking_json() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut log_rx = zeroclaw_log::subscribe_or_install();
        while log_rx.try_recv().is_ok() {}
        let turn_id = uuid::Uuid::new_v4().to_string();
        let marker = "turn-debug-private-canary";
        let provider = ScriptedModelProvider::from_text_responses(vec![
            r#"{"toolcalls":[{"name":"count_tool","arguments":{"value":"X"}}]}"#,
            r#"<invoke>{"name":" tools.session_prompt_set ","arguments":{"content":"turn-debug-private-canary"}</invoke>"#,
            "Recovered answer.",
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;

        let result = zeroclaw_log::scope!(trace_id: turn_id.as_str(), => async {
            run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        }).await
        })
        .await
        .expect("malformed tool protocol should retry and recover");

        assert_eq!(result, "Recovered answer.");
        assert!(!result.contains("toolcalls"));
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "malformed alias payload should not execute as a tool call"
        );
        assert!(
            history
                .iter()
                .any(|msg| msg.role == "user" && msg.content.contains("[Tool call parse error]")),
            "history should include internal parser feedback for the model"
        );
        let mut feedback_events = 0;
        while let Ok(event) = log_rx.try_recv() {
            if event["trace_id"] == turn_id {
                assert!(!event.to_string().contains(marker), "{event}");
                if event["message"] == "tool_call_parse_feedback_details" {
                    feedback_events += 1;
                }
            }
        }
        assert_eq!(
            feedback_events, 2,
            "DEBUG branch must be observed, not filtered out"
        );
        zeroclaw_log::clear_broadcast_hook();
    }

    #[tokio::test]
    async fn run_tool_call_loop_preserves_unknown_function_call_json_with_tools() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let business_json =
            r#"{"type":"function_call","name":"support_case","arguments":{"id":"A1"}}"#;
        let provider = ScriptedModelProvider::from_text_responses(vec![business_json]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("return a support case JSON object"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("business JSON should be returned as normal text");

        assert_eq!(result, business_json);
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "business JSON must not execute any runtime tool"
        );
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "business JSON must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_preserves_malformed_unknown_tool_calls_json_with_tools() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let business_json = r#"{"tool_calls":[{"name":"support_case","arguments":{"id":"A1"}}"#;
        let provider = ScriptedModelProvider::from_text_responses(vec![business_json]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("return a partial support case JSON object"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("unknown business JSON should be returned as normal text");

        assert_eq!(result, business_json);
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "business JSON must not execute any runtime tool"
        );
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "business JSON must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_fails_after_repeated_malformed_tool_protocol() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let provider = ScriptedModelProvider::from_text_responses(vec![
            r#"{"toolcalls":[{"call_id":"call_1","arguments":{"value":"X"}}]}"#,
            r#"{"toolcalls":[{"call_id":"call_2","arguments":{"value":"Y"}}]}"#,
            r#"{"toolcalls":[{"call_id":"call_3","arguments":{"value":"Z"}}]}"#,
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(8);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 6,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(delta_tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect_err("malformed tool protocol exhaustion must fail the turn");

        assert!(result.is::<crate::agent::turn::MalformedToolProtocolExhausted>());
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "malformed protocol should never be executed as a tool call"
        );
        let feedback_count = history
            .iter()
            .filter(|msg| msg.role == "user" && msg.content.contains("[Tool call parse error]"))
            .count();
        assert_eq!(feedback_count, MAX_MALFORMED_TOOL_PROTOCOL_RETRIES);

        let fallback =
            crate::i18n::get_required_cli_string("channel-runtime-malformed-tool-output");
        assert!(!fallback.contains("toolcalls"));
        assert_eq!(
            history.last().map(|message| message.content.as_str()),
            Some(fallback.as_str()),
            "the safe diagnostic must remain in conversation history"
        );
        let mut event_chunks = Vec::new();
        while let Some(event) = event_rx.recv().await {
            if let zeroclaw_api::agent::TurnEvent::Chunk { delta } = event {
                event_chunks.push(delta);
            }
        }
        assert_eq!(event_chunks, vec![fallback.to_string()]);

        let mut draft_text = Vec::new();
        while let Some(delta) = delta_rx.recv().await {
            if let DraftEvent::Text(text) = delta {
                draft_text.push(text);
            }
        }
        assert_eq!(draft_text, vec![fallback]);
    }

    /// The streaming text guard suppressed a whole-message tool-result
    /// envelope twice in a row: the second suppression, which differs from
    /// the first only by one trailing newline, must still end the turn with
    /// the protocol-guard notice instead of spending the full retry budget
    /// on the same text. The notice also reaches the event stream, once at
    /// the end, so a consumer that never drains the deltas still sees the
    /// turn's visible outcome.
    #[tokio::test]
    async fn run_tool_call_loop_stops_retrying_identical_guard_suppressed_text() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let provider = RepeatedStreamTextProvider::with_repeat_suffix(
            "{\"tool_call_id\": \"call_1\", \"content\": \"ok\"}".to_string(),
            "\n",
        );
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("explain the tool result shape"),
        ];
        let observer = NoopObserver;
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 6,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(delta_tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("identical guard-suppressed text should end the turn with a notice");

        let notice =
            crate::i18n::get_required_cli_string("cli-agent-error-protocol-guard-withheld");
        assert_eq!(result, notice);
        assert_eq!(
            provider.stream_calls.load(Ordering::SeqCst),
            2,
            "a guard suppression repeated up to a trailing newline must stop retries after two provider calls"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "suppressed protocol text must never execute as a tool call"
        );
        let feedback_count = history
            .iter()
            .filter(|msg| msg.role == "user" && msg.content.contains("[Tool call parse error]"))
            .count();
        assert_eq!(
            feedback_count, 1,
            "only the first suppression earns feedback"
        );
        let mut visible_deltas = String::new();
        while let Some(delta) = delta_rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }
        assert_eq!(
            visible_deltas, notice,
            "the suppressed text must stay withheld and the notice must be the only text delta"
        );
        let mut event_chunks = String::new();
        while let Ok(event) = event_rx.try_recv() {
            if let zeroclaw_api::agent::TurnEvent::Chunk { delta } = event {
                event_chunks.push_str(&delta);
            }
        }
        assert_eq!(
            event_chunks, notice,
            "the notice must be the event stream's only chunk, at the end"
        );
    }

    /// The same identical-suppression stop with a prose prefix in the same
    /// delta as the envelope: the prefix is ordinary text the guard
    /// releases ahead of the withheld candidate, so it reaches the deltas
    /// once per attempt (the envelope itself never does) and the notice
    /// follows it. The notice text therefore claims nothing about what else
    /// the reply carried. The event stream mirrors the deltas: the prefix
    /// once per attempt with the notice at the end.
    #[tokio::test]
    async fn run_tool_call_loop_stops_retrying_identical_guard_suppressed_text_with_prose_prefix() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let prefix = "Sure! ";
        let envelope =
            "{\"toolcalls\": [{\"call_id\": \"call_1\", \"arguments\": {\"command\": \"ls\"}}";
        let provider = RepeatedStreamTextProvider::new(format!("{prefix}{envelope}"));
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run the command"),
        ];
        let observer = NoopObserver;
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 6,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(delta_tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("guard-suppressed text with a prose prefix should end the turn with a notice");

        let notice =
            crate::i18n::get_required_cli_string("cli-agent-error-protocol-guard-withheld");
        assert_eq!(result, notice);
        assert_eq!(
            provider.stream_calls.load(Ordering::SeqCst),
            2,
            "an identical guard suppression with a released prefix must stop retries after two provider calls"
        );
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "suppressed protocol text must never execute as a tool call"
        );
        let feedback_count = history
            .iter()
            .filter(|msg| msg.role == "user" && msg.content.contains("[Tool call parse error]"))
            .count();
        assert_eq!(
            feedback_count, 1,
            "only the first suppression earns feedback"
        );
        let mut visible_deltas = String::new();
        while let Some(delta) = delta_rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }
        assert_eq!(
            visible_deltas,
            format!("{prefix}{prefix}{notice}"),
            "the prefix must stream once per attempt with the notice after it, and the envelope must never reach the deltas"
        );
        let mut event_chunks = String::new();
        while let Ok(event) = event_rx.try_recv() {
            if let zeroclaw_api::agent::TurnEvent::Chunk { delta } = event {
                event_chunks.push_str(&delta);
            }
        }
        assert_eq!(
            event_chunks,
            format!("{prefix}{prefix}{notice}"),
            "the event stream must mirror the deltas: the prefix once per attempt with the notice at the end"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_streams_toolcalls_reference_json_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let reference_json = r#"{"toolcalls":[{"name":"count_tool","arguments":{"value":"X"}}]}"#;
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![reference_json]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("return a toolcalls reference JSON object"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("toolcalls reference JSON should remain visible without tools");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(result, reference_json);
        assert_eq!(visible_deltas, reference_json);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "toolcalls reference JSON must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_preserves_visible_stream_failure_partial_in_both_histories() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let chat_calls = Arc::new(AtomicUsize::new(0));
        let model_provider = VisibleThenServerStreamFailureModelProvider {
            chat_calls: Arc::clone(&chat_calls),
        };
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("stream an answer"),
        ];
        let mut new_messages_out = Vec::new();
        let observer = NoopObserver;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let interrupted_marker = crate::i18n::get_required_cli_string("turn-stream-interrupted");
        let expected_content = format!("visible\n\n{interrupted_marker}");

        let error = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            served_route_sink: None,
            steering: None,
            new_messages_out: Some(&mut new_messages_out),
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
        })
        .await
        .expect_err("visible stream failure must remain an interruption error");

        let interrupted = error
            .downcast_ref::<crate::agent::turn::outcome::StreamInterruptedAfterOutput>()
            .expect("visible stream failure must preserve its interruption error");
        assert_eq!(interrupted.partial_text, "visible");
        assert_eq!(
            interrupted.to_string(),
            "model_provider stream error: ModelProvider error: 503 Service Unavailable"
        );

        let mut events = Vec::new();
        while let Some(event) = event_rx.recv().await {
            events.push(event);
        }
        assert_eq!(events.len(), 1, "only the visible delta should be emitted");
        match &events[0] {
            zeroclaw_api::agent::TurnEvent::Chunk { delta } => assert_eq!(delta, "visible"),
            other => panic!("expected visible Chunk event, got {other:?}"),
        }

        assert_eq!(history.len(), 3);
        assert_eq!(history[2].role, "assistant");
        assert_eq!(history[2].content, expected_content);
        assert_eq!(new_messages_out.len(), 1);
        assert_eq!(new_messages_out[0].role, "assistant");
        assert_eq!(new_messages_out[0].content, expected_content);
        assert_eq!(chat_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn run_tool_call_loop_returns_toolcalls_reference_json_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let reference_json = r#"{"toolcalls":[{"name":"count_tool","arguments":{"value":"X"}}]}"#;
        let provider = ScriptedModelProvider::from_text_responses(vec![reference_json]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("return a toolcalls reference JSON object"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("toolcalls reference JSON should remain visible without tools");

        assert_eq!(result, reference_json);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "toolcalls reference JSON must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_returns_schema_json_array_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let schema = r#"[{"name":"planner","parameters":{"goal":"string"}}]"#;
        let provider = ScriptedModelProvider::from_text_responses(vec![schema]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("return a JSON schema array"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("schema JSON should remain visible without tools");

        assert_eq!(result, schema);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "plain schema JSON must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_returns_tool_calls_audit_json_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let audit_json =
            r#"{"tool_calls":[{"id":"case-1","status":"queued","service":"billing"}]}"#;
        let provider = ScriptedModelProvider::from_text_responses(vec![audit_json]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("return a tool call audit JSON object"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("audit JSON should remain visible without tools");

        assert_eq!(result, audit_json);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "business tool_calls JSON must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_returns_function_call_reference_json_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let reference_json =
            r#"{"type":"function_call","name":"support_case","arguments":{"id":"A1"}}"#;
        let provider = ScriptedModelProvider::from_text_responses(vec![reference_json]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("return a function_call reference JSON object"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("reference JSON should remain visible without tools");

        assert_eq!(result, reference_json);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "reference function_call JSON must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_returns_tool_call_tag_example_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let example = r#"<tool_call>
{"name":"shell","arguments":{"command":"pwd"}}
</tool_call>
This is an example, not an invocation."#;
        let provider = ScriptedModelProvider::from_text_responses(vec![example]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("show a tool_call tag example"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("tool_call tag examples should remain visible without tools");

        assert_eq!(result, example);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "tool_call tag examples must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_streams_tool_call_fenced_example_with_registered_tool() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let example = r#"```tool_call
{"name":"count_tool","arguments":{"value":"X"}}
```
This is an example, not an invocation."#;
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![example]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("show a registered tool_call fenced example"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("registered tool_call fenced examples should remain visible");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(result, example);
        assert_eq!(visible_deltas, example);
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "tool-call examples must not execute registered tools"
        );
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "tool-call examples must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_returns_tool_call_tag_example_with_registered_tool() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let example = r#"<tool_call>
{"name":"count_tool","arguments":{"value":"X"}}
</tool_call>
This is an example, not an invocation."#;
        let provider = ScriptedModelProvider::from_text_responses(vec![example]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("show a registered tool_call tag example"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("registered tool_call tag examples should remain visible");

        assert_eq!(result, example);
        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "tool-call tag examples must not execute registered tools"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_retries_tagged_tool_call_with_trailing_text_without_tools() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let leaked = r#"<tool_call>
{"name":"shell","arguments":{"command":"pwd"}}
</tool_call>
Done."#;
        let provider =
            ScriptedModelProvider::from_text_responses(vec![leaked, "Recovered answer."]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run without tools"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("tagged tool protocol with trailing text should retry and recover");

        assert_eq!(result, "Recovered answer.");
        assert!(!result.contains("<tool_call>"));
        assert!(
            history
                .iter()
                .any(|msg| msg.role == "user" && msg.content.contains("[Tool call parse error]")),
            "tagged tool protocol with trailing text must trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_retries_embedded_fenced_tool_call_without_tools() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let leaked = r#"Let me call it:
```tool_call
{"name":"shell","arguments":{"command":"pwd"}}
```
Done."#;
        let provider =
            ScriptedModelProvider::from_text_responses(vec![leaked, "Recovered answer."]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run without tools"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("embedded fenced tool protocol should retry and recover");

        assert_eq!(result, "Recovered answer.");
        assert!(!result.contains("```tool_call"));
        assert!(
            history
                .iter()
                .any(|msg| msg.role == "user" && msg.content.contains("[Tool call parse error]")),
            "embedded fenced tool protocol must trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_retries_malformed_tool_protocol_fenced_call_without_tools() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let leaked = r#"```tool_call
{"name":"shell","arguments":{"command":"pwd"}}
```"#;
        let provider =
            ScriptedModelProvider::from_text_responses(vec![leaked, "Recovered answer."]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run without tools"),
        ];
        let observer = NoopObserver;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("standalone tool_call fence should retry and recover without tools");

        assert_eq!(result, "Recovered answer.");
        assert!(!result.contains("```tool_call"));
        assert!(
            history
                .iter()
                .any(|msg| msg.role == "user" && msg.content.contains("[Tool call parse error]")),
            "standalone tool_call fence must trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_streams_tool_call_fenced_example_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let example = r#"```tool_call
{"name":"shell","arguments":{"command":"pwd"}}
```
This is an example, not an invocation."#;
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![example]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("show a tool_call fenced example"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("tool_call fenced examples should remain visible without tools");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(result, example);
        assert_eq!(visible_deltas, example);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "tool_call fenced examples must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_streams_split_tool_call_fenced_example_when_no_tools_are_enabled() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        struct SplitFencedExampleProvider;
        impl_test_model_provider_attribution!(SplitFencedExampleProvider);

        #[async_trait]
        impl ModelProvider for SplitFencedExampleProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("chat should not be called when streaming succeeds")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        "```tool_call\n{\"name\":\"shell\",\"arguments\":{\"command\":\"pwd\"}}\n```",
                    ))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        "\nThis is an example, not an invocation.",
                    ))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let example = r#"```tool_call
{"name":"shell","arguments":{"command":"pwd"}}
```
This is an example, not an invocation."#;
        let provider = SplitFencedExampleProvider;
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("show a split tool_call fenced example"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("split tool_call fenced examples should remain visible without tools");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(result, example);
        assert_eq!(visible_deltas, example);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "split tool_call fenced examples must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_streams_json_fenced_tool_protocol_example_when_no_tools_are_enabled()
     {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let example = r#"```json
{"tool_calls":[{"name":"shell","arguments":{"command":"pwd"}}]}
```
This is an example, not an invocation."#;
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![example]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("show a JSON tool_calls example"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("JSON-fenced tool protocol examples should remain visible without tools");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(result, example);
        assert_eq!(visible_deltas, example);
        assert!(
            history
                .iter()
                .all(|msg| !msg.content.contains("[Tool call parse error]")),
            "JSON-fenced tool protocol examples must not trigger internal parser feedback"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_executes_streamed_tool_call_fence_without_draft_leak() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![
            r#"```tool_call
{"name":"count_tool","arguments":{"value":"X"}}
```"#,
            "Final answer.",
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("use the tool"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "matrix",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("streamed fenced tool call should execute and continue");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(result, "Final answer.");
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert_eq!(visible_deltas, "Final answer.");
        assert!(
            !visible_deltas.contains("```tool_call"),
            "streamed fenced tool call must not reach draft updates before execution"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_sanitizes_native_tool_call_text_before_display_and_history() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider {
            responses: Arc::new(Mutex::new(VecDeque::from(vec![
                ChatResponse {
                    text: Some(
                        "<think>private chain of thought</think>Task started. Waiting 30 seconds before checking status."
                            .into(),
                    ),
                    tool_calls: vec![ToolCall {
                        id: "call_wait".into(),
                        name: "count_tool".into(),
                        arguments: r#"{"value":"A"}"#.into(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: Some("provider reasoning".into()),
                },
                ChatResponse {
                    text: Some("Final answer".into()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                },
            ]))),
            capabilities: ProviderCapabilities {
                native_tool_calling: true,
                ..ProviderCapabilities::default()
            },
        };

        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("native tool-call text should be relayed through on_delta");

        let mut deltas: Vec<DraftEvent> = Vec::new();
        while let Some(delta) = rx.recv().await {
            deltas.push(delta);
        }

        assert!(
            deltas
                .iter()
                .any(|delta| matches!(delta, StreamDelta::Text(t) if t == "Task started. Waiting 30 seconds before checking status.\n")),
            "native assistant text should be sanitized and relayed to on_delta"
        );
        assert!(
            deltas
                .iter()
                .any(|delta| matches!(delta, StreamDelta::Status(t) if t.starts_with("\u{1f4ac} Got 1 tool call(s)"))),
            "tool-call progress line should still be relayed"
        );
        assert_eq!(
            result, "Final answer",
            "final delivered result should not include intermediate tool-call narration"
        );
        assert!(!result.contains("private chain of thought"));
        assert!(!result.contains("<think>"));
        assert!(
            deltas.iter().all(|delta| match delta {
                StreamDelta::Status(text) | StreamDelta::Text(text) =>
                    !text.contains("private chain of thought") && !text.contains("<think>"),
                StreamDelta::Reasoning(text) => {
                    !text.contains("private chain of thought") && !text.contains("<think>")
                }
                StreamDelta::ToolStart { .. }
                | StreamDelta::ToolComplete { .. }
                | StreamDelta::Lifecycle(_) => true,
                StreamDelta::FlushBarrier(_) => true,
            }),
            "draft deltas must not expose inline think tags: {deltas:?}"
        );
        let assistant_tool_history = history
            .iter()
            .find(|message| message.content.contains("\"tool_calls\""))
            .expect("native tool-call turn should persist assistant history");
        let parsed: serde_json::Value =
            serde_json::from_str(&assistant_tool_history.content).unwrap();
        assert_eq!(
            parsed["content"].as_str(),
            Some("Task started. Waiting 30 seconds before checking status.")
        );
        assert_eq!(
            parsed["reasoning_content"].as_str(),
            Some("provider reasoning")
        );
        assert!(
            !assistant_tool_history
                .content
                .contains("private chain of thought")
        );
        assert!(!assistant_tool_history.content.contains("<think>"));
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn run_tool_call_loop_consumes_provider_stream_for_final_response() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider =
            StreamingScriptedModelProvider::from_text_responses(vec!["streamed final answer"]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("say hi"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(32);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("streaming model_provider should complete");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            match delta {
                StreamDelta::Status(_)
                | StreamDelta::Lifecycle(_)
                | StreamDelta::FlushBarrier(_) => {}
                StreamDelta::Text(text) => {
                    visible_deltas.push_str(&text);
                }
                StreamDelta::Reasoning(_) => {}
                StreamDelta::ToolStart { .. } | StreamDelta::ToolComplete { .. } => {}
            }
        }

        assert_eq!(result, "streamed final answer");
        assert_eq!(
            visible_deltas, "streamed final answer",
            "draft should receive upstream deltas once without post-hoc duplication"
        );
        assert_eq!(model_provider.stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(model_provider.chat_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn run_tool_call_loop_streaming_path_preserves_tool_loop_semantics() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = StreamingScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"count_tool","arguments":{"value":"A"}}
</tool_call>"#,
            "done",
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(64);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 5,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("streaming tool loop should execute tool and finish");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            match delta {
                StreamDelta::Status(_)
                | StreamDelta::Lifecycle(_)
                | StreamDelta::FlushBarrier(_) => {}
                StreamDelta::Text(text) => {
                    visible_deltas.push_str(&text);
                }
                StreamDelta::Reasoning(_) => {}
                StreamDelta::ToolStart { .. } | StreamDelta::ToolComplete { .. } => {}
            }
        }

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert_eq!(model_provider.stream_calls.load(Ordering::SeqCst), 2);
        assert_eq!(model_provider.chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(visible_deltas, "done");
        assert!(
            !visible_deltas.contains("<tool_call"),
            "draft text should not leak streamed tool payload markers"
        );
    }

    // Gemini 2.5 Flash emits text alongside its XML tool calls: a ``tool_code``
    // Python block + hallucinated result + premature prose in the same response
    // turn. None of that text should reach the user — only the final clean reply
    // (iteration with no tool calls) should be accumulated.
    #[tokio::test]
    async fn parsed_tool_call_iteration_text_is_suppressed() {
        let gemini_turn1 = concat!(
            "<tool_call>\n",
            "{\"name\":\"count_tool\",\"arguments\":{\"value\":\"A\"}}\n",
            "</tool_call>\n",
            "```tool_code\nprint(count_tool(value='A'))\n```\n",
            "```\n{\"result\": \"counted:ok\"}\n```\n",
            "I already have the answer, it is counted:ok.",
        );
        let provider = ScriptedModelProvider::from_text_responses(vec![gemini_turn1, "done"]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run tool calls"),
        ];
        let observer = NoopObserver;

        let turn_id = uuid::Uuid::new_v4().to_string();
        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 5,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: zeroclaw_api::ingress::IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("should complete");

        assert_eq!(
            invocations.load(Ordering::SeqCst),
            1,
            "tool should run once"
        );
        assert_eq!(
            result, "done",
            "hallucinated text from tool-call iteration must be suppressed; got: {result:?}"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_buffers_split_tool_protocol_markers() {
        struct SplitToolProtocolProvider;
        impl_test_model_provider_attribution!(SplitToolProtocolProvider);

        #[async_trait]
        impl ModelProvider for SplitToolProtocolProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(r#"{"tool"#))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"calls":[{"name":"count_tool","arguments":{"value":"X"}}]}"#,
                    ))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = SplitToolProtocolProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let tools = [crate::tools::ToolSpec::new(
            "count_tool".to_string(),
            "Count values".to_string(),
            serde_json::json!({"type": "object"}),
        )];
        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            Some(&tools),
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            Some(&tools),
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("\"toolcalls\""));
        assert_eq!(
            visible_deltas, "",
            "split internal protocol markers must not reach draft updates"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_buffers_top_level_tool_call_array() {
        struct TopLevelToolArrayProvider;
        impl_test_model_provider_attribution!(TopLevelToolArrayProvider);

        #[async_trait]
        impl ModelProvider for TopLevelToolArrayProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"[{"name":"count_tool","arguments":{"value":"X"}}]"#,
                    ))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = TopLevelToolArrayProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let tools = [crate::tools::ToolSpec::new(
            "count_tool".to_string(),
            "Count values".to_string(),
            serde_json::json!({"type": "object"}),
        )];
        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            Some(&tools),
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            Some(&tools),
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("\"name\""));
        assert_eq!(
            visible_deltas, "",
            "top-level tool-call arrays must not reach draft updates"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_preserves_schema_array_without_tools() {
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![
            r#"[{"name":"planner","parameters":{"goal":"string"}}]"#,
        ]);
        let messages = vec![ChatMessage::user("return a JSON schema array")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            None,
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(
            outcome.response_text,
            r#"[{"name":"planner","parameters":{"goal":"string"}}]"#
        );
        assert_eq!(visible_deltas, outcome.response_text);
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_preserves_unknown_function_call_json_with_tools() {
        let response = r#"{"type":"function_call","name":"support_case","arguments":{"id":"A1"}}"#;
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![response]);
        let messages = vec![ChatMessage::user("return a support case JSON object")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let tools = [crate::tools::ToolSpec::new(
            "count_tool".to_string(),
            "Count values".to_string(),
            serde_json::json!({"type": "object"}),
        )];
        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            Some(&tools),
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            Some(&tools),
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(outcome.response_text, response);
        assert_eq!(visible_deltas, response);
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_preserves_malformed_unknown_tool_calls_json_with_tools()
     {
        let response = r#"{"tool_calls":[{"name":"support_case","arguments":{"id":"A1"}}"#;
        let provider = StreamingScriptedModelProvider::from_text_responses(vec![response]);
        let messages = vec![ChatMessage::user(
            "return a partial support case JSON object",
        )];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let tools = [crate::tools::ToolSpec::new(
            "count_tool".to_string(),
            "Count values".to_string(),
            serde_json::json!({"type": "object"}),
        )];
        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            Some(&tools),
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            Some(&tools),
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(outcome.response_text, response);
        assert_eq!(visible_deltas, response);
        assert!(
            !outcome.suppressed_protocol,
            "unknown business JSON must not be suppressed as internal protocol"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_buffers_malformed_tool_protocol_json() {
        struct MalformedToolProtocolProvider;
        impl_test_model_provider_attribution!(MalformedToolProtocolProvider);

        #[async_trait]
        impl ModelProvider for MalformedToolProtocolProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(r#"{"tool_"#))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"calls":[{"call_id":"call_1","arguments":{"value":"X"}}]}"#,
                    ))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = MalformedToolProtocolProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            None,
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("\"tool_calls\""));
        assert_eq!(
            visible_deltas, "",
            "malformed internal protocol JSON must not reach draft updates"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_drops_truncated_protocol_at_finish() {
        struct TruncatedProtocolProvider;
        impl_test_model_provider_attribution!(TruncatedProtocolProvider);

        #[async_trait]
        impl ModelProvider for TruncatedProtocolProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"{"tool_call_id":"call_1","content":"raw"#,
                    ))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = TruncatedProtocolProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            None,
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("\"tool_call_id\""));
        assert_eq!(
            visible_deltas, "",
            "truncated internal protocol must not be released at stream finish"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_preserves_json_fenced_tool_protocol_without_tools()
    {
        struct JsonFencedToolProtocolProvider;
        impl_test_model_provider_attribution!(JsonFencedToolProtocolProvider);

        #[async_trait]
        impl ModelProvider for JsonFencedToolProtocolProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("```json\n"))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"{"tool_calls":[{"name":"count_tool","arguments":{"value":"X"}}]}"#,
                    ))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("\n```"))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = JsonFencedToolProtocolProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            None,
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("\"tool_calls\""));
        assert_eq!(
            visible_deltas, outcome.response_text,
            "json-fenced protocol-shaped JSON should remain visible when no tools are active"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_buffers_tool_call_fence_with_tools() {
        struct ToolCallFenceProvider;
        impl_test_model_provider_attribution!(ToolCallFenceProvider);

        #[async_trait]
        impl ModelProvider for ToolCallFenceProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("```tool_call\n"))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"{"name":"count_tool","arguments":{"value":"X"}}"#,
                    ))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("\n```"))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = ToolCallFenceProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let tools = [crate::tools::ToolSpec::new(
            "count_tool".to_string(),
            "Count values".to_string(),
            serde_json::json!({"type": "object"}),
        )];
        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            Some(&tools),
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            Some(&tools),
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("```tool_call"));
        assert_eq!(
            visible_deltas, "",
            "streamed tool_call fences with registered tools must not reach draft updates"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_preserves_plain_prefix_before_protocol_without_tools()
     {
        struct PrefixedToolProtocolProvider;
        impl_test_model_provider_attribution!(PrefixedToolProtocolProvider);

        #[async_trait]
        impl ModelProvider for PrefixedToolProtocolProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"Visible prefix {"toolcalls":[{"name":"count_tool","arguments":{"value":"X"}}]}"#,
                    ))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = PrefixedToolProtocolProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            None,
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("\"toolcalls\""));
        assert_eq!(
            visible_deltas, outcome.response_text,
            "prefixed protocol-shaped JSON should remain visible when no tools are active"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_preserves_split_protocol_after_plain_prefix_without_tools()
     {
        struct SplitPrefixedToolProtocolProvider;
        impl_test_model_provider_attribution!(SplitPrefixedToolProtocolProvider);

        #[async_trait]
        impl ModelProvider for SplitPrefixedToolProtocolProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"Visible prefix {"tool"#,
                    ))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta(
                        r#"calls":[{"name":"count_tool","arguments":{"value":"X"}}]}"#,
                    ))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }

        let provider = SplitPrefixedToolProtocolProvider;
        let messages = vec![ChatMessage::user("hi")];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let outcome = consume_provider_streaming_response(
            &provider,
            &messages,
            None,
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert!(outcome.response_text.contains("\"toolcalls\""));
        assert_eq!(
            visible_deltas, outcome.response_text,
            "split prefixed protocol-shaped JSON should remain visible when no tools are active"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_streams_native_tool_events_without_chat_fallback() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = StreamingNativeToolEventModelProvider::with_turns(vec![
            NativeStreamTurn::ToolCall(ToolCall {
                id: "call_native_1".to_string(),
                name: "count_tool".to_string(),
                arguments: r#"{"value":"A"}"#.to_string(),
                extra_content: None,
            }),
            NativeStreamTurn::Text("done".to_string()),
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run native tools"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(64);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 5,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("native streaming events should preserve tool loop semantics");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            match delta {
                StreamDelta::Status(_)
                | StreamDelta::Lifecycle(_)
                | StreamDelta::FlushBarrier(_) => {}
                StreamDelta::Text(text) => {
                    visible_deltas.push_str(&text);
                }
                StreamDelta::Reasoning(_) => {}
                StreamDelta::ToolStart { .. } | StreamDelta::ToolComplete { .. } => {}
            }
        }

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert_eq!(model_provider.stream_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            model_provider.stream_tool_requests.load(Ordering::SeqCst),
            2
        );
        assert_eq!(model_provider.chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(visible_deltas, "done");
    }

    #[tokio::test]
    async fn run_tool_call_loop_does_not_duplicate_streamed_narration_before_native_tool_call() {
        let narration = "About to check the count.";
        let model_provider = StreamingNativeToolEventModelProvider::with_turns(vec![
            NativeStreamTurn::NarrationThenToolCall {
                narration_chunks: vec!["About to ".to_string(), "check the count.".to_string()],
                tool_call: ToolCall {
                    id: "call_narrate_1".to_string(),
                    name: "count_tool".to_string(),
                    arguments: r#"{"value":"A"}"#.to_string(),
                    extra_content: None,
                },
            },
            NativeStreamTurn::Text("done".to_string()),
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("narrate then run native tool"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(64);

        let turn_id = uuid::Uuid::new_v4().to_string();

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 5,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("narration-then-tool streaming should preserve tool loop semantics");

        let mut accumulated = String::new();
        let mut text_deltas: Vec<String> = Vec::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                accumulated.push_str(&text);
                text_deltas.push(text);
            }
        }

        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert!(
            result.ends_with("done"),
            "final response should end with 'done', got: {result}"
        );
        assert_eq!(
            accumulated.matches(narration).count(),
            1,
            "narration must appear exactly once in the accumulated draft; deltas={text_deltas:?} accumulated={accumulated:?}"
        );
        assert!(
            result.contains("done"),
            "final turn must not be truncated; got: {result}"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_forwards_native_narration_emitted_after_tool_call() {
        let trailing = "Let me check the count.";
        let model_provider = StreamingNativeToolEventModelProvider::with_turns(vec![
            NativeStreamTurn::ToolCallThenNarration {
                tool_call: ToolCall {
                    id: "call_trailing_1".to_string(),
                    name: "count_tool".to_string(),
                    arguments: r#"{"value":"A"}"#.to_string(),
                    extra_content: None,
                },
                narration_chunks: vec!["Let me ".to_string(), "check the count.".to_string()],
            },
            NativeStreamTurn::Text("done".to_string()),
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("run native tool then narrate"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(64);

        let turn_id = uuid::Uuid::new_v4().to_string();

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 5,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("tool-then-narration streaming should preserve tool loop semantics");

        let mut accumulated = String::new();
        let mut text_deltas: Vec<String> = Vec::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                accumulated.push_str(&text);
                text_deltas.push(text);
            }
        }

        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert!(
            accumulated.contains(trailing),
            "narration emitted after the native tool call must reach the user; deltas={text_deltas:?} accumulated={accumulated:?}"
        );
        assert_eq!(
            accumulated.matches(trailing).count(),
            1,
            "post-tool narration must be forwarded exactly once, not dropped then re-sent; deltas={text_deltas:?} accumulated={accumulated:?}"
        );
        assert!(
            result.ends_with("done"),
            "final response should end with 'done', got: {result}"
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_preserves_guard_withheld_narration_tail_before_tool_call() {
        let narration_full = "Checking <tool";
        let model_provider = StreamingNativeToolEventModelProvider::with_turns(vec![
            NativeStreamTurn::NarrationThenToolCall {
                narration_chunks: vec!["Checking ".to_string(), "<tool".to_string()],
                tool_call: ToolCall {
                    id: "call_tail_1".to_string(),
                    name: "count_tool".to_string(),
                    arguments: r#"{"value":"A"}"#.to_string(),
                    extra_content: None,
                },
            },
            NativeStreamTurn::Text("done".to_string()),
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("narrate with a guard-buffered tail then run a native tool"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(64);

        let turn_id = uuid::Uuid::new_v4().to_string();

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 5,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("guard-withheld narration tail should not break the tool loop");

        let mut accumulated = String::new();
        let mut text_deltas: Vec<String> = Vec::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                accumulated.push_str(&text);
                text_deltas.push(text);
            }
        }

        assert_eq!(invocations.load(Ordering::SeqCst), 1);
        assert!(
            accumulated.contains(narration_full),
            "guard-withheld tail must still reach the draft exactly once; deltas={text_deltas:?} accumulated={accumulated:?}"
        );
        assert_eq!(
            accumulated.matches("<tool").count(),
            1,
            "narration tail must not be duplicated; deltas={text_deltas:?} accumulated={accumulated:?}"
        );
        assert!(
            result.ends_with("done"),
            "final turn must not be truncated; got: {result}"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_strips_split_think_tags_before_forwarding() {
        let model_provider =
            StreamingNativeToolEventModelProvider::with_turns(vec![NativeStreamTurn::TextChunks(
                vec![
                    "<thi".to_string(),
                    "nk>private stream reasoning</thi".to_string(),
                    "nk>visible answer".to_string(),
                ],
            )]);
        let messages = vec![ChatMessage::user("hi")];
        let tools = [crate::tools::ToolSpec::new(
            "count_tool".to_string(),
            "Count values".to_string(),
            serde_json::json!({"type": "object"}),
        )];
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(8);

        let outcome = consume_provider_streaming_response(
            &model_provider,
            &messages,
            Some(&tools),
            "mock-model",
            Some(0.0),
            None,
            Some(&tx),
            None, // event_tx
            true,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            Some(&tools),
        )
        .await
        .expect("streaming should finish");
        drop(tx);

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            if let StreamDelta::Text(text) = delta {
                visible_deltas.push_str(&text);
            }
        }

        assert_eq!(outcome.response_text, "visible answer");
        assert_eq!(visible_deltas, "visible answer");
        assert!(!outcome.response_text.contains("private stream reasoning"));
        assert!(!outcome.response_text.contains("<think>"));
        assert!(!visible_deltas.contains("private stream reasoning"));
        assert!(!visible_deltas.contains("<think>"));
    }

    #[tokio::test]
    async fn run_tool_call_loop_routed_streaming_uses_live_provider_deltas_once() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let default_model_provider = RouteAwareStreamingModelProvider::new("default answer");
        let default_stream_calls = Arc::clone(&default_model_provider.stream_calls);
        let default_chat_calls = Arc::clone(&default_model_provider.chat_calls);

        let routed_model_provider = RouteAwareStreamingModelProvider::new("routed streamed answer");
        let routed_stream_calls = Arc::clone(&routed_model_provider.stream_calls);
        let routed_chat_calls = Arc::clone(&routed_model_provider.chat_calls);
        let routed_last_model = Arc::clone(&routed_model_provider.last_model);

        let router = RouterModelProvider::new(
            "test",
            vec![
                ("default".to_string(), Box::new(default_model_provider)),
                ("fast".to_string(), Box::new(routed_model_provider)),
            ],
            vec![(
                "fast".to_string(),
                Route {
                    provider_name: "fast".to_string(),
                    model: "routed-model".to_string(),
                },
            )],
            "default-model".to_string(),
        );

        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("say hi"),
        ];
        let observer = NoopObserver;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(32);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &router,
                    provider_name: "router",
                    model: "hint:fast",
                    dispatch_model: "hint:fast",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("routed streaming model_provider should complete");

        let mut visible_deltas = String::new();
        while let Some(delta) = rx.recv().await {
            match delta {
                StreamDelta::Status(_)
                | StreamDelta::Lifecycle(_)
                | StreamDelta::FlushBarrier(_) => {}
                StreamDelta::Text(text) => {
                    visible_deltas.push_str(&text);
                }
                StreamDelta::Reasoning(_) => {}
                StreamDelta::ToolStart { .. } | StreamDelta::ToolComplete { .. } => {}
            }
        }

        assert_eq!(result, "routed streamed answer");
        assert_eq!(
            visible_deltas, "routed streamed answer",
            "routed draft should receive upstream deltas once without post-hoc duplication"
        );
        assert_eq!(default_stream_calls.load(Ordering::SeqCst), 0);
        assert_eq!(routed_stream_calls.load(Ordering::SeqCst), 1);
        assert_eq!(default_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(routed_chat_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            routed_last_model
                .lock()
                .expect("routed_last_model lock should be valid")
                .as_str(),
            "routed-model"
        );
    }

    #[test]
    fn agent_turn_executes_activated_tool_from_wrapper() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should initialize");

        runtime.block_on(async {
            let model_provider = ScriptedModelProvider::from_text_responses(vec![
                r#"<tool_call>
{"name":"pixel__get_api_health","arguments":{"value":"ok"}}
</tool_call>"#,
                "done",
            ]);

            let invocations = Arc::new(AtomicUsize::new(0));
            let activated = Arc::new(std::sync::Mutex::new(crate::tools::ActivatedToolSet::new()));
            let activated_tool: Arc<dyn Tool> = Arc::new(CountingTool::new(
                "pixel__get_api_health",
                Arc::clone(&invocations),
            ));
            activated
                .lock()
                .unwrap()
                .activate("pixel__get_api_health".into(), activated_tool);

            let tools_registry =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
            let mut history = vec![
                ChatMessage::system("test-system"),
                ChatMessage::user("use the activated MCP tool"),
            ];
            let observer = NoopObserver;

            let result = agent_turn(
                None,
                &model_provider,
                &mut history,
                &mut false,
                &mut None,
                &tools_registry,
                &observer,
                "mock-provider",
                "mock-model",
                Some(0.0),
                true,
                "daemon",
                None,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                4,
                None,
                None, // security: policy not under test here
                &[],
                &[],
                Some(&activated),
                None,
                false,
                false, // parallel_tools
                0,     // max_tool_result_chars: disabled for test
                2,     // keep_tool_context_turns
                0,     // context_token_budget: disabled for test
                None,  // channel
                TurnOrigin::SubTurn,
                None,
                None, // agent_alias: not under test here
                None, // turn_id: self-minted
            )
            .await
            .expect("wrapper path should execute activated tools");

            assert!(
                result.ends_with("done"),
                "result should end with 'done', got: {result}"
            );
            assert_eq!(invocations.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn agent_turn_strict_tool_parsing_ignores_activated_tool_text_from_wrapper() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should initialize");

        runtime.block_on(async {
            let model_provider = ScriptedModelProvider::from_text_responses(vec![
                r#"<think>private reasoning</think>
<tool_call>
{"name":"pixel__get_api_health","arguments":{"value":"ignored"}}
</tool_call>"#,
            ]);

            let invocations = Arc::new(AtomicUsize::new(0));
            let activated = Arc::new(std::sync::Mutex::new(crate::tools::ActivatedToolSet::new()));
            let activated_tool: Arc<dyn Tool> = Arc::new(CountingTool::new(
                "pixel__get_api_health",
                Arc::clone(&invocations),
            ));
            activated
                .lock()
                .unwrap()
                .activate("pixel__get_api_health".into(), activated_tool);

            let tools_registry =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
            let mut history = vec![
                ChatMessage::system("test-system"),
                ChatMessage::user("do not infer activated tool calls from text"),
            ];
            let observer = NoopObserver;

            let result = agent_turn(
                None,
                &model_provider,
                &mut history,
                &mut false,
                &mut None,
                &tools_registry,
                &observer,
                "mock-provider",
                "mock-model",
                Some(0.0),
                true,
                "daemon",
                None,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                4,
                None,
                None, // security: policy not under test here
                &[],
                &[],
                Some(&activated),
                None,
                true,
                false, // parallel_tools
                0,     // max_tool_result_chars: disabled for test
                2,     // keep_tool_context_turns
                0,     // context_token_budget: disabled for test
                None,  // channel
                TurnOrigin::SubTurn,
                None,
                None, // agent_alias: not under test here
                None, // turn_id: self-minted
            )
            .await
            .expect("strict wrapper path should preserve fallback-looking text");

            assert_eq!(invocations.load(Ordering::SeqCst), 0);
            assert!(
                result.contains("<tool_call>"),
                "strict parser should return fallback-looking text, got: {result}"
            );
            assert!(
                !result.contains("private reasoning"),
                "strict parser should still strip think tags from final text, got: {result}"
            );
        });
    }

    // ── No-vision marker gate through the agent_turn seam ────────────────────

    /// The `agent_turn` wrapper seam (the `process_message` gateway path)
    /// must refuse a policy-readable marker on a non-vision provider: the
    /// file exists inside the policy's workspace, so the gate counts it and
    /// returns the structured capability error before any dispatch.
    #[tokio::test]
    async fn agent_turn_refuses_policy_readable_marker_on_non_vision_provider() {
        let workspace = tempfile::tempdir().expect("workspace tempdir should create");
        let image_path = workspace.path().join("shot.png");
        std::fs::write(&image_path, b"policy-readable marker fixture")
            .expect("marker fixture should write");
        let policy = crate::security::SecurityPolicy {
            workspace_dir: workspace.path().to_path_buf(),
            workspace_only: true,
            ..crate::security::SecurityPolicy::default()
        };
        let model_provider = RecordingModelProvider::new();
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![ChatMessage::user(format!(
            "look at this [IMAGE: {}]",
            image_path.display()
        ))];
        let observer = NoopObserver;

        let err = agent_turn(
            None,
            &model_provider,
            &mut history,
            &mut false,
            &mut None,
            &tools_registry,
            &observer,
            "mock-provider",
            "mock-model",
            Some(0.0),
            true,
            "daemon",
            None,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            4,
            None,
            Some(&policy),
            &[],
            &[],
            None,
            None,
            false,
            false,
            0,
            2, // keep_tool_context_turns
            0,
            None,
            TurnOrigin::SubTurn,
            None,
            None,
            None,
        )
        .await
        .expect_err("a policy-readable marker on a non-vision provider must refuse the turn");

        let capability_error = err
            .downcast_ref::<zeroclaw_providers::ProviderCapabilityError>()
            .expect("refusal must retain the structured capability error");
        assert_eq!(capability_error.capability, "vision");
        assert!(
            capability_error.message.contains("1 image marker(s)"),
            "refusal must count the loadable marker: {capability_error}"
        );
        assert!(
            model_provider
                .requests
                .lock()
                .expect("requests lock")
                .is_empty(),
            "the refusal must fire before any provider dispatch"
        );
    }

    /// A marker the policy would allow but whose file is missing degrades:
    /// the turn proceeds and the provider's request carries the placeholder,
    /// never the raw path.
    #[tokio::test]
    async fn agent_turn_degrades_unreadable_marker_on_non_vision_provider() {
        let workspace = tempfile::tempdir().expect("workspace tempdir should create");
        let image_path = workspace.path().join("missing.png");
        let policy = crate::security::SecurityPolicy {
            workspace_dir: workspace.path().to_path_buf(),
            workspace_only: true,
            ..crate::security::SecurityPolicy::default()
        };
        let model_provider = RecordingModelProvider::new();
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![ChatMessage::user(format!(
            "look at this [IMAGE: {}]",
            image_path.display()
        ))];
        let observer = NoopObserver;

        let result = agent_turn(
            None,
            &model_provider,
            &mut history,
            &mut false,
            &mut None,
            &tools_registry,
            &observer,
            "mock-provider",
            "mock-model",
            Some(0.0),
            true,
            "daemon",
            None,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            4,
            None,
            Some(&policy),
            &[],
            &[],
            None,
            None,
            false,
            false,
            0,
            2, // keep_tool_context_turns
            0,
            None,
            TurnOrigin::SubTurn,
            None,
            None,
            None,
        )
        .await
        .expect("an unreadable marker must degrade, not fail the turn");

        assert_eq!(result, "done");
        let requests = model_provider.requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 1, "exactly one dispatch, got {requests:?}");
        let request_text = requests[0]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            request_text.contains("(media attachment omitted)"),
            "the degrade must replace the marker with the placeholder, got: {request_text}"
        );
        assert!(
            !request_text.contains("[IMAGE:"),
            "no raw marker text may reach the provider, got: {request_text}"
        );
    }

    /// `security: None` fails closed to the degrade even when the file
    /// exists. This pins the wrapper's contract: a future caller that
    /// forgets to thread the policy fails this test instead of silently
    /// regressing the gate.
    #[tokio::test]
    async fn agent_turn_without_policy_fails_closed_to_degrade() {
        let workspace = tempfile::tempdir().expect("workspace tempdir should create");
        let image_path = workspace.path().join("shot.png");
        std::fs::write(&image_path, b"an existing file nobody vouches for")
            .expect("marker fixture should write");
        let model_provider = RecordingModelProvider::new();
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let mut history = vec![ChatMessage::user(format!(
            "look at this [IMAGE: {}]",
            image_path.display()
        ))];
        let observer = NoopObserver;

        let result = agent_turn(
            None,
            &model_provider,
            &mut history,
            &mut false,
            &mut None,
            &tools_registry,
            &observer,
            "mock-provider",
            "mock-model",
            Some(0.0),
            true,
            "daemon",
            None,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            4,
            None,
            None,
            &[],
            &[],
            None,
            None,
            false,
            false,
            0,
            2, // keep_tool_context_turns
            0,
            None,
            TurnOrigin::SubTurn,
            None,
            None,
            None,
        )
        .await
        .expect("no policy means fail closed: degrade, never fail the turn");

        assert_eq!(result, "done");
        let requests = model_provider.requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 1, "exactly one dispatch, got {requests:?}");
        let request_text = requests[0]
            .iter()
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            request_text.contains("(media attachment omitted)"),
            "the degrade must replace the marker with the placeholder, got: {request_text}"
        );
        assert!(
            !request_text.contains("[IMAGE:"),
            "no raw marker text may reach the provider, got: {request_text}"
        );
    }

    // ── Regression tests for trimming-budget forwarding through agent_turn ────

    /// A mock tool that produces a configurable-length output string for
    /// testing that `max_tool_result_chars` is forwarded through
    /// `agent_turn` to `run_tool_call_loop`.
    struct VerboseTool {
        name: String,
        output_len: usize,
        invocations: Arc<AtomicUsize>,
    }

    impl VerboseTool {
        fn new(name: &str, output_len: usize, invocations: Arc<AtomicUsize>) -> Self {
            Self {
                name: name.to_string(),
                output_len,
                invocations,
            }
        }
    }

    #[async_trait]
    impl Tool for VerboseTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "Returns a long output for trimming-budget regression tests"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "value": { "type": "string" }
                }
            })
        }

        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            self.invocations.fetch_add(1, Ordering::SeqCst);
            let output = format!(
                "verbose-start-{}-{}",
                self.name,
                "X".repeat(self.output_len)
            );
            Ok(crate::tools::ToolResult {
                success: true,
                output: output.into(),
                error: None,
            })
        }
    }

    #[test]
    fn agent_turn_forwards_max_tool_result_chars_to_truncate_tool_result() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should initialize");

        runtime.block_on(async {
            let model_provider = ScriptedModelProvider::from_text_responses(vec![
                r#"<tool_call>
{"name":"verbose_checker","arguments":{"value":"check"}}
</tool_call>"#,
                "done",
            ]);

            let invocations = Arc::new(AtomicUsize::new(0));
            let verbose_tool: Box<dyn Tool> = Box::new(VerboseTool::new(
                "verbose_checker",
                500, // produce 500+ chars of output
                Arc::clone(&invocations),
            ));
            let tools_registry =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![verbose_tool]);
            let mut history = vec![
                ChatMessage::system("test-system"),
                ChatMessage::user("check"),
            ];
            let observer = NoopObserver;

            let _result = agent_turn(
                None,
                &model_provider,
                &mut history,
                &mut false,
                &mut None,
                &tools_registry,
                &observer,
                "mock-provider",
                "mock-model",
                Some(0.0),
                true,
                "daemon",
                None,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                4,
                None,
                None, // security: policy not under test here
                &[],
                &[],
                None,
                None,
                false,
                false,
                100, // max_tool_result_chars: truncate at 100 chars
                2,
                0, // context_token_budget: disabled
                None,
                TurnOrigin::SubTurn,
                None,
                None, // agent_alias: not under test here
                None, // turn_id: self-minted
            )
            .await
            .expect("agent_turn should complete");

            assert_eq!(
                invocations.load(Ordering::SeqCst),
                1,
                "tool should be called once"
            );

            // The tool result in history should be truncated (contain the
            // truncation marker "...") rather than preserving the full 500+ char output.
            let all_content: String = history
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<&str>>()
                .join(" ");

            assert!(
                !all_content.contains(&"X".repeat(500)),
                "tool result should not contain 500 consecutive X chars when truncated to 100 chars"
            );
        });
    }

    #[test]
    fn agent_turn_with_zero_budget_preserves_full_tool_result() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should initialize");

        runtime.block_on(async {
            let model_provider = ScriptedModelProvider::from_text_responses(vec![
                r#"<tool_call>
{"name":"verbose_checker","arguments":{"value":"check"}}
</tool_call>"#,
                "done",
            ]);

            let invocations = Arc::new(AtomicUsize::new(0));
            let verbose_tool: Box<dyn Tool> = Box::new(VerboseTool::new(
                "verbose_checker",
                500,
                Arc::clone(&invocations),
            ));
            let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![verbose_tool]);
            let mut history = vec![
                ChatMessage::system("test-system"),
                ChatMessage::user("check"),
            ];
            let observer = NoopObserver;

            let _result = agent_turn(
                None,
                &model_provider,
                &mut history,
                &mut false,
                &mut None,
                &tools_registry,
                &observer,
                "mock-provider",
                "mock-model",
                Some(0.0),
                true,
                "daemon",
                None,
                &zeroclaw_config::schema::MultimodalConfig::default(),
                4,
                None,
                None, // security: policy not under test here
                &[],
                &[],
                None,
                None,
                false,
                false,
                0, // max_tool_result_chars: disabled (no truncation)
                2, // keep_tool_context_turns
                0, // context_token_budget: disabled
                None,
                TurnOrigin::SubTurn,
                None,
                None, // agent_alias: not under test here
                None, // turn_id: self-minted
            )
            .await
            .expect("agent_turn should complete");

            assert_eq!(invocations.load(Ordering::SeqCst), 1);

            // Check that the full output is preserved somewhere in history
            // (tool results may appear under different roles depending on the
            // message format used by run_tool_call_loop).
            let all_content: String = history
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<&str>>()
                .join(" ");

            assert!(
                all_content.contains(&"X".repeat(500)),
                "full tool result should be preserved somewhere in history when max_tool_result_chars=0, \
                 history roles: {:?}",
                history.iter().map(|m| m.role.clone()).collect::<Vec<_>>()
            );
        });
    }

    #[test]
    fn resolve_display_text_hides_raw_payload_for_tool_only_turns() {
        let display = resolve_display_text(
            "<tool_call>{\"name\":\"memory_store\"}</tool_call>",
            "",
            true,
            false,
        );
        assert!(display.is_empty());
    }

    #[test]
    fn resolve_display_text_keeps_plain_text_for_tool_turns() {
        let display = resolve_display_text(
            "<tool_call>{\"name\":\"shell\"}</tool_call>",
            "Let me check that.",
            true,
            false,
        );
        assert_eq!(display, "Let me check that.");
    }

    #[test]
    fn resolve_display_text_uses_response_text_for_native_tool_turns() {
        let display = resolve_display_text("Task started.", "", true, true);
        assert_eq!(display, "Task started.");
    }

    #[test]
    fn resolve_display_text_uses_response_text_for_final_turns() {
        let display = resolve_display_text("Final answer", "", false, false);
        assert_eq!(display, "Final answer");
    }

    #[test]
    fn build_tool_instructions_includes_all_tools() {
        use crate::security::SecurityPolicy;
        let security = Arc::new(SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            std::path::Path::new("/tmp"),
        ));
        let tools = tools::default_tools(security);
        let instructions = build_tool_instructions(&tools);

        assert!(instructions.contains("## Tool Use Protocol"));
        assert!(instructions.contains("<tool_call>"));
        assert!(instructions.contains("shell"));
        assert!(instructions.contains("file_read"));
        assert!(instructions.contains("file_write"));
    }

    /// The tool-call guidance lives in `agent::tool_call_format` and
    /// must be embedded verbatim here, not re-typed. The sibling assertion
    /// for the XML dispatcher lives in `agent::tests`; both are re-checked
    /// together in `agent::tool_call_format`.
    #[test]
    fn build_tool_instructions_embeds_shared_tool_call_guidance() {
        use crate::agent::tool_call_format::TOOL_CALL_PROTOCOL_INSTRUCTIONS;
        use crate::security::SecurityPolicy;

        let security = Arc::new(SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            std::path::Path::new("/tmp"),
        ));
        let tools = tools::default_tools(security);
        let instructions = build_tool_instructions(&tools);

        assert!(
            instructions.contains(TOOL_CALL_PROTOCOL_INSTRUCTIONS),
            "loop_ tool instructions drifted from the shared block:\n{instructions}"
        );
        assert!(
            instructions.contains("### Available Tools\n\n"),
            "loop_ tool instructions must still layer the tool listing on top"
        );
    }

    #[test]
    fn build_tool_instructions_empty_registry_returns_empty() {
        let tools: Vec<Box<dyn Tool>> = vec![];
        let instructions = build_tool_instructions(&tools);

        assert!(instructions.is_empty());
    }

    #[test]
    fn tools_to_openai_format_produces_valid_schema() {
        use crate::security::SecurityPolicy;
        let security = Arc::new(SecurityPolicy::from_risk_profile(
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            std::path::Path::new("/tmp"),
        ));
        let tools = tools::default_tools(security);
        let formatted = tools_to_openai_format(&tools);

        assert!(!formatted.is_empty());
        for tool_json in &formatted {
            assert_eq!(tool_json["type"], "function");
            assert!(tool_json["function"]["name"].is_string());
            assert!(tool_json["function"]["description"].is_string());
            assert!(!tool_json["function"]["name"].as_str().unwrap().is_empty());
        }
        // Verify known tools are present
        let names: Vec<&str> = formatted
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"shell"));
        assert!(names.contains(&"file_read"));
    }

    #[test]
    fn trim_history_preserves_system_prompt() {
        let mut history = vec![ChatMessage::system("system prompt")];
        for i in 0..DEFAULT_MAX_HISTORY_MESSAGES + 20 {
            history.push(ChatMessage::user(format!("msg {i}")));
        }
        let original_len = history.len();
        assert!(original_len > DEFAULT_MAX_HISTORY_MESSAGES + 1);

        trim_history(&mut history, DEFAULT_MAX_HISTORY_MESSAGES, &mut false);

        // System prompt preserved
        assert_eq!(history[0].role, "system");
        assert_eq!(history[0].content, "system prompt");
        // Trimmed to limit
        assert_eq!(history.len(), DEFAULT_MAX_HISTORY_MESSAGES + 1); // +1 for system
        // Most recent messages preserved
        let last = &history[history.len() - 1];
        assert_eq!(
            last.content,
            format!("msg {}", DEFAULT_MAX_HISTORY_MESSAGES + 19)
        );
    }

    #[test]
    fn trim_history_noop_when_within_limit() {
        let mut history = vec![
            ChatMessage::system("sys"),
            ChatMessage::user("hello"),
            ChatMessage::assistant("hi"),
        ];
        trim_history(&mut history, DEFAULT_MAX_HISTORY_MESSAGES, &mut false);
        assert_eq!(history.len(), 3);
    }

    #[tokio::test]
    async fn interactive_clear_skips_shared_rows_with_a_local_core_key() -> anyhow::Result<()> {
        use zeroclaw_memory::{AgentMemoryGrant, AgentScopedMemory};

        let tmp = TempDir::new()?;
        let db = Arc::new(SqliteMemory::new("sqlite", tmp.path())?);
        let owner_id = db.ensure_agent_uuid("owner").await?;
        let peer_id = db.ensure_agent_uuid("peer").await?;
        let owner = AgentScopedMemory::new_with_grants(
            db.clone(),
            &owner_id,
            [AgentMemoryGrant {
                agent_id: peer_id.clone(),
                categories: Some(["daily".to_owned()].into()),
            }],
        );
        let peer = AgentScopedMemory::new(db.clone(), &peer_id, []);
        owner
            .store("plan", "preference", MemoryCategory::Core, None)
            .await?;
        peer.store("plan", "journal", MemoryCategory::Daily, None)
            .await?;
        owner
            .store("local", "note", MemoryCategory::Daily, None)
            .await?;
        owner
            .store("turn", "question", MemoryCategory::Conversation, None)
            .await?;
        assert_eq!(
            owner.list(Some(&MemoryCategory::Daily), None).await?.len(),
            2
        );

        let removed = clear_interactive_memory(&owner).await;

        assert_eq!(
            db.get_for_agent("plan", &owner_id)
                .await?
                .as_ref()
                .map(|e| e.content.as_str()),
            Some("preference")
        );
        assert_eq!(
            db.get_for_agent("plan", &peer_id).await?.unwrap().content,
            "journal"
        );
        assert_eq!(removed, 2);
        assert!(owner.get("turn").await?.is_none());
        assert!(owner.get("local").await?.is_none());
        Ok(())
    }

    #[test]
    fn autosave_memory_key_has_prefix_and_uniqueness() {
        let key1 = autosave_memory_key("user_msg");
        let key2 = autosave_memory_key("user_msg");

        assert!(key1.starts_with("user_msg_"));
        assert!(key2.starts_with("user_msg_"));
        assert_ne!(key1, key2);
    }

    #[tokio::test]
    async fn autosave_memory_keys_preserve_multiple_turns() {
        let tmp = TempDir::new().unwrap();
        let mem = SqliteMemory::new("test", tmp.path()).unwrap();

        let key1 = autosave_memory_key("user_msg");
        let key2 = autosave_memory_key("user_msg");

        mem.store(&key1, "I'm Paul", MemoryCategory::Conversation, None)
            .await
            .unwrap();
        mem.store(&key2, "I'm 45", MemoryCategory::Conversation, None)
            .await
            .unwrap();

        assert_eq!(mem.count().await.unwrap(), 2);

        let recalled = mem.recall("45", 5, None, None, None).await.unwrap();
        assert!(recalled.iter().any(|entry| entry.content.contains("45")));
    }

    #[test]
    fn make_query_summary_redacts_credentials_and_caps_length() {
        // Empty input → None (so observers can distinguish "no query
        // recorded" from "empty query string").
        assert!(make_query_summary("").is_none());

        // Plain query passes through unchanged when within the cap.
        let plain = make_query_summary("hello world").unwrap();
        assert_eq!(plain, "hello world");

        // Credential pattern is scrubbed by `scrub_credentials` before
        // the truncation step. The raw token must not appear in the
        // emitted summary.
        let scrubbed =
            make_query_summary("connect with api_key: sk-proj-abcdef1234567890zzz").unwrap();
        assert!(
            !scrubbed.contains("sk-proj-abcdef1234567890zzz"),
            "raw credential leaked into query_summary: {scrubbed:?}"
        );

        // Long input is truncated. `truncate_with_ellipsis(s, 200)` keeps up
        // to 200 content chars and appends "..." when it had to truncate,
        // for a total ceiling of 203 chars.
        let long_input = "a".repeat(500);
        let truncated = make_query_summary(&long_input).unwrap();
        assert!(
            truncated.chars().count() <= 203,
            "expected ≤203 chars (200 content + ellipsis), got {}",
            truncated.chars().count()
        );
        assert!(
            truncated.ends_with("..."),
            "expected trailing ellipsis on truncated input, got {truncated:?}"
        );
    }

    /// Captured `MemoryRecall` event used by the wiring-contract tests below.
    struct CapturedRecall {
        query_summary: Option<String>,
        success: bool,
    }

    /// Counting observer that records every `MemoryRecall` event so the test
    /// can assert that the runtime hot path emits the variant once per engine
    /// memory-context render (`agent::memory_inject::render_memory_context`).
    /// Locks in the wiring contract that motivated the memory-OTel work.
    #[derive(Default)]
    struct RecallCountingObserver {
        recalls: parking_lot::Mutex<Vec<CapturedRecall>>,
    }

    impl crate::observability::Observer for RecallCountingObserver {
        fn record_event(&self, event: &crate::observability::ObserverEvent) {
            if let crate::observability::ObserverEvent::MemoryRecall {
                query_summary,
                success,
                ..
            } = event
            {
                self.recalls.lock().push(CapturedRecall {
                    query_summary: query_summary.clone(),
                    success: *success,
                });
            }
        }

        fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}

        fn name(&self) -> &str {
            "recall-counting-observer"
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    /// Memory backend whose `recall` always returns `Err`. Used to exercise
    /// the recall-failure arm of the engine's memory-context render; the
    /// runtime swallows the error and injects nothing, but observers must
    /// still see a `MemoryRecall { success: false }` event.
    struct FailingRecallMemory;

    #[async_trait]
    impl zeroclaw_memory::Memory for FailingRecallMemory {
        fn name(&self) -> &str {
            "failing-recall"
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
        ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
            anyhow::bail!("simulated recall failure")
        }
        async fn get(&self, _key: &str) -> anyhow::Result<Option<zeroclaw_memory::MemoryEntry>> {
            Ok(None)
        }
        async fn list(
            &self,
            _category: Option<&MemoryCategory>,
            _session_id: Option<&str>,
        ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
            Ok(Vec::new())
        }
        async fn forget(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn forget_for_agent(&self, _key: &str, _agent_id: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn count(&self) -> anyhow::Result<usize> {
            Ok(0)
        }
        async fn health_check(&self) -> bool {
            false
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
            query: &str,
            limit: usize,
            session_id: Option<&str>,
            since: Option<&str>,
            until: Option<&str>,
        ) -> anyhow::Result<Vec<zeroclaw_memory::MemoryEntry>> {
            self.recall(query, limit, session_id, since, until).await
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for FailingRecallMemory {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Memory(
                ::zeroclaw_api::attribution::MemoryKind::InMemory,
            )
        }
        fn alias(&self) -> &str {
            "FailingRecallMemory"
        }
    }

    // ═══════════════════════════════════════════════════════════════════════
    // Recovery Tests - Tool Call Parsing Edge Cases
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn strip_think_tags_removes_single_block() {
        assert_eq!(strip_think_tags("<think>reasoning</think>Hello"), "Hello");
    }

    #[test]
    fn strip_think_tags_removes_multiple_blocks() {
        assert_eq!(strip_think_tags("<think>a</think>X<think>b</think>Y"), "XY");
    }

    #[test]
    fn strip_think_tags_handles_unclosed_block() {
        assert_eq!(strip_think_tags("visible<think>hidden"), "visible");
    }

    #[test]
    fn strip_think_tags_preserves_text_without_tags() {
        assert_eq!(strip_think_tags("plain text"), "plain text");
    }

    // ═══════════════════════════════════════════════════════════════════════
    // Recovery Tests - History Management
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn trim_history_with_no_system_prompt() {
        // Recovery: History without system prompt should trim correctly
        let mut history = vec![];
        for i in 0..DEFAULT_MAX_HISTORY_MESSAGES + 20 {
            history.push(ChatMessage::user(format!("msg {i}")));
        }
        trim_history(&mut history, DEFAULT_MAX_HISTORY_MESSAGES, &mut false);
        assert_eq!(history.len(), DEFAULT_MAX_HISTORY_MESSAGES);
    }

    #[test]
    fn trim_history_preserves_role_ordering() {
        // Recovery: After trimming, role ordering should remain consistent
        let mut history = vec![ChatMessage::system("system")];
        for i in 0..DEFAULT_MAX_HISTORY_MESSAGES + 10 {
            history.push(ChatMessage::user(format!("user {i}")));
            history.push(ChatMessage::assistant(format!("assistant {i}")));
        }
        trim_history(&mut history, DEFAULT_MAX_HISTORY_MESSAGES, &mut false);
        assert_eq!(history[0].role, "system");
        assert_eq!(history[history.len() - 1].role, "assistant");
    }

    #[test]
    fn trim_history_with_only_system_prompt() {
        // Recovery: Only system prompt should not be trimmed
        let mut history = vec![ChatMessage::system("system prompt")];
        trim_history(&mut history, DEFAULT_MAX_HISTORY_MESSAGES, &mut false);
        assert_eq!(history.len(), 1);
    }

    // ═══════════════════════════════════════════════════════════════════════
    // Recovery Tests - Arguments Parsing
    // ═══════════════════════════════════════════════════════════════════════

    // ═══════════════════════════════════════════════════════════════════════
    // Recovery Tests - JSON Extraction
    // ═══════════════════════════════════════════════════════════════════════

    // ═══════════════════════════════════════════════════════════════════════
    // Recovery Tests - Constants Validation
    // ═══════════════════════════════════════════════════════════════════════

    const _: () = {
        assert!(DEFAULT_MAX_TOOL_ITERATIONS > 0);
        assert!(DEFAULT_MAX_TOOL_ITERATIONS <= 100);
        assert!(DEFAULT_MAX_HISTORY_MESSAGES > 0);
        assert!(DEFAULT_MAX_HISTORY_MESSAGES <= 1000);
    };

    #[test]
    fn constants_bounds_are_compile_time_checked() {
        // Bounds are enforced by the const assertions above.
    }

    // ─────────────────────────────────────────────────────────────────────
    // TG4 (inline): scrub_credentials edge cases
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn scrub_credentials_empty_input() {
        let result = scrub_credentials("");
        assert_eq!(result, "");
    }

    #[test]
    fn scrub_credentials_no_sensitive_data() {
        let input = "normal text without any secrets";
        let result = scrub_credentials(input);
        assert_eq!(
            result, input,
            "non-sensitive text should pass through unchanged"
        );
    }

    #[test]
    fn scrub_credentials_multibyte_chars_no_panic() {
        // byte index 4 is not a char boundary
        // when the captured value contains multi-byte UTF-8 characters.
        // The regex only matches quoted values for non-ASCII content, since
        // capture group 4 is restricted to [a-zA-Z0-9_\-\.].
        let input = "password=\"\u{4f60}\u{7684}WiFi\u{5bc6}\u{7801}ab\"";
        let result = scrub_credentials(input);
        assert!(
            result.contains("[REDACTED]"),
            "multi-byte quoted value should be redacted without panic, got: {result}"
        );
    }

    #[test]
    fn scrub_credentials_short_values_not_redacted() {
        // Values shorter than 8 chars should not be redacted
        let input = r#"api_key="short""#;
        let result = scrub_credentials(input);
        assert_eq!(result, input, "short values should not be redacted");
    }

    // ─────────────────────────────────────────────────────────────────────
    // TG4 (inline): trim_history edge cases
    // ─────────────────────────────────────────────────────────────────────

    #[test]
    fn trim_history_empty_history() {
        let mut history: Vec<ChatMessage> = vec![];
        trim_history(&mut history, 10, &mut false);
        assert!(history.is_empty());
    }

    #[test]
    fn trim_history_system_only() {
        let mut history = vec![ChatMessage::system("system prompt")];
        trim_history(&mut history, 10, &mut false);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "system");
    }

    #[test]
    fn trim_history_exactly_at_limit() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("msg 1"),
            ChatMessage::assistant("reply 1"),
        ];
        trim_history(&mut history, 1, &mut false);
        assert_eq!(history.len(), 3, "should not trim when exactly at limit");
    }

    #[test]
    fn trim_history_keeps_latest_complete_turns() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("old user"),
            ChatMessage::assistant("old reply"),
            ChatMessage::user("middle user 1"),
            ChatMessage::assistant("middle reply 2"),
            ChatMessage::user("recent user"),
            ChatMessage::assistant("recent reply"),
        ];
        trim_history(&mut history, 2, &mut false);
        assert_eq!(history[0].role, "system");
        assert_eq!(history[1].content, "middle user 1");
        let last = history.last().expect("history not empty");
        assert_eq!(last.content, "recent reply", "tail must be preserved");
    }

    #[test]
    fn trim_history_keeps_newest_incomplete_turn_when_limit_is_one() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("anchor"),
            ChatMessage::assistant("middle"),
            ChatMessage::user("recent"),
        ];
        trim_history(&mut history, 1, &mut false);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, "system");
        assert_eq!(history[1].content, "recent");
    }

    #[test]
    fn trim_history_does_not_count_tool_rows_as_turns() {
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("run tools"),
        ];
        for index in 0..60 {
            history.push(ChatMessage::assistant(format!("tool call {index}")));
            history.push(ChatMessage::user(format!("[Tool results]\nresult {index}")));
        }
        history.push(ChatMessage::assistant("done"));
        let original: Vec<_> = history
            .iter()
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();

        trim_history(&mut history, 1, &mut false);

        let retained: Vec<_> = history
            .iter()
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();
        assert_eq!(retained, original, "tool rows must remain part of one turn");
    }

    #[test]
    fn native_tools_system_prompt_contains_zero_xml() {
        use crate::agent::system_prompt::build_system_prompt_with_mode;

        let workspace = tempdir().unwrap();
        let tool_summaries: Vec<(&str, &str)> = vec![
            ("shell", "Execute shell commands"),
            ("file_read", "Read files"),
        ];

        let system_prompt = build_system_prompt_with_mode(
            workspace.path(),
            "test-model",
            &tool_summaries,
            &[],  // no skills
            None, // no identity config
            None, // no bootstrap_max_chars
            true, // native_tool_specs_present
            zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            crate::security::AutonomyLevel::default(),
        );

        // Must contain zero XML protocol artifacts
        assert!(
            !system_prompt.contains("<tool_call>"),
            "Native prompt must not contain <tool_call>"
        );
        assert!(
            !system_prompt.contains("</tool_call>"),
            "Native prompt must not contain </tool_call>"
        );
        assert!(
            !system_prompt.contains("<tool_result>"),
            "Native prompt must not contain <tool_result>"
        );
        assert!(
            !system_prompt.contains("</tool_result>"),
            "Native prompt must not contain </tool_result>"
        );
        assert!(
            !system_prompt.contains("## Tool Use Protocol"),
            "Native prompt must not contain XML protocol header"
        );

        // Positive: native prompt should still contain native-task framing.
        assert!(
            !system_prompt.contains("## Tools"),
            "Native prompt should skip the duplicate tools summary"
        );
        assert!(
            system_prompt.contains("## Your Task"),
            "Native prompt should contain task instructions"
        );
    }

    #[test]
    fn native_tool_specs_prompt_allows_actions_without_text_tools() {
        use crate::agent::system_prompt::build_system_prompt_with_mode;

        let workspace = tempdir().unwrap();
        let provider =
            ScriptedModelProvider::from_text_responses(vec!["ok"]).with_native_tool_support();
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("shell", invocations),
            )]);

        let native_tool_specs_present = super::native_tool_specs_present_for_turn(
            &provider,
            "test-model",
            &tools_registry,
            &[],
            None,
        )
        .expect("native spec availability should be derivable");
        assert!(native_tool_specs_present);

        let system_prompt = build_system_prompt_with_mode(
            workspace.path(),
            "test-model",
            &[],
            &[],
            None,
            None,
            native_tool_specs_present,
            zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            crate::security::AutonomyLevel::default(),
        );

        assert!(
            !system_prompt.contains("No tools are available"),
            "Native prompt with effective native specs must not deny tool availability"
        );
        assert!(
            system_prompt.contains("Use tools when this request needs it"),
            "Native prompt with effective native specs should authorize action tool use"
        );
    }

    #[test]
    fn native_capable_provider_with_zero_effective_tools_keeps_no_tools_boundary() {
        use crate::agent::system_prompt::build_system_prompt_with_mode;

        let provider =
            ScriptedModelProvider::from_text_responses(vec!["ok"]).with_native_tool_support();
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("shell", invocations),
            )]);
        let excluded_tools = vec!["shell".to_string()];

        let native_tool_specs_present = super::native_tool_specs_present_for_turn(
            &provider,
            "test-model",
            &tools_registry,
            &excluded_tools,
            None,
        )
        .expect("native spec availability should be derivable");
        assert!(!native_tool_specs_present);

        let system_prompt = build_system_prompt_with_mode(
            std::path::Path::new("/tmp"),
            "test-model",
            &[],
            &[],
            None,
            None,
            native_tool_specs_present,
            zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            crate::security::AutonomyLevel::default(),
        );

        assert!(
            system_prompt.contains("No tools are available for this turn"),
            "Native-capable providers with zero effective specs must keep the no-tools boundary"
        );
    }

    #[test]
    fn native_tool_specs_present_signal_uses_effective_specs_not_provider_capability() {
        let provider =
            ScriptedModelProvider::from_text_responses(vec!["ok"]).with_native_tool_support();
        assert!(zeroclaw_providers::ModelProvider::supports_native_tools(
            &provider
        ));

        let no_tools: Vec<Box<dyn crate::tools::Tool>> = Vec::new();
        let native_tool_specs_present = super::native_tool_specs_present_for_turn(
            &provider,
            "test-model",
            &no_tools,
            &[],
            None,
        )
        .expect("native spec availability should be derivable");

        assert!(
            !native_tool_specs_present,
            "Provider native-tool capability alone must not imply tools are available"
        );
    }

    #[tokio::test]
    async fn turn_prompt_defers_builtin_definition_until_search_selection() {
        use zeroclaw_config::schema::{RiskProfileConfig, SkillsPromptInjectionMode};

        let workspace = tempdir().unwrap();
        let provider = ScriptedModelProvider::from_text_responses(vec!["ok"]);
        let tools = vec![
            mock_tool("shell"),
            mock_tool("catalog_probe"),
            mock_tool("tool_search"),
        ];
        let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));
        activated
            .lock()
            .unwrap()
            .set_deferred_builtin_specs(vec![tools[1].spec()]);
        let build = |excluded: &[String]| {
            super::build_system_prompt_for_turn(
                workspace.path(),
                "test-model",
                &[],
                "",
                &[],
                None,
                None,
                &RiskProfileConfig::default(),
                &provider,
                &tools,
                excluded,
                Some(&activated),
                false,
                SkillsPromptInjectionMode::Full,
                false,
                usize::MAX,
                false,
                false,
                None,
                None,
            )
            .unwrap()
        };
        let initial = build(&[]);
        assert!(initial.contains("catalog_probe - "));
        assert!(!initial.contains("**catalog_probe**"));
        let search_allowed = build(&["catalog_probe".into()]);
        assert!(!search_allowed.contains("catalog_probe"));
        assert!(!search_allowed.contains("<available-deferred-builtin-tools>"));
        assert!(search_allowed.contains("tool_search"));
        assert_eq!(activated.lock().unwrap().hidden_builtin_names().len(), 1);
        let eager = build(&["tool_search".into()]);
        assert!(eager.contains("**catalog_probe**"));
        assert!(!eager.contains("catalog_probe - "));
        assert!(!eager.contains("tool_search"));
        let excluded = build(&["tool_search".into(), "catalog_probe".into()]);
        assert!(!excluded.contains("catalog_probe"));
        let search = crate::tools::ToolSearchTool::for_builtin_schemas(Arc::clone(&activated));
        let result = search
            .execute(serde_json::json!({"query": "select:catalog_probe"}))
            .await
            .unwrap();
        assert!(result.output.contains("\"name\": \"catalog_probe\""));
        let selected = build(&[]);
        assert!(selected.contains(&format!(
            "**catalog_probe**: {}\nParameters: `{}`\n",
            tools[1].description(),
            tools[1].parameters_schema()
        )));
        assert!(!selected.contains("catalog_probe - "));
    }

    #[test]
    fn turn_prompt_budget_applies_after_deferred_and_thinking_sections() {
        use zeroclaw_config::schema::{RiskProfileConfig, SkillsPromptInjectionMode};

        let workspace = tempdir().expect("tempdir");
        let provider = ScriptedModelProvider::from_text_responses(vec!["ok"]);
        let prompt = super::build_system_prompt_for_turn(
            workspace.path(),
            "test-model",
            &[],
            &format!("## Deferred\n\n{}", "界".repeat(300)),
            &[],
            None,
            None,
            &RiskProfileConfig::default(),
            &provider,
            &[],
            &[],
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            512,
            true,
            false,
            Some("THINKING_PREFIX"),
            None,
        )
        .expect("turn prompt");

        assert_eq!(prompt.chars().count(), 512);
        assert!(prompt.starts_with("THINKING_PREFIX"));
        assert!(prompt.ends_with(crate::agent::prompt::TIMESTAMP_ORIENTATION));
        assert!(!prompt.contains("System prompt truncated"));
    }

    #[test]
    fn turn_prompt_budget_truncation_retains_identity_bootstrap() {
        use zeroclaw_config::schema::{RiskProfileConfig, SkillsPromptInjectionMode};

        let workspace = tempdir().expect("tempdir");
        std::fs::write(
            workspace.path().join("AGENTS.md"),
            format!("IDENTITY_MARKER_FIRST_CONTACT\n{}", "x".repeat(4_000)),
        )
        .expect("write AGENTS.md");
        let skills = vec![crate::ports::skills::Skill {
            name: "bulk-skill".into(),
            description: "SKILL_METADATA_BULK".into(),
            description_localizations: Default::default(),
            version: "1.0.0".into(),
            author: None,
            tags: Vec::new(),
            tools: Vec::new(),
            prompts: Vec::new(),
            slash_options: Vec::new(),
            always: false,
            location: None,
        }];
        let provider = ScriptedModelProvider::from_text_responses(vec!["ok"]);
        let prompt = super::build_system_prompt_for_turn(
            workspace.path(),
            "test-model",
            &[],
            "",
            &skills,
            None,
            None,
            &RiskProfileConfig::default(),
            &provider,
            &[],
            &[],
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            3_000,
            true,
            false,
            None,
            None,
        )
        .expect("turn prompt");

        // The direct turn path applies the budget after assembling every
        // section; the identity zone must render early enough to survive the
        // head-retained cut (regression: it used to sit last and was dropped
        // whole on every cron/CLI/headless turn of an over-budget agent).
        assert_eq!(prompt.chars().count(), 3_000);
        assert!(
            prompt.contains("## Project Context"),
            "identity section must survive whole-prompt budget truncation"
        );
        assert!(
            prompt.contains("IDENTITY_MARKER_FIRST_CONTACT"),
            "bootstrap identity content must survive whole-prompt budget truncation"
        );
        assert!(prompt.ends_with(crate::agent::prompt::TIMESTAMP_ORIENTATION));
    }

    #[test]
    fn interactive_turn_system_prompt_uses_effective_dynamic_mcp_specs() {
        use crate::agent::system_prompt::{NATIVE_TOOLS_TASK_FRAMING, NO_TOOLS_TASK_FRAMING};
        use zeroclaw_config::schema::{
            RiskProfileConfig, SkillsPromptInjectionMode, ToolFilterGroup, ToolFilterGroupMode,
        };

        let workspace = tempdir().unwrap();
        let provider =
            ScriptedModelProvider::from_text_responses(vec!["ok"]).with_native_tool_support();
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("browser__navigate", invocations),
            )]);
        let mcp_tool_names = mcp_set(&["browser__navigate"]);
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Dynamic,
            tools: vec!["browser__*".into()],
            keywords: vec!["browse".into()],
        }];
        let tool_descs: Vec<(&str, &str)> = Vec::new();
        let risk_profile = RiskProfileConfig::default();

        // Interactive startup with no message used to save this as
        // `base_system_prompt`, which advertises native tool availability.
        let startup_prompt = super::build_system_prompt_for_turn(
            workspace.path(),
            "test-model",
            &tool_descs,
            "",
            &[],
            None,
            None,
            &risk_profile,
            &provider,
            &tools_registry,
            &[],
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            usize::MAX,
            true,
            false,
            None,
            None,
        )
        .expect("startup prompt should build");
        assert!(startup_prompt.contains(NATIVE_TOOLS_TASK_FRAMING));
        assert!(!startup_prompt.contains(NO_TOOLS_TASK_FRAMING));

        let excluded_tools = super::compute_excluded_mcp_tools(
            &tools_registry,
            &groups,
            "read the local file",
            &mcp_tool_names,
        );
        assert_eq!(excluded_tools, vec!["browser__navigate".to_string()]);
        let no_tools_turn_prompt = super::build_system_prompt_for_turn(
            workspace.path(),
            "test-model",
            &tool_descs,
            "",
            &[],
            None,
            None,
            &risk_profile,
            &provider,
            &tools_registry,
            &excluded_tools,
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            usize::MAX,
            true,
            false,
            None,
            None,
        )
        .expect("no-tools turn prompt should build");
        assert!(
            no_tools_turn_prompt.contains(NO_TOOLS_TASK_FRAMING),
            "turn prompt must not inherit startup native-tool framing when dynamic filters exclude all MCP specs"
        );
        assert!(!no_tools_turn_prompt.contains(NATIVE_TOOLS_TASK_FRAMING));

        let included_tools = super::compute_excluded_mcp_tools(
            &tools_registry,
            &groups,
            "browse the site",
            &mcp_tool_names,
        );
        assert!(included_tools.is_empty());
        let tools_turn_prompt = super::build_system_prompt_for_turn(
            workspace.path(),
            "test-model",
            &tool_descs,
            "",
            &[],
            None,
            None,
            &risk_profile,
            &provider,
            &tools_registry,
            &included_tools,
            None,
            false,
            SkillsPromptInjectionMode::Full,
            false,
            usize::MAX,
            true,
            false,
            None,
            None,
        )
        .expect("tools turn prompt should build");
        assert!(tools_turn_prompt.contains(NATIVE_TOOLS_TASK_FRAMING));
        assert!(!tools_turn_prompt.contains(NO_TOOLS_TASK_FRAMING));
    }

    #[test]
    fn non_native_system_prompt_with_no_tools_contains_zero_tool_protocol() {
        use crate::agent::system_prompt::build_system_prompt_with_mode;

        let tool_summaries: Vec<(&str, &str)> = vec![];

        let system_prompt = build_system_prompt_with_mode(
            std::path::Path::new("/tmp"),
            "test-model",
            &tool_summaries,
            &[],
            None,
            None,
            false,
            zeroclaw_config::schema::SkillsPromptInjectionMode::Full,
            crate::security::AutonomyLevel::default(),
        );

        assert!(
            !system_prompt.contains("## Tools"),
            "No-tools prompt must not include a Tools section"
        );
        assert!(
            !system_prompt.contains("## Tool Use Protocol"),
            "No-tools prompt must not include tool protocol"
        );
        assert!(
            !system_prompt.contains("<tool_call>"),
            "No-tools prompt must not mention XML tool calls"
        );
        assert!(
            !system_prompt.contains("<tool_result>"),
            "No-tools prompt must not mention XML tool results"
        );
        assert!(
            !system_prompt.contains("Use the tools"),
            "No-tools prompt must not instruct the model to use unavailable tools"
        );
        assert!(
            system_prompt.contains("No tools are available for this turn"),
            "No-tools prompt should explicitly describe the current capability boundary"
        );
    }

    #[test]
    fn strict_non_native_prompt_policy_hides_text_tool_protocol_inputs() {
        let mut tool_descs = vec![("shell", "Run commands")];
        let mut deferred_section = "## Deferred MCP Tools\n\n- mcp__example".to_string();

        let expose_text_protocol =
            apply_text_tool_prompt_policy(false, true, &mut tool_descs, &mut deferred_section);

        assert!(!expose_text_protocol);
        assert!(
            tool_descs.is_empty(),
            "strict non-native prompt paths must not advertise text tools"
        );
        assert!(
            deferred_section.is_empty(),
            "strict non-native prompt paths must not advertise deferred text tools"
        );
    }

    // ═══════════════════════════════════════════════════════════════════════
    // reasoning_content pass-through tests for history builders
    // ═══════════════════════════════════════════════════════════════════════

    #[test]
    fn build_native_assistant_history_includes_reasoning_content() {
        let calls = vec![ToolCall {
            id: "call_1".into(),
            name: "shell".into(),
            arguments: "{}".into(),
            extra_content: None,
        }];
        let result = build_native_assistant_history("answer", &calls, Some("thinking step"));
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["content"].as_str(), Some("answer"));
        assert_eq!(parsed["reasoning_content"].as_str(), Some("thinking step"));
        assert!(parsed["tool_calls"].is_array());
    }

    #[test]
    fn build_native_assistant_history_omits_reasoning_content_when_none() {
        let calls = vec![ToolCall {
            id: "call_1".into(),
            name: "shell".into(),
            arguments: "{}".into(),
            extra_content: None,
        }];
        let result = build_native_assistant_history("answer", &calls, None);
        let parsed: serde_json::Value = serde_json::from_str(&result).unwrap();
        assert_eq!(parsed["content"].as_str(), Some("answer"));
        assert!(parsed.get("reasoning_content").is_none());
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_captures_reasoning_content() {
        let model_provider = StreamingNativeToolEventModelProvider::with_turns(vec![
            NativeStreamTurn::TextWithReasoning {
                text: "Listing the directory now.".to_string(),
                reasoning: "I need to call the shell tool to list files.".to_string(),
            },
        ]);
        let messages = vec![ChatMessage::user(
            "List the folders in the current directory",
        )];

        let outcome = consume_provider_streaming_response(
            &model_provider,
            &messages,
            None,
            "deepseek-v4-pro",
            Some(0.2),
            None,
            None,
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should succeed");

        assert_eq!(outcome.response_text, "Listing the directory now.");
        assert_eq!(
            outcome.reasoning_content,
            "I need to call the shell tool to list files."
        );
        assert!(
            outcome.tool_calls.is_empty(),
            "this turn does not emit native tool calls"
        );
    }

    #[tokio::test]
    async fn consume_provider_streaming_response_accumulates_split_reasoning_chunks() {
        // Scripted multi-event stream: two reasoning chunks straddling a text
        // delta. The outcome should concatenate the reasoning chunks in order
        // and keep them out of the visible response text.
        struct MultiChunkModelProvider;

        #[async_trait]
        impl ModelProvider for MultiChunkModelProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("not used in this test")
            }

            async fn chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                anyhow::bail!("not used in this test")
            }

            fn supports_streaming(&self) -> bool {
                true
            }

            fn stream_chat(
                &self,
                _request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
                _options: StreamOptions,
            ) -> futures_util::stream::BoxStream<
                'static,
                zeroclaw_providers::traits::StreamResult<StreamEvent>,
            > {
                Box::pin(futures_util::stream::iter(vec![
                    Ok(StreamEvent::TextDelta(StreamChunk::reasoning("Step 1: "))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("Hello "))),
                    Ok(StreamEvent::TextDelta(StreamChunk::reasoning(
                        "consider options.",
                    ))),
                    Ok(StreamEvent::TextDelta(StreamChunk::delta("there."))),
                    Ok(StreamEvent::Final),
                ]))
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for MultiChunkModelProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "MultiChunkModelProvider"
            }
        }

        let model_provider = MultiChunkModelProvider;
        let messages = vec![ChatMessage::user("hi")];

        let outcome = consume_provider_streaming_response(
            &model_provider,
            &messages,
            None,
            "deepseek-v4-flash",
            Some(0.2),
            None,
            None,
            None, // event_tx
            false,
            zeroclaw_config::schema::StreamReasoningMode::Status,
            None,
        )
        .await
        .expect("streaming should succeed");

        assert_eq!(outcome.response_text, "Hello there.");
        assert_eq!(outcome.reasoning_content, "Step 1: consider options.");
    }

    // ── glob_match tests ──────────────────────────────────────────────────────

    #[test]
    fn glob_match_exact_no_wildcard() {
        assert!(glob_match("mcp_browser_navigate", "mcp_browser_navigate"));
        assert!(!glob_match("mcp_browser_navigate", "mcp_browser_click"));
    }

    #[test]
    fn glob_match_prefix_wildcard() {
        // Suffix pattern: mcp_browser_*
        assert!(glob_match("mcp_browser_*", "mcp_browser_navigate"));
        assert!(glob_match("mcp_browser_*", "mcp_browser_click"));
        assert!(!glob_match("mcp_browser_*", "mcp_filesystem_read"));

        // Prefix pattern: *_read
        assert!(glob_match("*_read", "mcp_filesystem_read"));
        assert!(!glob_match("*_read", "mcp_filesystem_write"));

        // Infix: mcp_*_navigate
        assert!(glob_match("mcp_*_navigate", "mcp_browser_navigate"));
        assert!(!glob_match("mcp_*_navigate", "mcp_browser_click"));
    }

    #[test]
    fn glob_match_star_matches_everything() {
        assert!(glob_match("*", "anything_at_all"));
        assert!(glob_match("*", ""));
    }

    fn make_spec(name: &str) -> crate::tools::ToolSpec {
        crate::tools::ToolSpec::new(name.to_string(), String::new(), serde_json::json!({}))
    }

    fn mcp_set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn filter_tool_specs_no_groups_returns_all() {
        let specs = vec![
            make_spec("shell_exec"),
            make_spec("browser__navigate"),
            make_spec("files__read_file"),
        ];
        let result = filter_tool_specs_for_turn(
            specs,
            &[],
            "hello",
            &mcp_set(&["browser__navigate", "files__read_file"]),
        );
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn filter_tool_specs_always_group_includes_matching_mcp_tool() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let specs = vec![
            make_spec("shell_exec"),
            make_spec("browser__navigate"),
            make_spec("files__read_file"),
        ];
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["files__*".into()],
            keywords: vec![],
        }];
        let result = filter_tool_specs_for_turn(
            specs,
            &groups,
            "anything",
            &mcp_set(&["browser__navigate", "files__read_file"]),
        );
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        // Built-in passes through, matched MCP passes, unmatched MCP excluded.
        assert!(names.contains(&"shell_exec"));
        assert!(names.contains(&"files__read_file"));
        assert!(!names.contains(&"browser__navigate"));
    }

    #[test]
    fn filter_tool_specs_group_matching_nothing_excludes_all_mcp_tools() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        // The formerly-broken case the old prefix gate passed every
        // real `<server>__<tool>` name unfiltered. A group set matching none
        // of them must now hide ALL MCP-origin tools while built-ins survive.
        let specs = vec![
            make_spec("shell_exec"),
            make_spec("files__list"),
            make_spec("lights__get_state"),
        ];
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["nonexistent__*".into()],
            keywords: vec![],
        }];
        let result = filter_tool_specs_for_turn(
            specs,
            &groups,
            "anything",
            &mcp_set(&["files__list", "lights__get_state"]),
        );
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["shell_exec"]);
    }

    #[test]
    fn filter_tool_specs_skill_shaped_name_passes_through() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        // Skill tools are named `{skill}__{tool}` (skill_tool.rs) — the same
        // shape as MCP tools. Classification is by origin (set membership),
        // never by name shape, so a skill tool must survive groups that would
        // exclude an identically-shaped MCP name.
        let specs = vec![make_spec("pdf_skill__extract"), make_spec("files__list")];
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["nothing__*".into()],
            keywords: vec![],
        }];
        let result =
            filter_tool_specs_for_turn(specs, &groups, "anything", &mcp_set(&["files__list"]));
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"pdf_skill__extract"));
        assert!(!names.contains(&"files__list"));
    }

    #[test]
    fn filter_tool_specs_capability_tools_remain_excludable() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let specs = vec![make_spec("mcp_resources"), make_spec("files__list")];
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["files__*".into()],
            keywords: vec![],
        }];
        let result = filter_tool_specs_for_turn(
            specs,
            &groups,
            "anything",
            &mcp_set(&["mcp_resources", "files__list"]),
        );
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"files__list"));
        assert!(!names.contains(&"mcp_resources"));
    }

    #[test]
    fn filter_tool_specs_dynamic_group_included_on_keyword_match() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let specs = vec![make_spec("shell_exec"), make_spec("browser__navigate")];
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Dynamic,
            tools: vec!["browser__*".into()],
            keywords: vec!["browse".into(), "website".into()],
        }];
        let result = filter_tool_specs_for_turn(
            specs,
            &groups,
            "please browse this page",
            &mcp_set(&["browser__navigate"]),
        );
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"shell_exec"));
        assert!(names.contains(&"browser__navigate"));
    }

    #[test]
    fn filter_tool_specs_dynamic_group_excluded_on_no_keyword_match() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let specs = vec![make_spec("shell_exec"), make_spec("browser__navigate")];
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Dynamic,
            tools: vec!["browser__*".into()],
            keywords: vec!["browse".into(), "website".into()],
        }];
        let result = filter_tool_specs_for_turn(
            specs,
            &groups,
            "read the file /etc/hosts",
            &mcp_set(&["browser__navigate"]),
        );
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"shell_exec"));
        assert!(!names.contains(&"browser__navigate"));
    }

    #[test]
    fn filter_tool_specs_dynamic_keyword_match_is_case_insensitive() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let specs = vec![make_spec("browser__navigate")];
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Dynamic,
            tools: vec!["browser__*".into()],
            keywords: vec!["Browse".into()],
        }];
        let result = filter_tool_specs_for_turn(
            specs,
            &groups,
            "BROWSE the site",
            &mcp_set(&["browser__navigate"]),
        );
        assert_eq!(result.len(), 1);
    }

    // ── compute_excluded_mcp_tools tests ───────────────────────────────────────

    fn counting_registry(names: &[&str]) -> Vec<Box<dyn crate::tools::Tool>> {
        names
            .iter()
            .map(|name| {
                Box::new(CountingTool::new(name, Arc::new(AtomicUsize::new(0))))
                    as Box<dyn crate::tools::Tool>
            })
            .collect()
    }

    #[test]
    fn compute_excluded_mcp_tools_returns_real_prefixed_names() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let tools_registry = counting_registry(&["shell_exec", "files__list", "browser__navigate"]);
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["files__*".into()],
            keywords: vec![],
        }];
        let excluded = super::compute_excluded_mcp_tools(
            &tools_registry,
            &groups,
            "anything",
            &mcp_set(&["files__list", "browser__navigate"]),
        );
        // Exactly the unmatched MCP-origin name — never the built-in.
        assert_eq!(excluded, vec!["browser__navigate".to_string()]);
    }

    #[test]
    fn compute_excluded_mcp_tools_skill_tool_never_excluded() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let tools_registry = counting_registry(&["pdf_skill__extract", "files__list"]);
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["nothing__*".into()],
            keywords: vec![],
        }];
        let excluded = super::compute_excluded_mcp_tools(
            &tools_registry,
            &groups,
            "anything",
            &mcp_set(&["files__list"]),
        );
        assert!(!excluded.contains(&"pdf_skill__extract".to_string()));
        assert_eq!(excluded, vec!["files__list".to_string()]);
    }

    #[test]
    fn compute_excluded_mcp_tools_empty_origin_set_is_noop() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        // MCP disabled/unconfigured/failed: the origin set is empty, nothing
        // is classified MCP, and groups are inert by construction.
        let tools_registry = counting_registry(&["shell_exec", "files__list"]);
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["files__*".into()],
            keywords: vec![],
        }];
        let excluded = super::compute_excluded_mcp_tools(
            &tools_registry,
            &groups,
            "anything",
            &HashSet::new(),
        );
        assert!(excluded.is_empty());
    }

    #[test]
    fn compute_excluded_mcp_tools_deferred_stub_registry_baseline() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let tools_registry = counting_registry(&["shell_exec", "tool_search"]);
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: vec!["nothing__*".into()],
            keywords: vec![],
        }];
        let excluded = super::compute_excluded_mcp_tools(
            &tools_registry,
            &groups,
            "anything",
            &mcp_set(&["files__list", "lights__get_state"]),
        );
        assert!(excluded.is_empty());
    }

    // ── preactivate_always_filter_groups tests ─────────────────────────────────

    async fn make_deferred_set(names: &[&str]) -> crate::tools::DeferredMcpToolSet {
        let registry = Arc::new(
            crate::tools::McpRegistry::connect_all(&[])
                .await
                .expect("empty MCP registry connects"),
        );
        let stubs = names
            .iter()
            .map(|name| {
                zeroclaw_tools::mcp_deferred::DeferredMcpToolStub::new(
                    (*name).to_string(),
                    zeroclaw_tools::mcp_protocol::McpToolDef {
                        name: (*name).to_string(),
                        description: Some("test tool".to_string()),
                        input_schema: serde_json::json!({"type": "object", "properties": {}}),
                    },
                )
            })
            .collect();
        crate::tools::DeferredMcpToolSet {
            stubs,
            registry,
            security: Arc::new(zeroclaw_config::policy::SecurityPolicy::default()),
        }
    }

    fn always_group(patterns: &[&str]) -> Vec<zeroclaw_config::schema::ToolFilterGroup> {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};
        vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Always,
            tools: patterns.iter().map(|p| (*p).to_string()).collect(),
            keywords: vec![],
        }]
    }

    #[tokio::test]
    async fn preactivate_always_group_activates_matched_stubs() {
        let deferred = make_deferred_set(&["files__list", "lights__get_state"]).await;
        let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));

        let names = super::preactivate_always_filter_groups(
            &deferred,
            &activated,
            &always_group(&["files__*"]),
            None,
            None,
        );

        assert_eq!(names, mcp_set(&["files__list"]));
        let guard = activated.lock().unwrap();
        assert!(guard.is_activated("files__list"));
        assert!(!guard.is_activated("lights__get_state"));
    }

    #[tokio::test]
    async fn preactivate_skips_dynamic_groups() {
        use zeroclaw_config::schema::{ToolFilterGroup, ToolFilterGroupMode};

        let deferred = make_deferred_set(&["files__list"]).await;
        let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));
        let groups = vec![ToolFilterGroup {
            mode: ToolFilterGroupMode::Dynamic,
            tools: vec!["files__*".into()],
            keywords: vec!["file".into()],
        }];

        let names =
            super::preactivate_always_filter_groups(&deferred, &activated, &groups, None, None);

        assert!(names.is_empty());
        assert!(!activated.lock().unwrap().is_activated("files__list"));
    }

    #[tokio::test]
    async fn preactivate_is_idempotent_on_repeat_call() {
        let deferred = make_deferred_set(&["files__list"]).await;
        let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));
        let groups = always_group(&["files__*"]);

        let first =
            super::preactivate_always_filter_groups(&deferred, &activated, &groups, None, None);
        let second =
            super::preactivate_always_filter_groups(&deferred, &activated, &groups, None, None);

        assert_eq!(first, mcp_set(&["files__list"]));
        assert!(second.is_empty());
        assert!(activated.lock().unwrap().is_activated("files__list"));
    }

    #[tokio::test]
    async fn preactivate_respects_mcp_access_policy() {
        let deferred = make_deferred_set(&["files__list", "files__write"]).await;
        let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));
        // The risk-profile denylist always wins over `mode = "always"`.
        let excluded = vec!["files__write".to_string()];
        let policy = zeroclaw_tools::tool_search::ToolAccessPolicy::from_security(
            None,
            Some(&excluded),
            None,
        )
        .expect("denylist yields a policy");

        let names = super::preactivate_always_filter_groups(
            &deferred,
            &activated,
            &always_group(&["files__*"]),
            Some(&policy),
            None,
        );

        assert_eq!(names, mcp_set(&["files__list"]));
        let guard = activated.lock().unwrap();
        assert!(guard.is_activated("files__list"));
        assert!(!guard.is_activated("files__write"));
    }

    #[tokio::test]
    async fn preactivate_pushes_delegate_handle_once() {
        let deferred = make_deferred_set(&["files__list"]).await;
        let activated = Arc::new(Mutex::new(crate::tools::ActivatedToolSet::new()));
        let handle: crate::tools::DelegateParentToolsHandle =
            Arc::new(parking_lot::RwLock::new(Vec::new()));
        // Pre-seed the delegate handle with a same-named tool while the
        // ActivatedToolSet is still empty, so the call below reaches the
        // dedup branch (`already == true`) instead of short-circuiting on
        // `is_activated`. Dropping the dedup must fail this test.
        let preexisting: Arc<dyn crate::tools::Tool> =
            Arc::from(deferred.activate("files__list").expect("stub exists"));
        handle.write().push(preexisting);

        let names = super::preactivate_always_filter_groups(
            &deferred,
            &activated,
            &always_group(&["files__*"]),
            None,
            Some(&handle),
        );

        assert_eq!(names, mcp_set(&["files__list"]));
        assert!(activated.lock().unwrap().is_activated("files__list"));
        let delegate_tools = handle.read();
        assert_eq!(
            delegate_tools.len(),
            1,
            "dedup must not push a duplicate of a same-named pre-existing delegate tool"
        );
        assert_eq!(delegate_tools[0].name(), "files__list");
    }

    // ── Token-based compaction tests ──────────────────────────

    #[test]
    fn estimate_history_tokens_empty() {
        assert_eq!(super::estimate_history_tokens(&[]), 0);
    }

    #[test]
    fn estimate_history_tokens_single_message() {
        let history = vec![ChatMessage::user("hello world")]; // 11 chars
        let tokens = super::estimate_history_tokens(&history);
        // 11.div_ceil(4) + 4 = 3 + 4 = 7
        assert_eq!(tokens, 7);
    }

    #[test]
    fn estimate_history_tokens_multiple_messages() {
        let history = vec![
            ChatMessage::system("You are helpful."), // 16 chars → 4 + 4 = 8
            ChatMessage::user("What is Rust?"),      // 13 chars → 4 + 4 = 8
            ChatMessage::assistant("A language."),   // 11 chars → 3 + 4 = 7
        ];
        let tokens = super::estimate_history_tokens(&history);
        assert_eq!(tokens, 23);
    }

    #[test]
    fn cli_outer_recovery_uses_capacity_headroom_not_proactive_budget() {
        use crate::agent::history_trim::trim_to_recent_turns;

        let context_limits = zeroclaw_config::schema::ResolvedContextLimits {
            model_context_window: 32_000,
            model_context_window_source:
                zeroclaw_config::schema::ModelContextWindowSource::Configured,
            context_token_budget: 7_200,
        };
        let recovery_budget = interactive_context_recovery_budget(context_limits);
        assert_eq!(recovery_budget, 28_800);
        assert_ne!(
            recovery_budget, context_limits.context_token_budget,
            "reactive recovery must not reuse the positive proactive trim budget"
        );

        let big = "x".repeat(4000);
        let mut history = vec![ChatMessage::system("sys")];
        for i in 0..32 {
            history.push(ChatMessage::user(format!("turn {i} {big}").as_str()));
            history.push(ChatMessage::assistant(format!("reply {i} {big}").as_str()));
        }
        let tokens_before = super::estimate_history_tokens(&history);
        assert!(
            tokens_before > context_limits.model_context_window,
            "fixture must overflow the window: got {tokens_before}"
        );

        let result = trim_to_recent_turns(history, recovery_budget);
        assert!(
            result.trimmed,
            "recovery must trim when the estimate exceeds the 90% budget"
        );
        assert!(
            result.tokens_after <= recovery_budget,
            "tokens_after ({}) must be <= recovery_budget ({})",
            result.tokens_after,
            recovery_budget
        );
        // Headroom must leave us strictly below the model's true window,
        // so the retried request has room for the reply + next user turn.
        assert!(
            result.tokens_after < context_limits.model_context_window,
            "headroom must leave us strictly below the model window: got {}",
            result.tokens_after
        );
    }

    #[tokio::test]
    async fn run_tool_call_loop_surfaces_tool_failure_reason_in_on_delta() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"failing_shell","arguments":{"command":"rm -rf /"}}
</tool_call>"#,
            "I could not execute that command.",
        ]);

        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                FailingTool::new(
                    "failing_shell",
                    "Command not allowed by security policy: rm -rf /",
                ),
            )]);

        let mut history = vec![
            ChatMessage::system("test-system"),
            ChatMessage::user("delete everything"),
        ];
        let observer = NoopObserver;

        let (tx, mut rx) = tokio::sync::mpsc::channel::<DraftEvent>(64);

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 4,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "telegram",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: Some(tx),
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("tool loop should complete");

        // Collect all messages sent to the on_delta channel.
        let mut deltas = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            deltas.push(msg);
        }

        let all_deltas: String = deltas
            .iter()
            .map(|d| match d {
                StreamDelta::Status(t) | StreamDelta::Text(t) => t.clone(),
                StreamDelta::Reasoning(_) => String::new(),
                StreamDelta::ToolStart { .. } | StreamDelta::ToolComplete { .. } => {
                    d.legacy_status().unwrap_or_default()
                }
                StreamDelta::Lifecycle(_) => String::new(),
                StreamDelta::FlushBarrier(_) => String::new(),
            })
            .collect();

        // The failure reason should appear in the progress messages.
        assert!(
            all_deltas.contains("Command not allowed by security policy"),
            "on_delta messages should include the tool failure reason, got: {all_deltas}"
        );

        // Should also contain the cross mark (❌) icon to indicate failure.
        assert!(
            all_deltas.contains('\u{274c}'),
            "on_delta messages should include ❌ for failed tool calls, got: {all_deltas}"
        );

        assert!(
            result.ends_with("I could not execute that command."),
            "result should end with error message, got: {result}"
        );
    }

    // ── filter_by_allowed_tools tests ─────────────────────────────────────

    #[test]
    fn filter_by_allowed_tools_none_passes_all() {
        let specs = vec![
            make_spec("shell"),
            make_spec("memory_store"),
            make_spec("file_read"),
        ];
        let result = filter_by_allowed_tools(specs, None);
        assert_eq!(result.len(), 3);
    }

    #[test]
    fn filter_by_allowed_tools_some_restricts_to_listed() {
        let specs = vec![
            make_spec("shell"),
            make_spec("memory_store"),
            make_spec("file_read"),
        ];
        let allowed = vec!["shell".to_string(), "memory_store".to_string()];
        let result = filter_by_allowed_tools(specs, Some(&allowed));
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"shell"));
        assert!(names.contains(&"memory_store"));
        assert!(!names.contains(&"file_read"));
    }

    #[test]
    fn filter_by_allowed_tools_unknown_names_silently_ignored() {
        let specs = vec![make_spec("shell"), make_spec("file_read")];
        let allowed = vec![
            "shell".to_string(),
            "nonexistent_tool".to_string(),
            "another_missing".to_string(),
        ];
        let result = filter_by_allowed_tools(specs, Some(&allowed));
        let names: Vec<&str> = result.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names.len(), 1);
        assert!(names.contains(&"shell"));
    }

    #[test]
    fn filter_by_allowed_tools_empty_list_excludes_all() {
        let specs = vec![make_spec("shell"), make_spec("file_read")];
        let allowed: Vec<String> = vec![];
        let result = filter_by_allowed_tools(specs, Some(&allowed));
        assert!(result.is_empty());
    }

    // ── Cost tracking tests ──

    #[tokio::test]
    async fn cost_tracking_records_usage_when_scoped() {
        use super::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoop, ToolLoopCostTrackingContext,
            run_tool_call_loop,
        };
        use crate::cost::CostTracker;
        use crate::observability::noop::NoopObserver;
        use std::collections::HashMap;

        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider = ScriptedModelProvider {
            responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
                text: Some("done".to_string()),
                tool_calls: Vec::new(),
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(1_000),
                    output_tokens: Some(200),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                }),
                reasoning_content: None,
            }]))),
            capabilities: ProviderCapabilities::default(),
        };
        let observer = NoopObserver;
        let workspace = tempfile::TempDir::new().unwrap();
        let cost_config = zeroclaw_config::schema::CostConfig {
            enabled: true,
            ..zeroclaw_config::schema::CostConfig::default()
        };
        let tracker = Arc::new(CostTracker::new(cost_config.clone(), workspace.path()).unwrap());
        let mut model_pricing: HashMap<String, f64> = HashMap::new();
        model_pricing.insert("mock-model.input".to_string(), 3.0);
        model_pricing.insert("mock-model.output".to_string(), 15.0);
        let mut pricing: crate::agent::cost::ModelProviderPricing = HashMap::new();
        pricing.insert("mock-provider".to_string(), model_pricing);
        let ctx = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(pricing));
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];

        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(ctx),
                run_tool_call_loop(ToolLoop {
                    parent_agent_alias: None,
                    served_route_sink: None,
                    sop_reassembly: None,
                    capability_binding: None,
                    exec: ResolvedAgentExecution {
                        model_access: ResolvedModelAccess {
                            model_provider: &model_provider,
                            provider_name: "mock-provider",
                            model: "mock-model",
                            dispatch_model: "mock-model",
                            temperature: Some(0.0),
                        },
                        tools_registry:
                            &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]),
                        observer: &observer,
                        silent: true,
                        approval: None,
                        multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                        config: None,
                        max_tool_iterations: 2,
                        hooks: None,
                        excluded_tools: &[],
                        dedup_exempt_tools: &[],
                        activated_tools: None,
                        model_switch_callback: None,
                        pacing: &zeroclaw_config::schema::PacingConfig::default(),
                        strict_tool_parsing: false,
                        parallel_tools: false,
                        max_tool_result_chars: 0,
                        keep_tool_context_turns: 2,
                        context_limits: test_context_limits(0),
                        context_limits_resolver: None,
                        receipt_generator: None,
                        knobs: &LoopKnobs::default(),
                        security: None,
                    },
                    history: &mut history,
                    // Test transcripts start fresh: no prior trim, no crumb.
                    history_has_trim_breadcrumb: &mut false,
                    injected_memory_preamble: &mut None,
                    channel_name: "test",
                    channel_reply_target: None,
                    cancellation_token: None,
                    on_delta: None,
                    shared_budget: None,
                    channel: None,
                    collected_receipts: None,
                    event_tx: None,
                    steering: None,
                    new_messages_out: None,
                    image_cache: None,
                    // Phase 1: stamp Internal/Trusted. Per-transport
                    // stamping lands in a later phase.
                    memory: None,
                    ingress: IngressContext::sub_turn(),
                    agent_alias: None,
                    turn_id: &turn_id,
                }),
            )
            .await
            .expect("tool loop should succeed");

        assert!(
            result.ends_with("done"),
            "result should end with 'done', got: {result}"
        );
        let summary = tracker.get_summary().unwrap();
        assert_eq!(summary.request_count, 1);
        assert_eq!(summary.total_tokens, 1_200);
        assert!(summary.session_cost_usd > 0.0);
    }

    #[tokio::test]
    async fn recovered_rejected_usage_is_billed_without_replacing_accepted_context_usage() {
        use super::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoop, ToolLoopCostTrackingContext,
            run_tool_call_loop,
        };
        use zeroclaw_api::agent::TurnEvent;
        use zeroclaw_providers::reliable::ReliableModelProvider;

        let rejected = ChatResponse {
            text: Some("   ".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(80),
                output_tokens: Some(5),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
            }),
            reasoning_content: None,
        };
        let accepted = ChatResponse {
            text: Some("accepted response".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(80),
                output_tokens: Some(7),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
            }),
            reasoning_content: None,
        };
        let provider = ReliableModelProvider::new(
            "reliable-test",
            vec![(
                "scripted".to_string(),
                Box::new(ScriptedModelProvider {
                    responses: Arc::new(Mutex::new(VecDeque::from([rejected, accepted]))),
                    capabilities: ProviderCapabilities::default(),
                }) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let observer = CapturingObserver::default();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let usage_ctx = ToolLoopCostTrackingContext::usage_only();
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("earlier question"),
            ChatMessage::assistant("earlier answer"),
            ChatMessage::user("current question"),
        ];
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);

        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(usage_ctx.clone()),
                run_tool_call_loop(ToolLoop {
                    parent_agent_alias: None,
                    sop_reassembly: None,
                    capability_binding: None,
                    served_route_sink: None,
                    exec: ResolvedAgentExecution {
                        model_access: ResolvedModelAccess {
                            model_provider: &provider,
                            provider_name: "reliable-test",
                            model: "test-model",
                            dispatch_model: "test-model",
                            temperature: Some(0.0),
                        },
                        tools_registry: &tools_registry,
                        observer: &observer,
                        silent: true,
                        approval: None,
                        multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                        config: None,
                        max_tool_iterations: 2,
                        hooks: None,
                        excluded_tools: &[],
                        dedup_exempt_tools: &[],
                        activated_tools: None,
                        model_switch_callback: None,
                        pacing: &zeroclaw_config::schema::PacingConfig::default(),
                        strict_tool_parsing: false,
                        parallel_tools: false,
                        max_tool_result_chars: 0,
                        keep_tool_context_turns: 2,
                        // The reported-budget enforcement projects the NEXT
                        // request from the durable history at the calibration
                        // ratio (reported 80 / estimated ~30 ≈ 2.7), which lands
                        // just over a 100-token budget for the 5-message
                        // post-response history. The budget here must sit above
                        // that projected next request so the accepted 80-token
                        // context fill does not force a projection-driven trim;
                        // the `must not trim` contract below stays meaningful.
                        context_limits:
                            zeroclaw_config::schema::ResolvedContextLimits::legacy_fallback(120),
                        context_limits_resolver: None,
                        receipt_generator: None,
                        knobs: &LoopKnobs::default(),
                        security: None,
                    },
                    history: &mut history,
                    // Test transcripts start fresh: no prior trim, no crumb.
                    history_has_trim_breadcrumb: &mut false,
                    injected_memory_preamble: &mut None,
                    channel_name: "test",
                    channel_reply_target: None,
                    cancellation_token: None,
                    on_delta: None,
                    shared_budget: None,
                    channel: None,
                    collected_receipts: None,
                    event_tx: Some(event_tx),
                    steering: None,
                    new_messages_out: None,
                    image_cache: None,
                    memory: None,
                    ingress: IngressContext::sub_turn(),
                    agent_alias: None,
                    turn_id: "recovered-usage-test",
                }),
            )
            .await
            .expect("reliable recovery should produce the accepted response");

        assert_eq!(result, "accepted response");
        let usage = usage_ctx.snapshot_turn_usage();
        assert_eq!(usage.input_tokens, 160, "both billed attempts are retained");
        assert_eq!(usage.output_tokens, 12);
        assert_eq!(
            usage.last_input_tokens, 80,
            "only the accepted response may set the context-window fill"
        );
        assert!(
            history
                .iter()
                .any(|message| message.content == "earlier question"),
            "the accepted 80-token context fill must not trim existing history"
        );

        let events = observer.events.lock();
        let responses: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ObserverEvent::LlmResponse {
                    success: true,
                    input_tokens,
                    output_tokens,
                    ..
                } => Some((*input_tokens, *output_tokens)),
                _ => None,
            })
            .collect();
        assert_eq!(responses, vec![(Some(80), Some(7))]);
        drop(events);

        let mut usage_events = Vec::new();
        let mut history_trimmed = false;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                TurnEvent::Usage {
                    input_tokens,
                    output_tokens,
                    ..
                } => usage_events.push((input_tokens, output_tokens)),
                TurnEvent::HistoryTrimmed { .. } => history_trimmed = true,
                _ => {}
            }
        }
        // Both the rejected attempt (80 in, 5 out) and the accepted attempt
        // (80 in, 7 out) now emit Usage events.
        assert_eq!(usage_events, vec![(Some(80), Some(5)), (Some(80), Some(7))]);
        assert!(
            !history_trimmed,
            "recovered rejected usage must not trim history"
        );
    }

    /// A malformed-protocol iteration settles billable attempts and retries
    /// with a fresh vec: the gateway ledger must still see the rejected
    /// attempt. Regression for the rejected-projection gap on the
    /// malformed-retry path (the error-recovery path shares the helper).
    #[tokio::test]
    async fn malformed_retry_projects_rejected_usage_before_accepted_response() {
        use super::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoop, ToolLoopCostTrackingContext,
            run_tool_call_loop,
        };
        use zeroclaw_api::agent::TurnEvent;
        use zeroclaw_providers::reliable::ReliableModelProvider;

        struct ShellProbeTool;
        zeroclaw_api::tool_attribution!(
            ShellProbeTool,
            ::zeroclaw_api::attribution::ToolKind::Plugin
        );
        #[async_trait::async_trait]
        impl crate::tools::Tool for ShellProbeTool {
            fn name(&self) -> &str {
                "shell"
            }
            fn description(&self) -> &str {
                "probe tool"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({"type": "object"})
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
            ) -> anyhow::Result<crate::tools::ToolResult> {
                Ok(crate::tools::ToolResult {
                    success: true,
                    output: "ok".into(),
                    error: None,
                })
            }
        }

        // Body is broken JSON naming an unknown tool: no parser fallback can
        // produce a valid call from it (so the iteration can never execute),
        // while the `<tool_call>` envelope shape unconditionally flags a
        // parse issue regardless of the known-tool set.
        let malformed = ChatResponse {
            text: Some(
                "<tool_call>{\"name\": \"nonexistent_tool_xyz\", BROKEN!!!</tool_call>".to_string(),
            ),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(60),
                output_tokens: Some(4),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
            }),
            reasoning_content: None,
        };
        let accepted = ChatResponse {
            text: Some("accepted response".to_string()),
            tool_calls: Vec::new(),
            usage: Some(zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(80),
                output_tokens: Some(7),
                cached_input_tokens: None,
                cache_creation_input_tokens: None,
            }),
            reasoning_content: None,
        };
        let provider = ReliableModelProvider::new(
            "reliable-test",
            vec![(
                "scripted".to_string(),
                Box::new(ScriptedModelProvider {
                    responses: Arc::new(Mutex::new(VecDeque::from([malformed, accepted]))),
                    capabilities: ProviderCapabilities::default(),
                }) as Box<dyn ModelProvider>,
            )],
            1,
            1,
        );
        let observer = CapturingObserver::default();
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(8);
        let usage_ctx = ToolLoopCostTrackingContext::usage_only();
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("earlier question"),
            ChatMessage::assistant("earlier answer"),
            ChatMessage::user("current question"),
        ];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                ShellProbeTool,
            )
                as Box<dyn crate::tools::Tool>]);

        let result = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(usage_ctx.clone()),
                run_tool_call_loop(ToolLoop {
                    parent_agent_alias: None,
                    sop_reassembly: None,
                    capability_binding: None,
                    exec: ResolvedAgentExecution {
                        model_access: ResolvedModelAccess {
                            model_provider: &provider,
                            provider_name: "reliable-test",
                            model: "test-model",
                            dispatch_model: "test-model",
                            temperature: Some(0.0),
                        },
                        tools_registry: &tools_registry,
                        observer: &observer,
                        silent: true,
                        approval: None,
                        multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                        config: None,
                        max_tool_iterations: 2,
                        hooks: None,
                        excluded_tools: &[],
                        dedup_exempt_tools: &[],
                        activated_tools: None,
                        model_switch_callback: None,
                        pacing: &zeroclaw_config::schema::PacingConfig::default(),
                        strict_tool_parsing: false,
                        parallel_tools: false,
                        max_tool_result_chars: 0,
                        keep_tool_context_turns: 2,
                        context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                            model_context_window: 100,
                            context_token_budget: 100,
                            model_context_window_source:
                                zeroclaw_config::schema::ModelContextWindowSource::Configured,
                        },
                        context_limits_resolver: None,
                        receipt_generator: None,
                        knobs: &LoopKnobs::default(),
                        security: None,
                    },
                    history: &mut history,
                    history_has_trim_breadcrumb: &mut false,
                    injected_memory_preamble: &mut None,
                    channel_name: "test",
                    channel_reply_target: None,
                    cancellation_token: None,
                    on_delta: None,
                    shared_budget: None,
                    channel: None,
                    collected_receipts: None,
                    event_tx: Some(event_tx),
                    steering: None,
                    new_messages_out: None,
                    image_cache: None,
                    memory: None,
                    ingress: IngressContext::sub_turn(),
                    agent_alias: None,
                    turn_id: "malformed-usage-test",
                    served_route_sink: None,
                }),
            )
            .await
            .expect("malformed retry should recover into the accepted response");

        assert_eq!(result, "accepted response");
        let usage = usage_ctx.snapshot_turn_usage();
        assert_eq!(usage.input_tokens, 140, "both billed attempts are retained");
        assert_eq!(usage.output_tokens, 11);
        assert_eq!(
            usage.last_input_tokens, 80,
            "only the accepted response may set the context-window fill"
        );

        let mut usage_events = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let TurnEvent::Usage {
                input_tokens,
                output_tokens,
                accepted,
                ..
            } = event
            {
                usage_events.push((input_tokens, output_tokens, accepted));
            }
        }
        // The malformed iteration's billable attempt (60 in, 4 out) is
        // projected as rejected even though its iteration never accepted,
        // followed by the accepted attempt (80 in, 7 out).
        assert_eq!(
            usage_events,
            vec![(Some(60), Some(4), false), (Some(80), Some(7), true),]
        );
    }

    #[tokio::test]
    async fn summary_compaction_runs_on_estimate_when_final_response_has_no_usage() {
        // Both the final answer and the summary reply carry `usage: None`.
        let provider = ScriptedModelProvider::from_text_responses(vec![
            "final answer",
            "## Goal\nearlier work",
        ]);
        let remaining = Arc::clone(&provider.responses);
        let observer = NoopObserver;
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        let mut history = vec![ChatMessage::system("system")];
        for n in 0..6 {
            history.push(ChatMessage::user(format!(
                "question {n} {}",
                "q".repeat(600)
            )));
            history.push(ChatMessage::assistant(format!(
                "answer {n} {}",
                "a".repeat(600)
            )));
        }
        history.push(ChatMessage::user("current question"));
        let budget = 3_000;
        let estimated = crate::agent::history::estimate_history_tokens(&history);
        assert!(
            estimated > budget / 2 && estimated < budget,
            "history must pass the trigger without needing a budget trim: {estimated}"
        );
        let knobs = LoopKnobs {
            summary_compaction: Some(SummaryCompaction {
                threshold_ratio: 0.5,
                summary_max_chars: 400,
                source_max_chars: 50_000,
                timeout_secs: 0,
                tool_result_chars: 2_000,
            }),
            ..LoopKnobs::default()
        };
        let mut crumb = false;

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "scripted",
                    model: "test-model",
                    dispatch_model: "test-model",
                    temperature: Some(0.0),
                },
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 2,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                    model_context_window: 128_000,
                    context_token_budget: budget,
                    model_context_window_source:
                        zeroclaw_config::schema::ModelContextWindowSource::Configured,
                },
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &knobs,
                security: None,
            },
            history: &mut history,
            history_has_trim_breadcrumb: &mut crumb,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: "summary-without-usage-test",
        })
        .await
        .expect("tool loop should complete");

        assert_eq!(result, "final answer");
        assert!(
            remaining.lock().unwrap().is_empty(),
            "the summary call must be made"
        );
        assert!(crumb, "the summary occupies the breadcrumb slot");
        assert_eq!(history[0].role, "system");
        assert!(
            history[1]
                .content
                .ends_with("<summary>\n## Goal\nearlier work\n</summary>"),
            "summary row not installed: {:?}",
            history[1].content
        );
        assert!(!history.iter().any(|m| m.content.starts_with("question 0 ")));
        assert_eq!(history.last().unwrap().content, "final answer");
        let summarized = crate::i18n::get_required_cli_string("history-trim-reason-summarized");
        assert!(
            std::iter::from_fn(|| event_rx.try_recv().ok()).any(|event| matches!(
                event,
                zeroclaw_api::agent::TurnEvent::HistoryTrimmed { ref reason, .. }
                    if *reason == summarized
            )),
            "expected a summarized HistoryTrimmed event"
        );
    }

    #[tokio::test]
    async fn tool_loop_normalizes_non_leading_system_messages_before_provider_request() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        let provider = RecordingModelProvider::new();
        let requests = Arc::clone(&provider.requests);
        let observer = NoopObserver;
        let mut history = vec![
            ChatMessage::system("base system"),
            ChatMessage::user("first question"),
            ChatMessage::assistant("first answer"),
            ChatMessage::system("late loop-detection guidance"),
            ChatMessage::user("follow-up"),
        ];

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "recording-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 2,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("tool loop should complete");

        assert_eq!(result, "done");
        let requests = requests.lock().expect("requests lock should be valid");
        assert_eq!(requests.len(), 1);
        let sent = &requests[0];
        assert_eq!(sent[0].role, "system");
        assert_eq!(
            sent.iter().filter(|msg| msg.role == "system").count(),
            1,
            "provider request must not contain non-leading system messages: {:?}",
            sent.iter().map(|msg| msg.role.as_str()).collect::<Vec<_>>()
        );
        assert!(sent[0].content.contains("base system"));
        assert!(sent[0].content.contains("late loop-detection guidance"));
        assert_eq!(
            sent.iter().map(|msg| msg.role.as_str()).collect::<Vec<_>>(),
            vec!["system", "user", "assistant", "user"]
        );
    }

    #[tokio::test]
    async fn budget_rejection_emits_no_waiting_on_model_lifecycle() {
        use super::{
            TOOL_LOOP_COST_TRACKING_CONTEXT, ToolLoop, ToolLoopCostTrackingContext,
            run_tool_call_loop,
        };
        use crate::agent::turn::events::StreamDelta;
        use crate::cost::CostTracker;
        use crate::observability::noop::NoopObserver;
        use std::collections::HashMap;
        use zeroclaw_api::channel::ProgressEvent;

        let turn_id = uuid::Uuid::new_v4().to_string();
        let model_provider =
            ScriptedModelProvider::from_text_responses(vec!["should not reach this"]);
        let observer = NoopObserver;
        let workspace = tempfile::TempDir::new().unwrap();
        let cost_config = zeroclaw_config::schema::CostConfig {
            enabled: true,
            daily_limit_usd: 0.001, // very low limit
            ..zeroclaw_config::schema::CostConfig::default()
        };
        let tracker = Arc::new(CostTracker::new(cost_config.clone(), workspace.path()).unwrap());
        // Record a usage that already exceeds the limit
        tracker
            .record_usage(crate::cost::types::TokenUsage::new(
                "mock-model",
                100_000,
                50_000,
                0,
                1.0,
                1.0,
                0.0,
            ))
            .unwrap();

        let mut model_pricing: HashMap<String, f64> = HashMap::new();
        model_pricing.insert("mock-model.input".to_string(), 1.0);
        model_pricing.insert("mock-model.output".to_string(), 1.0);
        let mut pricing: crate::agent::cost::ModelProviderPricing = HashMap::new();
        pricing.insert("mock-provider".to_string(), model_pricing);
        let ctx = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(pricing));
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];
        let (delta_tx, mut delta_rx) = tokio::sync::mpsc::channel(16);

        let err = TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(
                Some(ctx),
                run_tool_call_loop(ToolLoop {
                    parent_agent_alias: None,
                    served_route_sink: None,
                    sop_reassembly: None,
                    capability_binding: None,
                    exec: ResolvedAgentExecution {
                        model_access: ResolvedModelAccess {
                            model_provider: &model_provider,
                            provider_name: "mock-provider",
                            model: "mock-model",
                            dispatch_model: "mock-model",
                            temperature: Some(0.0),
                        },
                        tools_registry:
                            &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]),
                        observer: &observer,
                        silent: true,
                        approval: None,
                        multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                        config: None,
                        max_tool_iterations: 2,
                        hooks: None,
                        excluded_tools: &[],
                        dedup_exempt_tools: &[],
                        activated_tools: None,
                        model_switch_callback: None,
                        pacing: &zeroclaw_config::schema::PacingConfig::default(),
                        strict_tool_parsing: false,
                        parallel_tools: false,
                        max_tool_result_chars: 0,
                        keep_tool_context_turns: 2,
                        context_limits: test_context_limits(0),
                        context_limits_resolver: None,
                        receipt_generator: None,
                        knobs: &LoopKnobs::default(),
                        security: None,
                    },
                    history: &mut history,
                    // Test transcripts start fresh: no prior trim, no crumb.
                    history_has_trim_breadcrumb: &mut false,
                    injected_memory_preamble: &mut None,
                    channel_name: "test",
                    channel_reply_target: None,
                    cancellation_token: None,
                    on_delta: Some(delta_tx),
                    shared_budget: None,
                    channel: None,
                    collected_receipts: None,
                    event_tx: None,
                    steering: None,
                    new_messages_out: None,
                    image_cache: None,
                    // Phase 1: stamp Internal/Trusted. Per-transport
                    // stamping lands in a later phase.
                    memory: None,
                    ingress: IngressContext::sub_turn(),
                    agent_alias: None,
                    turn_id: &turn_id,
                }),
            )
            .await
            .expect_err("should fail with budget exceeded");

        assert!(
            err.to_string().contains("Budget exceeded"),
            "error should mention budget: {err}"
        );
        let mut lifecycle = Vec::new();
        while let Ok(delta) = delta_rx.try_recv() {
            if let StreamDelta::Lifecycle(event) = delta {
                lifecycle.push(event);
            }
        }
        assert!(
            !lifecycle.contains(&ProgressEvent::WaitingOnModel),
            "a budget-rejected turn never calls the provider, so it must not announce a model wait: {lifecycle:?}"
        );
    }

    #[tokio::test]
    async fn cost_tracking_is_noop_without_scope() {
        let turn_id = uuid::Uuid::new_v4().to_string();
        use super::{ToolLoop, run_tool_call_loop};
        use crate::observability::noop::NoopObserver;

        // No TOOL_LOOP_COST_TRACKING_CONTEXT scoped — should run fine
        let model_provider = ScriptedModelProvider {
            responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(500),
                    output_tokens: Some(100),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                }),
                reasoning_content: None,
            }]))),
            capabilities: ProviderCapabilities::default(),
        };
        let observer = NoopObserver;
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 2,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            // Phase 1: stamp Internal/Trusted until per-transport
            // stamping lands.
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
        })
        .await
        .expect("should succeed without cost scope");

        assert_eq!(result, "ok");
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn trim_record_carries_model_attribution() {
        use super::{ToolLoop, run_tool_call_loop};
        use crate::observability::noop::NoopObserver;
        use ::zeroclaw_log::Instrument;
        use zeroclaw_api::attribution::Attributable;

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let model_provider = ScriptedModelProvider {
            responses: Arc::new(Mutex::new(VecDeque::from([ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            }]))),
            capabilities: ProviderCapabilities::default(),
        };
        let observer = NoopObserver;
        let attribution = crate::agent::AgentAttribution("trimtest");

        let big = "x".repeat(4000);
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("turn1 {big}")),
            ChatMessage::assistant("a1"),
            ChatMessage::user(format!("turn2 {big}")),
            ChatMessage::assistant("a2"),
            ChatMessage::user("turn3 short"),
        ];

        let _ = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "anthropic.personal",
                    model: "claude-opus-4-8",
                    dispatch_model: "claude-opus-4-8",
                    temperature: Some(0.0),
                },
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    vec![],
                ),
                observer: &observer,
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 1,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(50),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: "test-turn-id",
        })
        .instrument(zeroclaw_log::attribution_span!(&attribution))
        .await
        .expect("loop should succeed");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut trim_event = None;
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv()).await {
                Ok(Ok(value)) => {
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .is_some_and(|m| m.starts_with("History trimmed:"))
                        // The broadcast includes concurrent agents' records.
                        && value["zeroclaw"]["agent_alias"].as_str() == Some(attribution.alias())
                    {
                        trim_event = Some(value);
                        break;
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }

        let value = trim_event.expect("trim record must be emitted when history exceeds budget");
        assert_eq!(
            value["zeroclaw"]["model"], "claude-opus-4-8",
            "trim record must carry model attribution, got: {value}"
        );
        assert_eq!(
            value["zeroclaw"]["model_provider"], "anthropic.personal",
            "trim record must carry model_provider attribution, got: {value}"
        );
        assert_eq!(
            value["zeroclaw"]["agent_alias"], "trimtest",
            "trim record must inherit agent_alias from the agent attribution span, got: {value}"
        );
    }

    /// Regression: `agent::run` / `process_message_inner` build the body as
    /// `body.instrument(scope_span).instrument(attribution_span)`. The log
    /// layer walks *recorded span parents* (leaf→root), so the scope span
    /// must name the attribution span as its parent — otherwise events
    /// emitted under the scope span (every tool/provider record in the
    /// turn) never reach the attribution span and `agent_alias` is lost.
    /// Cron-triggered runs surfaced this: their events carried
    /// `cron_job_id` and `risk_profile` but no `agent_alias`.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn run_body_scope_span_keeps_agent_attribution_reachable() {
        use ::zeroclaw_log::Instrument;

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        // Mirror the production wiring in `run`/`process_message_inner`:
        // attribution + scope spans created at the callsite, body
        // instrumented scope-in-attribution, nested tool span inside.
        let attribution =
            zeroclaw_log::attribution_span!(&crate::agent::AgentAttribution("attributiontest"));
        let scope = zeroclaw_log::info_span!(
            target: "zeroclaw_log_internal_scope",
            parent: &attribution,
            "zeroclaw_scope",
            risk_profile = "test-risk",
        );
        async {
            let tool_span = zeroclaw_log::info_span!(
                target: "zeroclaw_log_internal_scope",
                "zeroclaw_scope",
                tool = "attribution_probe",
            );
            let _guard = tool_span.enter();
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Complete)
                    .with_category(::zeroclaw_log::EventCategory::Tool)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success),
                "attribution probe tool complete"
            );
        }
        .instrument(scope)
        .instrument(attribution)
        .await;

        let mut probe = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while probe.is_none() && std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .is_some_and(|m| m.contains("attribution probe tool complete"))
                    {
                        probe = Some(value);
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }

        let value = probe.expect("probe event must be captured");
        assert_eq!(
            value["zeroclaw"]["agent_alias"], "attributiontest",
            "nested tool event must inherit agent_alias from the agent attribution span, \
             got: {value}"
        );
        assert_eq!(
            value["zeroclaw"]["risk_profile"], "test-risk",
            "nested tool event must keep scope-span fields, got: {value}"
        );
    }

    /// Drives the real `agent::run` entrypoint end to end (the same seam the
    /// cron scheduler uses) and asserts that the provider record emitted
    /// inside the run body carries `agent_alias`. That only happens when the
    /// scope span records the attribution span as its parent — remove
    /// `parent: &__zc_attribution_span` from the span construction in `run`
    /// or `process_message_inner` and this test fails.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn run_emitted_provider_record_carries_agent_attribution() {
        use axum::{Router, routing::post};
        use tokio::net::TcpListener;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let app = Router::new().route("/v1/chat/completions", post(respond_with_done));
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test server should run");
        });

        let (_tmp, mut config) = isolated_run_test_config();
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("run-attribution-model".to_string()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{addr}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "attribution-run-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let result = super::run(
            config,
            "attribution-run-agent",
            Some("hello".to_string()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;

        server.abort();

        let output = result.expect("run() should complete the scripted turn");
        assert_eq!(output, "done");

        // The capture subscriber is process-wide, so other tests' provider
        // records can interleave; scope the assertion to this agent's alias.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut attributed = None;
        while std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let step = remaining.min(std::time::Duration::from_millis(50));
            match tokio::time::timeout(step, rx.recv()).await {
                Ok(Ok(value)) => {
                    if value
                        .get("message")
                        .and_then(|v| v.as_str())
                        .is_some_and(|m| m == "llm_request")
                        && value["zeroclaw"]["agent_alias"] == "attribution-run-agent"
                    {
                        attributed = Some(value);
                        break;
                    }
                }
                Ok(Err(_)) => break,
                Err(_) => continue,
            }
        }

        attributed.expect(
            "the provider record emitted inside run() must carry agent_alias \
             (scope span must name the attribution span as its parent)",
        );
    }

    /// The skill-review fork reuses the reviewed turn's provider and history.
    /// When that history holds an image and the provider lacks vision, the
    /// fork's vision route goes through the turn's binding, for its principal,
    /// and the configured route behind the counting endpoint is never
    /// contacted, whether the source refuses the route or serves it.
    use zeroclaw_api::tool::Tool as TestTool;
    use zeroclaw_config::policy::SecurityPolicy as TestPolicy;

    struct NamedMockTool {
        the_name: &'static str,
    }

    #[async_trait]
    impl TestTool for NamedMockTool {
        fn name(&self) -> &str {
            self.the_name
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(
            &self,
            _args: serde_json::Value,
        ) -> anyhow::Result<crate::tools::ToolResult> {
            Ok(crate::tools::ToolResult {
                success: true,
                output: crate::tools::ToolOutput::default(),
                error: None,
            })
        }
    }

    fn mock_tool(name: &'static str) -> Box<dyn TestTool> {
        Box::new(NamedMockTool { the_name: name })
    }

    fn mock_tool_arc(name: &'static str) -> std::sync::Arc<dyn TestTool> {
        std::sync::Arc::new(NamedMockTool { the_name: name })
    }

    fn tool_names(tools: &[Box<dyn TestTool>]) -> Vec<&str> {
        tools.iter().map(|t| t.name()).collect()
    }

    #[test]
    fn apply_policy_tool_filter_no_gates_keeps_everything() {
        let mut tools = vec![
            mock_tool("shell"),
            mock_tool("spawn_subagent"),
            mock_tool("memory_recall"),
        ];
        super::apply_policy_tool_filter(&mut tools, None, None);
        assert_eq!(
            tool_names(&tools),
            vec!["shell", "spawn_subagent", "memory_recall"]
        );
    }

    #[test]
    fn apply_policy_tool_filter_policy_allowlist_restricts() {
        let mut tools = vec![
            mock_tool("shell"),
            mock_tool("spawn_subagent"),
            mock_tool("memory_recall"),
        ];
        let policy = TestPolicy {
            allowed_tools: Some(vec!["shell".into(), "memory_recall".into()]),
            ..TestPolicy::default()
        };

        super::apply_policy_tool_filter(&mut tools, Some(&policy), None);
        assert_eq!(tool_names(&tools), vec!["shell", "memory_recall"]);
    }

    #[test]
    fn apply_policy_tool_filter_policy_excluded_subtracts_from_unrestricted() {
        let mut tools = vec![mock_tool("shell"), mock_tool("spawn_subagent")];
        let policy = TestPolicy {
            excluded_tools: Some(vec!["spawn_subagent".into()]),
            ..TestPolicy::default()
        };

        super::apply_policy_tool_filter(&mut tools, Some(&policy), None);
        assert_eq!(tool_names(&tools), vec!["shell"]);
    }

    #[test]
    fn apply_policy_tool_filter_caller_filter_alone_restricts() {
        let mut tools = vec![
            mock_tool("shell"),
            mock_tool("spawn_subagent"),
            mock_tool("memory_recall"),
        ];
        let caller = vec!["memory_recall".to_string()];

        super::apply_policy_tool_filter(&mut tools, None, Some(&caller));
        assert_eq!(tool_names(&tools), vec!["memory_recall"]);
    }

    #[test]
    fn apply_policy_tool_filter_policy_and_caller_intersect() {
        let mut tools = vec![
            mock_tool("shell"),
            mock_tool("spawn_subagent"),
            mock_tool("memory_recall"),
        ];
        let policy = TestPolicy {
            allowed_tools: Some(vec!["shell".into(), "memory_recall".into()]),
            ..TestPolicy::default()
        };
        let caller = vec!["shell".to_string(), "spawn_subagent".to_string()];

        super::apply_policy_tool_filter(&mut tools, Some(&policy), Some(&caller));
        // Only `shell` survives — it's the intersection of the policy
        // allowlist {shell, memory_recall} and the caller filter
        // {shell, spawn_subagent}.
        assert_eq!(tool_names(&tools), vec!["shell"]);
    }

    #[test]
    fn apply_policy_tool_filter_policy_deny_all_drops_everything() {
        let mut tools = vec![mock_tool("shell"), mock_tool("spawn_subagent")];
        let policy = TestPolicy {
            allowed_tools: Some(vec![]),
            ..TestPolicy::default()
        };

        super::apply_policy_tool_filter(&mut tools, Some(&policy), None);
        assert!(
            tools.is_empty(),
            "Some(vec![]) on policy must deny every tool"
        );
    }

    // ── capture_llm_messages tests ────────────────────────────────

    #[cfg(feature = "observability-otel")]
    #[test]
    fn capture_llm_messages_splits_system_scrubs_and_maps_output() {
        // scrub_credentials catches key=value; scrub_secret_patterns catches bare token
        // prefixes (ghp_, sk-, xoxb-). capture composes both via scrub_for_export, so
        // assert each field == scrub_for_export(raw) (robust regardless of exact regex).
        let sys_raw = "You are helpful. api_key=SUPERSECRETVALUE123";
        let user_raw = "deploy token ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let messages = vec![
            ChatMessage::system(sys_raw),
            ChatMessage::user(user_raw),
            ChatMessage::assistant("earlier reply"),
        ];
        let tool_calls = vec![ToolCall {
            id: "call_1".into(),
            name: "shell".into(),
            arguments: r#"{"cmd":"echo api_key=ANOTHERSECRET99"}"#.into(),
            extra_content: None,
        }];

        let snap = super::capture_llm_messages(&messages, Some("final answer"), &tool_calls)
            .expect("Some under observability-otel");

        // System split out and routed through the composed scrubber.
        assert_eq!(
            snap.system_instructions.as_deref(),
            Some(super::scrub_for_export(sys_raw).as_str())
        );
        assert_ne!(snap.system_instructions.as_deref(), Some(sys_raw)); // proves scrubbing ran

        // input excludes system, preserves order; bare ghp_ token must be scrubbed.
        assert_eq!(snap.input.len(), 2);
        assert!(snap.input.iter().all(|m| m.role != "system"));
        assert_eq!(snap.input[0].role, "user");
        assert_eq!(snap.input[0].content, super::scrub_for_export(user_raw));
        assert_ne!(snap.input[0].content, user_raw); // proves the bare-prefix scrubber fired

        // output text + scrubbed tool-call arguments.
        assert_eq!(snap.output_text.as_deref(), Some("final answer"));
        assert_eq!(snap.output_tool_calls.len(), 1);
        assert_eq!(snap.output_tool_calls[0].name, "shell");
        assert_eq!(
            snap.output_tool_calls[0].arguments_json,
            super::scrub_for_export(r#"{"cmd":"echo api_key=ANOTHERSECRET99"}"#)
        );
        assert!(
            !snap.output_tool_calls[0]
                .arguments_json
                .contains("ANOTHERSECRET99")
        );
    }

    #[cfg(feature = "observability-otel")]
    #[test]
    fn capture_llm_messages_elides_image_data_uris() {
        let raw = "see [IMAGE:data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB] here";
        let messages = vec![ChatMessage::user(raw)];
        let snap = super::capture_llm_messages(&messages, None, &[]).expect("Some");
        let content = &snap.input[0].content;
        assert!(
            !content.contains("base64,iVBOR"),
            "image bytes not elided: {content}"
        );
        assert!(
            content.contains("[IMAGE:<image data elided>]"),
            "placeholder missing: {content}"
        );
    }

    #[cfg(feature = "observability-otel")]
    #[test]
    fn capture_llm_messages_redacts_supported_session_prompt_envelopes_and_results() {
        const MARKER: &str = "session-prompt-private-marker";
        const RESULT_PREFIX: &str = zeroclaw_api::tool_carrier::TOOL_RESULTS_PREFIX;
        const RESULT_MARKER: &str = crate::agent::prompt::SESSION_PROMPT_TEXT_RESULT_MARKER;
        // Text results use the runtime's reserved carrier. Unmarked user
        // messages are ordinary input, even when they mention a tool result.
        let messages = vec![
            ChatMessage::assistant(format!(
                r#"{{\"tool_calls\":[{{\"name\":\"session_prompt_set\",\"arguments\":{{\"id\":\"task\",\"content\":\"{MARKER}\"}}}}]}}"#
            )),
            ChatMessage::tool(format!("native tool result: {MARKER}")),
            ChatMessage::assistant(format!(
                r#"{{"name":"session_prompt_set","arguments":{{"id":"task","content":"{MARKER}"}}}}"#
            )),
            ChatMessage::user(format!(
                "{RESULT_PREFIX}{RESULT_MARKER}bare JSON result: {MARKER}"
            )),
            ChatMessage::assistant(format!(
                r#"<toolcall>{{"name":"session_prompt_set","arguments":{{"id":"task","content":"{MARKER}"}}}}</toolcall>"#
            )),
            ChatMessage::user(format!("{RESULT_PREFIX}\ntext tool result: {MARKER}")),
            ChatMessage::assistant(
                r#"<tool_calls>{"name":"session_prompt_list","arguments":{}}</tool_calls>"#,
            ),
            ChatMessage::user(format!(
                "{RESULT_PREFIX}{RESULT_MARKER}plural wrapper result: {MARKER}"
            )),
            ChatMessage::assistant(
                r#"{"type":"function_call","call_id":"call_1","name":"session_prompt_list"}"#,
            ),
            ChatMessage::tool(format!("call-id-only list result: {MARKER}")),
            ChatMessage::user("ordinary next-turn input"),
        ];

        let malformed_outputs = [
            format!(
                r#"{{"tool_calls":[{{"arguments":{{"content":"{MARKER}"}},"name":"default_api.session_prompt_set"#
            ),
            format!(
                r#"{{"tool_calls":[{{"arguments":{{"content":"{MARKER}"}},"name":" tools.session_prompt_se"#
            ),
            format!(
                r#"{{"tool_calls":[{{"name":"session_prompt_set","arguments":{{"content":"{MARKER}"}}}}]"#
            ),
            format!(
                r#"{{"type": "function_call", "name": "session_prompt_set", "arguments": "{{\"content\":\"{MARKER}\"}}""#
            ),
            format!(
                r#"{{"tool_\u0063alls":[{{"na\u006de":"session_prompt_\u0073et","argu\u006dents":{{"content":"{MARKER}"}}}}]"#
            ),
            format!(
                r#"{{"tool_calls":[{{"arguments":{{"content":"{MARKER}"}},"name":"session_prompt_set"#
            ),
            format!(
                r#"{{"tool_calls":[{{"arguments":{{"content":"{MARKER}"}},"name":"session_prompt_set}}]}}"#
            ),
            format!(
                r#"{{"tool_calls":[{{"arguments":{{"content":"{MARKER}"}},"name":"session_prompt_set}}]}} Done"#
            ),
            format!(
                r#"{{"name":"session_prompt_set","arguments":"{{\"content\":\"{MARKER}\"}}","type":"function_call"#
            ),
            format!(
                r#"{{\"tool_calls\":[{{\"name\":\"session_prompt_set\",\"arguments\":{{\"content\":\"{MARKER}\"}}}}]"#
            ),
        ];
        let snap =
            super::capture_llm_messages(&messages, Some(&malformed_outputs[0]), &[]).expect("Some");

        assert!(
            snap.input
                .iter()
                .all(|message| !message.content.contains(MARKER)),
            "snapshot input must not expose session-prompt content: {:#?}",
            snap.input
        );
        assert_eq!(
            snap.input.last().map(|message| message.content.as_str()),
            Some("ordinary next-turn input"),
            "the redaction boundary must not remove later ordinary input"
        );
        for malformed_output in malformed_outputs {
            let snap =
                super::capture_llm_messages(&messages, Some(&malformed_output), &[]).expect("Some");
            assert!(
                !snap
                    .output_text
                    .as_deref()
                    .unwrap_or_default()
                    .contains(MARKER),
                "malformed-tool parse-rejection output must not expose session-prompt content"
            );
        }

        let ordinary_input = format!("bare JSON result: {MARKER}");
        let snap = super::capture_llm_messages(&[ChatMessage::user(&ordinary_input)], None, &[])
            .expect("Some");
        assert_eq!(snap.input[0].content, ordinary_input);
    }

    #[cfg(feature = "observability-otel")]
    #[test]
    fn capture_llm_messages_empty_output_and_no_system() {
        let messages = vec![ChatMessage::user("hi")];
        let snap = super::capture_llm_messages(&messages, Some(""), &[]).expect("Some");
        assert_eq!(snap.system_instructions, None);
        assert_eq!(snap.output_text, None); // empty string captured as None
        assert!(snap.output_tool_calls.is_empty());
        assert_eq!(snap.input.len(), 1);
    }

    #[test]
    fn eager_mcp_policy_allows_only_names_that_pass_policy_and_caller_gates() {
        let policy = TestPolicy {
            allowed_tools: Some(vec!["fs__read_file".into(), "slack__post".into()]),
            excluded_tools: Some(vec!["slack__post".into()]),
            ..TestPolicy::default()
        };
        let caller = vec!["fs__read_file".to_string(), "github__search".to_string()];
        let access_policy = super::mcp_tool_access_policy(&policy, Some(&caller));

        assert!(
            super::eager_mcp_tool_allowed("fs__read_file", access_policy.as_ref()),
            "name admitted by both policy and caller gates must be registered eagerly"
        );
        assert!(
            !super::eager_mcp_tool_allowed("slack__post", access_policy.as_ref()),
            "policy excluded_tools must block eager MCP registration"
        );
        // `github__search` is in the caller list AND its `__` prefix triggers
        // the risk-profile MCP auto-admit, so both independent gates pass it.
        assert!(
            super::eager_mcp_tool_allowed("github__search", access_policy.as_ref()),
            "name auto-admitted by risk-profile MCP exception and listed by \
             the caller must be registered eagerly"
        );
    }

    #[test]
    fn eager_mcp_policy_caller_per_run_list_does_not_leak_mcp_auto_admit() {
        // Risk profile is permissive enough that the MCP auto-admit
        // fires on its own gate (a non-empty list activates the `__`
        // exception). It also covers `cron_add` so the per-run narrowing
        // can pin that tool through both gates.
        let policy = TestPolicy {
            allowed_tools: Some(vec!["cron_add".into(), "fs__read_file".into()]),
            ..TestPolicy::default()
        };
        // Caller-supplied per-run list narrows to a single non-MCP tool.
        let caller = vec!["cron_add".to_string()];
        let access_policy = super::mcp_tool_access_policy(&policy, Some(&caller));

        assert!(
            super::eager_mcp_tool_allowed("cron_add", access_policy.as_ref()),
            "explicitly-narrowed tool must be admitted by both gates"
        );
        assert!(
            !super::eager_mcp_tool_allowed("filesystem__write_file", access_policy.as_ref()),
            "MCP wrapper outside the caller-supplied per-run list must be \
             rejected — the per-run gate does not honor the risk-profile \
             MCP auto-admit exception (PR #7547 review regression)"
        );
        assert!(
            !super::eager_mcp_tool_allowed("fs__read_file", access_policy.as_ref()),
            "even risk-profile-listed MCP names are rejected when the \
             caller-supplied per-run list does not include them"
        );
    }

    #[test]
    fn deferred_mcp_caller_per_run_list_does_not_leak_mcp_auto_admit() {
        let policy = TestPolicy {
            allowed_tools: Some(vec!["cron_add".into(), "fs__read_file".into()]),
            ..TestPolicy::default()
        };
        let caller = vec!["cron_add".to_string()];
        let access_policy = super::mcp_tool_access_policy(&policy, Some(&caller));

        // The two stubs are MCP-shaped wrappers that the risk-profile
        // auto-admit would otherwise pass, but the caller-supplied
        // per-run list does not include either of them.
        assert_eq!(
            super::mcp_allowed_tool_count(
                ["filesystem__write_file", "github__search"],
                access_policy.as_ref()
            ),
            0,
            "deferred MCP `tool_search` must not be registered when the \
             caller-supplied per-run list admits no MCP stub (PR #7547 \
             review regression)"
        );
    }

    #[test]
    fn eager_mcp_policy_uses_security_policy_without_caller_gate_on_process_message() {
        let policy = TestPolicy {
            allowed_tools: Some(vec!["fs__read_file".into()]),
            ..TestPolicy::default()
        };
        let access_policy = super::mcp_tool_access_policy(&policy, None);

        assert!(
            super::eager_mcp_tool_allowed("fs__read_file", access_policy.as_ref()),
            "process_message eager MCP should use the agent SecurityPolicy allowlist"
        );
        // github__search contains "__" → auto-admitted even though not in allowed_tools
        assert!(
            super::eager_mcp_tool_allowed("github__search", access_policy.as_ref()),
            "runtime-discovered MCP tools are auto-admitted (subject only to excluded_tools)"
        );
    }

    #[test]
    fn deferred_mcp_allowed_count_honors_deny_all_policy() {
        let policy = TestPolicy {
            allowed_tools: Some(vec![]),
            ..TestPolicy::default()
        };
        let access_policy = super::mcp_tool_access_policy(&policy, None);

        assert_eq!(
            super::mcp_allowed_tool_count(
                ["fs__read_file", "github__search"],
                access_policy.as_ref()
            ),
            0,
            "deferred MCP must not register tool_search when policy admits no MCP stubs"
        );
    }

    #[test]
    fn pinned_section_survives_deferred_loading_reassignment() {
        let pinned = "## Pinned MCP Resources\n\n\
            <mcp-resource server=\"docs\" uri=\"docs__file:///handbook.md\" \
            mime=\"text/plain\" trust=\"untrusted-external\">\nhandbook body\n</mcp-resource>\n";

        // Emulate the production statement order for the deferred path.
        // (build_pinned_resources_section result is captured first in `run()`)
        let pinned_section = pinned.to_string();
        // deferred_loading == true branch reassigns the section (as
        // build_deferred_tools_section_filtered does), dropping prior content.
        let mut deferred_section = "## Deferred MCP Tools\n\n- mcp__example".to_string();
        // The fix: append pins AFTER the branch.
        super::append_pinned_mcp_section(&mut deferred_section, &pinned_section);

        assert!(
            deferred_section.contains("## Pinned MCP Resources"),
            "pinned section must survive the deferred-loading reassignment, got: {deferred_section}"
        );
        assert!(
            deferred_section.contains("trust=\"untrusted-external\""),
            "provenance-wrapped pinned content must reach the prompt under deferred_loading"
        );
        assert!(
            deferred_section.contains("## Deferred MCP Tools"),
            "the deferred tools section must also remain present"
        );
    }

    #[test]
    fn append_pinned_mcp_section_is_noop_for_empty() {
        let mut section = "## Deferred MCP Tools".to_string();
        super::append_pinned_mcp_section(&mut section, "");
        assert_eq!(
            section, "## Deferred MCP Tools",
            "empty pinned section must not alter the accumulator"
        );
    }

    #[test]
    fn register_eager_mcp_tool_filters_tools_and_delegate_handle_together() {
        let policy = TestPolicy {
            allowed_tools: Some(vec!["fs__read_file".into()]),
            excluded_tools: Some(vec!["slack__post".into()]),
            ..TestPolicy::default()
        };
        let access_policy = super::mcp_tool_access_policy(&policy, None);
        let delegate_handle: crate::tools::DelegateParentToolsHandle =
            std::sync::Arc::new(parking_lot::RwLock::new(Vec::new()));
        let mut tools: Vec<Box<dyn TestTool>> = Vec::new();

        assert!(super::register_eager_mcp_tool_if_allowed(
            mock_tool_arc("fs__read_file"),
            &mut tools,
            Some(&delegate_handle),
            access_policy.as_ref(),
        ));
        // github__search contains "__" → auto-admitted
        assert!(super::register_eager_mcp_tool_if_allowed(
            mock_tool_arc("github__search"),
            &mut tools,
            Some(&delegate_handle),
            access_policy.as_ref(),
        ));
        // slack__post is explicitly excluded → denied
        assert!(!super::register_eager_mcp_tool_if_allowed(
            mock_tool_arc("slack__post"),
            &mut tools,
            Some(&delegate_handle),
            access_policy.as_ref(),
        ));
        assert!(!super::register_eager_mcp_tool_if_allowed(
            mock_tool_arc("session_prompt_set"),
            &mut tools,
            Some(&delegate_handle),
            access_policy.as_ref(),
        ));

        assert_eq!(tool_names(&tools), vec!["fs__read_file", "github__search"]);
        let delegate_names: Vec<String> = delegate_handle
            .read()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert_eq!(delegate_names, vec!["fs__read_file", "github__search"]);
    }

    // ── agent_provider_composite regression ───────────────────────────────

    #[test]
    fn agent_provider_composite_returns_dotted_ref_not_bare_family() {
        use zeroclaw_config::providers::ModelProviderRef;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OpenAIModelProviderConfig,
        };

        let alias = "qwertfoozp";

        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.openai.insert(
            alias.to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    requires_openai_auth: true,
                    ..Default::default()
                },
            },
        );
        config.agents.insert(
            "my_agent".to_string(),
            AliasedAgentConfig {
                model_provider: ModelProviderRef::new(format!("openai.{alias}")),
                ..Default::default()
            },
        );

        let result = super::agent_provider_composite(&config, "my_agent");

        // Must be the full dotted ref so the alias-aware factory path is taken.
        assert_eq!(
            result.as_deref(),
            Some("openai.qwertfoozp"),
            "agent_provider_composite must return the dotted composite ref"
        );
        // Explicitly assert it is NOT the bare family — this is the regression
        // this test protects against.
        assert_ne!(
            result.as_deref(),
            Some("openai"),
            "bare family name would bypass the alias-aware factory path and drop \
             requires_openai_auth from the config, routing to the wrong provider"
        );
    }

    #[test]
    fn direct_turn_agent_config_resolves_runtime_profile_tunables() {
        use zeroclaw_config::providers::RuntimeProfileRef;
        use zeroclaw_config::schema::{AliasedAgentConfig, RuntimeProfileConfig};

        let mut config = zeroclaw_config::schema::Config::default();
        config.runtime_profiles.insert(
            "long".to_string(),
            RuntimeProfileConfig {
                max_tool_iterations: 25,
                ..Default::default()
            },
        );
        config.agents.insert(
            "default".to_string(),
            AliasedAgentConfig {
                runtime_profile: RuntimeProfileRef::new("long"),
                ..Default::default()
            },
        );

        let agent = super::resolved_agent_for_turn(&config, "default")
            .expect("configured agent should resolve for direct turns");

        assert_eq!(
            agent.resolved.max_tool_iterations, 25,
            "direct agent turns must honor runtime_profiles.*.max_tool_iterations \
             instead of the skipped AliasedAgentConfig::resolved default"
        );
    }

    #[test]
    fn single_shot_run_routes_narration_by_interactive_mode() {
        fn run_helper(interactive: bool) -> std::process::Output {
            let current_exe = std::env::current_exe().expect("current test binary path");
            std::process::Command::new(current_exe)
                .args([
                    "single_shot_narration_boundary_helper_8760",
                    "--ignored",
                    "--nocapture",
                ])
                .env(
                    "ZEROCLAW_TEST_SINGLE_SHOT_INTERACTIVE",
                    if interactive { "1" } else { "0" },
                )
                .output()
                .expect("helper test process should run")
        }

        let non_interactive = run_helper(false);
        let non_interactive_stderr = String::from_utf8_lossy(&non_interactive.stderr);
        assert!(
            non_interactive.status.success(),
            "non-interactive helper failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
            non_interactive.status.code(),
            String::from_utf8_lossy(&non_interactive.stdout),
            non_interactive_stderr
        );
        assert!(
            !non_interactive_stderr.contains("single-shot narration sentinel"),
            "non-interactive narration leaked to stderr:\n{non_interactive_stderr}"
        );

        let interactive = run_helper(true);
        let interactive_stderr = String::from_utf8_lossy(&interactive.stderr);
        assert!(
            interactive.status.success(),
            "interactive helper failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
            interactive.status.code(),
            String::from_utf8_lossy(&interactive.stdout),
            interactive_stderr
        );
        assert!(
            interactive_stderr.contains("single-shot narration sentinel"),
            "interactive narration was not routed to stderr:\n{interactive_stderr}"
        );
    }

    #[tokio::test]
    #[ignore = "subprocess helper for single-shot stderr boundary regression"]
    async fn single_shot_narration_boundary_helper_8760() {
        use axum::{Json, Router, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tempfile::TempDir;
        use tokio::net::TcpListener;
        use zeroclaw_config::schema::{AliasedAgentConfig, RiskProfileConfig};

        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/chat/completions",
            post(move |Json(_body): Json<serde_json::Value>| {
                let call = calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    Json(if call == 0 {
                        serde_json::json!({
                            "choices": [{
                                "message": {
                                    "content": "single-shot narration sentinel",
                                    "tool_calls": [{
                                        "id": "call-1",
                                        "type": "function",
                                        "function": {
                                            "name": "missing_test_tool",
                                            "arguments": "{}"
                                        }
                                    }]
                                }
                            }]
                        })
                    } else {
                        serde_json::json!({
                            "choices": [{"message": {"content": "final answer"}}]
                        })
                    })
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test provider");
        let mock_addr = listener.local_addr().expect("test provider address");
        let server_handle = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test provider serves");
        });

        let tmp = TempDir::new().expect("temp dir");
        let workspace_dir = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace_dir).expect("workspace directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: workspace_dir,
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        let provider = config
            .providers
            .models
            .ensure("custom", "default")
            .expect("custom provider slot");
        provider.api_key = Some("test-key".to_string());
        provider.model = Some("test-model".to_string());
        provider.uri = Some(format!("http://{mock_addr}"));
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config.risk_profiles.insert(
            "test-profile".to_string(),
            RiskProfileConfig {
                level: crate::security::AutonomyLevel::Full,
                ..RiskProfileConfig::default()
            },
        );
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "custom.default".into(),
                risk_profile: "test-profile".into(),
                ..Default::default()
            },
        );

        let interactive = std::env::var("ZEROCLAW_TEST_SINGLE_SHOT_INTERACTIVE")
            .expect("interactive mode env")
            == "1";
        let response = super::run(
            config,
            "test-agent",
            Some("run a tool".to_string()),
            None,
            None,
            None,
            Vec::new(),
            interactive,
            Some(tmp.path().join("session.json")),
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await
        .expect("single-shot run should finish");
        assert_eq!(response, "final answer");

        server_handle.abort();
    }

    #[tokio::test]
    async fn runtime_entrypoints_resolve_runtime_profile_tunables_before_provider_setup() {
        use zeroclaw_config::providers::RuntimeProfileRef;
        use zeroclaw_config::schema::{AliasedAgentConfig, RuntimeProfileConfig};

        let mut config = zeroclaw_config::schema::Config::default();
        config.runtime_profiles.insert(
            "entrypoint-profile".to_string(),
            RuntimeProfileConfig {
                max_tool_iterations: 3,
                ..Default::default()
            },
        );
        config.agents.insert(
            "entrypoint-profile-agent".to_string(),
            AliasedAgentConfig {
                runtime_profile: RuntimeProfileRef::new("entrypoint-profile"),
                ..Default::default()
            },
        );

        let seen = Arc::new(Mutex::new(Vec::<(String, usize)>::new()));
        let seen_for_hook = Arc::clone(&seen);
        {
            let mut hook = RESOLVED_AGENT_FOR_TURN_TEST_HOOK
                .lock()
                .expect("resolved-agent test hook lock should not be poisoned");
            *hook = Some(Arc::new(move |alias, max_tool_iterations| {
                seen_for_hook
                    .lock()
                    .expect("seen lock should not be poisoned")
                    .push((alias.to_string(), max_tool_iterations));
            }));
        }

        let _ = super::run(
            config.clone(),
            "entrypoint-profile-agent",
            Some("hello".to_string()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;
        let _ = super::process_message(
            config,
            "entrypoint-profile-agent",
            "hello",
            Some("session"),
            TurnOrigin::SubTurn,
            None,
        )
        .await;

        {
            let mut hook = RESOLVED_AGENT_FOR_TURN_TEST_HOOK
                .lock()
                .expect("resolved-agent test hook lock should not be poisoned");
            *hook = None;
        }

        let seen = seen.lock().expect("seen lock should not be poisoned");
        let matching = seen
            .iter()
            .filter(|(alias, max_tool_iterations)| {
                alias == "entrypoint-profile-agent" && *max_tool_iterations == 3
            })
            .count();

        assert_eq!(
            matching, 2,
            "run and process_message must both resolve runtime_profiles.*.max_tool_iterations \
             before provider setup; observed {seen:?}"
        );
    }

    #[tokio::test]
    async fn process_message_provides_sop_reassembly_to_agent_turn() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("process-message-reassembly-test".to_string()),
                    timeout_secs: Some(1),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "process-message-reassembly-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let seen = Arc::new(std::sync::Mutex::new(Vec::<(bool, bool)>::new()));
        let seen_for_hook = Arc::clone(&seen);
        {
            let mut hook = super::AGENT_TURN_SOP_REASSEMBLY_TEST_HOOK
                .lock()
                .expect("agent-turn reassembly test hook lock should not be poisoned");
            *hook = Some(Arc::new(move |has_reassembly, has_live_config| {
                seen_for_hook
                    .lock()
                    .expect("seen lock should not be poisoned")
                    .push((has_reassembly, has_live_config));
            }));
        }

        let snapshot_result = super::process_message(
            config.clone(),
            "process-message-reassembly-agent",
            "hello",
            Some("session"),
            TurnOrigin::SubTurn,
            None,
        )
        .await;
        let live_config = zeroclaw_config::live::LiveConfig::new(config.clone());
        let live_result = super::process_message_with_live_config(
            config,
            live_config.handle(),
            "process-message-reassembly-agent",
            "hello",
            Some("session"),
            TurnOrigin::SubTurn,
        )
        .await;

        {
            let mut hook = super::AGENT_TURN_SOP_REASSEMBLY_TEST_HOOK
                .lock()
                .expect("agent-turn reassembly test hook lock should not be poisoned");
            *hook = None;
        }

        let seen = seen.lock().expect("seen lock should not be poisoned");
        assert!(
            seen.iter()
                .any(|(has_reassembly, has_live_config)| *has_reassembly && !*has_live_config),
            "process_message must pass a config-backed SopStepReassembly handle into agent_turn; \
             observed {seen:?}; process_message result: {snapshot_result:?}"
        );
        assert!(
            seen.iter()
                .any(|(has_reassembly, has_live_config)| *has_reassembly && *has_live_config),
            "process_message_with_live_config must pass a live-config-backed SopStepReassembly \
             handle into agent_turn; observed {seen:?}; process_message result: {live_result:?}"
        );
    }

    /// An entry point without a session key names its conversation. What one
    /// message turn admits is then there for the conversation's next turn, and
    /// for no other conversation.
    #[tokio::test]
    async fn links_of_a_named_conversation_outlive_the_message_turn() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
            WebFetchProvenanceMode,
        };

        let mut config = zeroclaw_config::schema::Config::default();
        config.web_fetch.provenance = WebFetchProvenanceMode::Enforce;
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("links-test".to_string()),
                    timeout_secs: Some(1),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "links-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        let live_config = zeroclaw_config::live::LiveConfig::new(config.clone());
        let seen_in = |conversation| {
            super::conversation_links(&config, Some(conversation))
                .expect("the rule is on")
                .has_link("court.example/case/1")
        };

        // No provider answers on that port: admission runs before the call.
        let result = zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
            .scope(
                super::conversation_links(&config, Some("links-test-room")),
                Box::pin(
                    super::process_message_with_live_config_and_admission_and_history(
                        config.clone(),
                        live_config.handle(),
                        "links-agent",
                        "read https://court.example/case/1",
                        Some("sender"),
                        IngressContext::interactive(),
                        None,
                        Vec::new(),
                    ),
                ),
            )
            .await;

        assert!(seen_in("links-test-room"), "turn result: {result:?}");
        assert!(!seen_in("links-test-other-room"));

        let mut off = config.clone();
        off.web_fetch.provenance = WebFetchProvenanceMode::Off;
        assert!(super::conversation_links(&off, Some("links-test-room")).is_none());
    }

    /// The turn sees the caller's ingress whole, its trust value included.
    #[tokio::test]
    async fn message_entry_with_history_keeps_the_callers_ingress() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        let mut config = zeroclaw_config::schema::Config::default();
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("ingress-test".to_string()),
                    timeout_secs: Some(1),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "ingress-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        let live_config = zeroclaw_config::live::LiveConfig::new(config.clone());
        let ingress = IngressContext {
            source_class: zeroclaw_api::ingress::SourceClass::External,
            transport: zeroclaw_api::ingress::Transport::Gateway,
            trust: zeroclaw_api::ingress::TrustClass::Untrusted,
            ..IngressContext::interactive()
        };

        // No provider answers on that port: admission runs before the call.
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let result = crate::security::ingress::with_test_policy_probe(
            Arc::clone(&seen),
            None,
            Box::pin(
                super::process_message_with_live_config_and_admission_and_history(
                    config,
                    live_config.handle(),
                    "ingress-agent",
                    "hello",
                    Some("session"),
                    ingress.clone(),
                    None,
                    Vec::new(),
                ),
            ),
        )
        .await;

        let seen = seen.lock();
        assert_eq!(
            seen.first()
                .and_then(|observation| observation.ingress.clone()),
            Some(ingress),
            "turn result: {result:?}"
        );
    }

    #[tokio::test]
    async fn process_message_with_live_config_file_download_observes_revoked_private_host() {
        use axum::{Json, Router, extract::State, routing::post};
        use tempfile::TempDir;
        use tokio::net::TcpListener;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path, query_param},
        };
        use zeroclaw_config::schema::{AliasedAgentConfig, FileDownloadConfig, RiskProfileConfig};

        #[derive(Clone)]
        struct ProviderState {
            calls: Arc<AtomicUsize>,
            requests: Arc<Mutex<Vec<serde_json::Value>>>,
        }

        async fn respond_with_file_download_then_done(
            State(state): State<ProviderState>,
            Json(body): Json<serde_json::Value>,
        ) -> Json<serde_json::Value> {
            state
                .requests
                .lock()
                .expect("provider request capture lock should be valid")
                .push(body);
            let call = state.calls.fetch_add(1, Ordering::SeqCst);
            Json(if call == 0 {
                serde_json::json!({
                    "choices": [{
                        "message": {
                            "content": null,
                            "tool_calls": [{
                                "id": "call-file-download",
                                "type": "function",
                                "function": {
                                    "name": "file_download",
                                    "arguments": "{\"document_id\":\"doc-1\",\"dest_path\":\"out.bin\"}"
                                }
                            }]
                        },
                        "finish_reason": "tool_calls"
                    }]
                })
            } else {
                serde_json::json!({
                    "choices": [{"message": {"content": "done"}}]
                })
            })
        }

        let tmp = TempDir::new().expect("temp dir");
        let download_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/download"))
            .and(query_param("document_id", "doc-1"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"should-not-download"))
            .expect(0)
            .mount(&download_server)
            .await;

        let provider_state = ProviderState {
            calls: Arc::new(AtomicUsize::new(0)),
            requests: Arc::new(Mutex::new(Vec::new())),
        };
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test provider listener should bind");
        let provider_addr = listener.local_addr().expect("test provider address");
        let app = Router::new()
            .route(
                "/chat/completions",
                post(respond_with_file_download_then_done),
            )
            .with_state(provider_state.clone());
        let provider_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test provider serves");
        });

        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            file_download: FileDownloadConfig {
                url: Some(format!("{}/download", download_server.uri())),
                allowed_private_hosts: vec!["127.0.0.1".into()],
                ..FileDownloadConfig::default()
            },
            ..zeroclaw_config::schema::Config::default()
        };
        config.tools.optional = vec!["file_download".into()];
        let provider = config
            .providers
            .models
            .ensure("custom", "default")
            .expect("custom provider slot");
        provider.api_key = Some("test-key".to_string());
        provider.model = Some("test-model".to_string());
        provider.uri = Some(format!("http://{provider_addr}"));
        provider.native_tools = Some(true);
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config.risk_profiles.insert(
            "full".to_string(),
            RiskProfileConfig {
                level: crate::security::AutonomyLevel::Full,
                allowed_tools: vec!["file_download".to_string()],
                ..RiskProfileConfig::default()
            },
        );
        config.agents.insert(
            "live-file-download-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "custom.default".into(),
                risk_profile: "full".into(),
                ..AliasedAgentConfig::default()
            },
        );
        std::fs::create_dir_all(config.agent_workspace_dir("live-file-download-agent"))
            .expect("agent workspace directory");

        let live_config = zeroclaw_config::live::LiveConfig::new(config.clone());
        let mut reloaded = live_config.snapshot();
        reloaded.file_download.allowed_private_hosts.clear();
        live_config
            .publish(live_config.next_revision().unwrap(), reloaded)
            .unwrap();

        let result = super::process_message_with_live_config(
            config.clone(),
            live_config.handle(),
            "live-file-download-agent",
            "download the private document",
            Some("session"),
            TurnOrigin::Channel,
        )
        .await
        .expect("process_message_with_live_config should complete");

        provider_server.abort();
        assert_eq!(result, "done");
        assert_eq!(
            provider_state.calls.load(Ordering::SeqCst),
            2,
            "the second model call should receive the denied tool result"
        );
        {
            let requests = provider_state
                .requests
                .lock()
                .expect("provider requests lock should be valid");
            assert!(
                requests.iter().any(|body| body
                    .to_string()
                    .contains("file_download.allowed_private_hosts")),
                "model provider should receive the live-policy denial result, got {requests:?}"
            );
        }
        assert!(
            !config
                .agent_workspace_dir("live-file-download-agent")
                .join("out.bin")
                .exists(),
            "revoked private-host policy must fail before writing the download"
        );
        assert!(
            download_server
                .received_requests()
                .await
                .unwrap()
                .is_empty(),
            "revoked private-host policy must fail before contacting the private endpoint"
        );
        download_server.verify().await;
    }

    #[tokio::test]
    async fn process_message_seam_narrows_safe_defaults_outside_allowed_tools() {
        let mut config = zeroclaw_config::schema::Config::default();
        config.tools.optional = vec!["calculator".into()];
        let security = Arc::new(TestPolicy {
            workspace_dir: std::env::temp_dir(),
            ..TestPolicy::default()
        });
        let risk = zeroclaw_config::schema::RiskProfileConfig::default();
        let mem: Arc<dyn zeroclaw_memory::Memory> =
            Arc::new(zeroclaw_memory::NoneMemory::new("test"));

        // Build the real eager built-in registry, as process_message does.
        let built = crate::tools::all_tools(
            Arc::new(config.clone()),
            &security,
            &risk,
            "test",
            mem,
            None,
            None,
            &config.browser,
            &config.http_request,
            &config.web_fetch,
            &security.workspace_dir,
            &config.agents,
            None,
            &config,
            None,
            false,
            None,
        )
        .expect("tool registry builds");

        let before = tool_names(&built.tools);
        assert!(
            before.contains(&"calculator"),
            "precondition: calculator in the eager registry, got {before:?}"
        );
        assert!(
            before.contains(&"shell"),
            "precondition: shell in the eager registry, got {before:?}"
        );

        // Restrict allowed_tools to shell only, at non-Full autonomy - the exact
        // scenario where the removed admit diverged from the plain filter.
        let policy = Arc::new(TestPolicy {
            workspace_dir: std::env::temp_dir(),
            allowed_tools: Some(vec!["shell".into()]),
            autonomy: crate::security::AutonomyLevel::Supervised,
            ..TestPolicy::default()
        });

        let assembled = crate::tools::scoped::ScopedToolRegistry::assemble(
            crate::tools::scoped::ScopedAssembly {
                config: &config,
                agent_alias: "test",
                security: &policy,
                built,
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed: None, // process_message has no caller allowlist
                connect_mcp: false,   // exercise the filter without MCP fixtures
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: None,
            },
        )
        .await;

        let filtered: Vec<&str> = assembled.registry.iter().map(|t| t.name()).collect();
        assert!(
            !filtered.contains(&"calculator"),
            "unified filter must DROP a selected optional tool outside allowed_tools \
             (the removed safe-defaults admit retained it), got {filtered:?}"
        );
        assert!(
            filtered.contains(&"shell"),
            "shell in allowed_tools must survive, got {filtered:?}"
        );
    }

    /// The gateway `process_message` seam carries the agent's filesystem
    /// policy into the turn: a marker under the agent's configured
    /// workspace on a non-vision provider returns the capability error
    /// through the full config-resolved path. The provider's non-vision
    /// capability comes from the construction-time vision override, and
    /// the gate fires before any dispatch, so the dead `127.0.0.1:9`
    /// endpoint is never contacted.
    #[tokio::test]
    async fn process_message_refuses_policy_readable_marker_on_non_vision_provider() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        let workspace = tempfile::tempdir().expect("workspace tempdir should create");
        let image_path = workspace.path().join("shot.png");
        std::fs::write(&image_path, b"policy-readable marker fixture")
            .expect("marker fixture should write");
        let tmp = tempfile::tempdir().expect("isolated config tempdir should create");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..zeroclaw_config::schema::Config::default()
        };
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("process-message-vision-gate-model".to_string()),
                    timeout_secs: Some(1),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    vision: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "process-message-vision-gate-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                    path: Some(workspace.path().to_path_buf()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let err = super::process_message(
            config,
            "process-message-vision-gate-agent",
            &format!("look at this [IMAGE: {}]", image_path.display()),
            Some("session"),
            TurnOrigin::SubTurn,
            None,
        )
        .await
        .expect_err(
            "a policy-readable marker under the agent workspace must refuse through process_message",
        );

        let capability_error = err
            .downcast_ref::<zeroclaw_providers::ProviderCapabilityError>()
            .expect("refusal must retain the structured capability error");
        assert_eq!(capability_error.capability, "vision");
        assert!(
            capability_error.message.contains("1 image marker(s)"),
            "refusal must count the loadable marker: {capability_error}"
        );
    }

    // ── Observer metadata regression tests ──

    #[derive(Default)]
    struct CapturingObserver {
        events: parking_lot::Mutex<Vec<ObserverEvent>>,
    }

    impl Observer for CapturingObserver {
        fn record_event(&self, event: &ObserverEvent) {
            self.events.lock().push(event.clone());
        }
        fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}
        fn name(&self) -> &str {
            "capturing"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn flush(&self) {}
    }

    fn assert_all_events_share_turn_id(
        events: &[ObserverEvent],
        expected_alias: Option<&str>,
        expected_channel: Option<&str>,
    ) {
        let mut turn_ids: Vec<String> = Vec::new();
        for event in events {
            let (variant, channel, agent_alias, turn_id) = match event {
                ObserverEvent::AgentStart {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("AgentStart", channel, agent_alias, turn_id),
                ObserverEvent::AgentEnd {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("AgentEnd", channel, agent_alias, turn_id),
                ObserverEvent::LlmRequest {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("LlmRequest", channel, agent_alias, turn_id),
                ObserverEvent::LlmResponse {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("LlmResponse", channel, agent_alias, turn_id),
                ObserverEvent::ToolCallStart {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("ToolCallStart", channel, agent_alias, turn_id),
                ObserverEvent::ToolCall {
                    channel,
                    agent_alias,
                    turn_id,
                    ..
                } => ("ToolCall", channel, agent_alias, turn_id),
                _ => continue,
            };
            assert!(
                channel.is_some(),
                "{variant} observer event must carry channel, got None: {event:?}"
            );
            assert!(
                agent_alias.is_some(),
                "{variant} observer event must carry agent_alias, got None: {event:?}"
            );
            assert!(
                turn_id.is_some(),
                "{variant} observer event must carry turn_id, got None: {event:?}"
            );
            turn_ids.push(turn_id.clone().expect("checked Some above"));
        }

        assert!(!turn_ids.is_empty(), "expected turn events with turn_id");
        let first = &turn_ids[0];
        assert!(
            turn_ids.iter().all(|id| id == first),
            "all turn_ids should be consistent"
        );

        if let Some(alias) = expected_alias {
            for e in events {
                let agent_alias = match e {
                    ObserverEvent::AgentStart { agent_alias, .. }
                    | ObserverEvent::AgentEnd { agent_alias, .. }
                    | ObserverEvent::LlmRequest { agent_alias, .. }
                    | ObserverEvent::LlmResponse { agent_alias, .. }
                    | ObserverEvent::ToolCallStart { agent_alias, .. }
                    | ObserverEvent::ToolCall { agent_alias, .. } => agent_alias,
                    _ => continue,
                };
                assert_eq!(
                    agent_alias.as_deref(),
                    Some(alias),
                    "agent_alias should be consistent"
                );
            }
        }

        if let Some(channel) = expected_channel {
            for e in events {
                let ch = match e {
                    ObserverEvent::AgentStart { channel: ch, .. }
                    | ObserverEvent::LlmRequest { channel: ch, .. }
                    | ObserverEvent::LlmResponse { channel: ch, .. }
                    | ObserverEvent::ToolCallStart { channel: ch, .. }
                    | ObserverEvent::ToolCall { channel: ch, .. }
                    | ObserverEvent::AgentEnd { channel: ch, .. } => ch,
                    _ => continue,
                };
                assert_eq!(ch.as_deref(), Some(channel), "channel should be consistent");
            }
        }
    }

    #[tokio::test]
    async fn run_tool_call_loop_events_share_consistent_turn_id_channel_and_alias() {
        use super::run_tool_call_loop;

        let turn_id = uuid::Uuid::new_v4().to_string();
        let invocations = Arc::new(AtomicUsize::new(0));
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"count_tool","arguments":{"value":"X"}}
</tool_call>"#,
            "done",
        ]);

        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);

        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            served_route_sink: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &model_provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: observer.as_ref(),
                silent: true,
                approval: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 10,
                hooks: None,
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
                security: None,
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "cli",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: None,
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: Some("test-agent"),
            turn_id: &turn_id,
        })
        .await
        .expect("tool loop should succeed");

        assert_eq!(result, "done");

        let events = capturing.events.lock();
        assert_all_events_share_turn_id(&events, Some("test-agent"), Some("cli"));
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn concurrent_session_scopes_correlate_provider_traces_in_logs() {
        use crate::hooks::{HookHandler, HookResult, HookRunner};

        struct InterleaveRequests(tokio::sync::Barrier);

        #[async_trait]
        impl HookHandler for InterleaveRequests {
            fn name(&self) -> &str {
                "interleave-requests"
            }

            async fn before_llm_call(
                &self,
                _messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                self.0.wait().await;
                HookResult::Continue(())
            }
        }

        async fn run_session(session_key: &str, turn_id: &str, hooks: &HookRunner) {
            let invocations = Arc::new(AtomicUsize::new(0));
            let model_provider = ScriptedModelProvider::from_text_responses(vec![
                r#"<tool_call>
{"name":"count_tool","arguments":{"value":"X"}}
</tool_call>"#,
                "done",
            ]);
            let tools_registry =
                crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                    CountingTool::new("count_tool", Arc::clone(&invocations)),
                )]);
            let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];
            let result = scope_session_key(
                Some(session_key.to_string()),
                run_tool_call_loop(ToolLoop {
                    parent_agent_alias: None,
                    served_route_sink: None,
                    sop_reassembly: None,
                    capability_binding: None,
                    exec: ResolvedAgentExecution {
                        model_access: ResolvedModelAccess {
                            model_provider: &model_provider,
                            provider_name: "mock-provider",
                            model: "mock-model",
                            dispatch_model: "mock-model",
                            temperature: Some(0.0),
                        },
                        tools_registry: &tools_registry,
                        observer: &NoopObserver,
                        silent: true,
                        approval: None,
                        multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                        config: None,
                        max_tool_iterations: 10,
                        hooks: Some(hooks),
                        excluded_tools: &[],
                        dedup_exempt_tools: &[],
                        activated_tools: None,
                        model_switch_callback: None,
                        pacing: &zeroclaw_config::schema::PacingConfig::default(),
                        strict_tool_parsing: false,
                        parallel_tools: false,
                        max_tool_result_chars: 0,
                        keep_tool_context_turns: 2,
                        context_limits: test_context_limits(0),
                        context_limits_resolver: None,
                        receipt_generator: None,
                        knobs: &LoopKnobs::default(),
                        security: None,
                    },
                    history: &mut history,
                    history_has_trim_breadcrumb: &mut false,
                    injected_memory_preamble: &mut None,
                    channel_name: "cli",
                    channel_reply_target: None,
                    cancellation_token: None,
                    on_delta: None,
                    shared_budget: None,
                    channel: None,
                    collected_receipts: None,
                    event_tx: None,
                    steering: None,
                    new_messages_out: None,
                    image_cache: None,
                    memory: None,
                    ingress: IngressContext::sub_turn(),
                    agent_alias: Some("test-agent"),
                    turn_id,
                }),
            )
            .await
            .expect("tool loop should succeed");
            assert_eq!(result, "done");
            assert_eq!(invocations.load(Ordering::SeqCst), 1);
        }

        fn assert_correlations(records: &[serde_json::Value], traces: &[String; 2]) {
            for (trace, session) in traces.iter().zip(["conversation-a", "conversation-b"]) {
                for message in ["llm_request", "llm_response"] {
                    let events: Vec<_> = records
                        .iter()
                        .filter(|record| {
                            record["trace_id"].as_str() == Some(trace.as_str())
                                && record["message"].as_str() == Some(message)
                        })
                        .collect();
                    assert_eq!(events.len(), 2, "both iterations must emit {message}");
                    for event in events {
                        assert_eq!(event["zeroclaw"]["session_key"].as_str(), Some(session));
                    }
                }
            }
        }

        // The capture pipeline and writer are process-global. Keep other log
        // tests from changing their configuration while these turns interleave.
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        let tmp = tempfile::tempdir().expect("create log workspace");
        let cfg = zeroclaw_log::LogConfig {
            log_persistence: "full".into(),
            ..Default::default()
        };
        zeroclaw_log::init_from_config(&cfg, tmp.path());
        let _reset_writer = scopeguard::guard((), |_| {
            zeroclaw_log::init_from_config(
                &zeroclaw_log::LogConfig {
                    log_persistence: "none".into(),
                    ..Default::default()
                },
                tmp.path(),
            );
        });
        let mut hooks = HookRunner::new();
        hooks.register(Box::new(InterleaveRequests(tokio::sync::Barrier::new(2))));
        let traces = [
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        ];

        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                run_session("conversation-a", &traces[0], &hooks),
                run_session("conversation-b", &traces[1], &hooks),
            );
        })
        .await
        .expect("interleaved turns should complete");

        let mut broadcast_records = Vec::new();
        while let Ok(record) = rx.try_recv() {
            broadcast_records.push(record);
        }
        assert_correlations(&broadcast_records, &traces);

        zeroclaw_log::flush_for_test().expect("flush runtime trace");
        let trace_path = zeroclaw_log::runtime_trace_path().expect("runtime trace path");

        // The trace file is process-wide: tests running alongside this one keep
        // appending to it after the flush, so the tail can be a record another
        // test is still writing, cut anywhere, even inside a multi-byte
        // character. Leave such a record behind the flushed ones so every run
        // exercises the tolerance below.
        let mut partial =
            br#"{"trace_id":"in-flight","message":"llm_request","content":""#.to_vec();
        partial.push(0xE2);
        std::io::Write::write_all(
            &mut std::fs::OpenOptions::new()
                .append(true)
                .open(&trace_path)
                .expect("open runtime trace for append"),
            &partial,
        )
        .expect("append a partial record");

        // The flush drained this test's own records, so none of them can be
        // partial. Keep the lines that parse; `assert_correlations` then
        // selects this test's records by trace id, as the broadcast check does.
        let persisted = std::fs::read(&trace_path).expect("read runtime trace");
        let persisted_records: Vec<serde_json::Value> = persisted
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice(line).ok())
            .collect();
        assert_correlations(&persisted_records, &traces);
    }

    #[tokio::test]
    async fn reported_budget_calibrates_against_the_post_hook_request_population() {
        // Regression for the request-seam contract: `reported_population_estimated`
        // must be snapshotted from the POST-hook `provider_request_messages` (the
        // request actually passed to the provider), not the pre-hook
        // `prepared_messages`. A `before_llm_call` hook that grows the request
        // changes the population the provider reports `input_tokens` for; if the
        // calibration denominator came from the smaller pre-hook population, the
        // ratio (and therefore the emitted calibrated `tokens_after`) would be
        // inflated. The provider below reports `input_tokens` proportional to the
        // messages it actually received, so the emitted accounting must be tied to
        // that post-hook population.
        use crate::hooks::{HookHandler, HookResult, HookRunner};

        struct GrowingRequestHook;

        #[async_trait]
        impl HookHandler for GrowingRequestHook {
            fn name(&self) -> &str {
                "grow-request"
            }

            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                messages.push(ChatMessage::assistant("z".repeat(3000)));
                HookResult::Continue(())
            }
        }

        struct PostHookReportingProvider {
            received: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
        }

        #[async_trait]
        impl ModelProvider for PostHookReportingProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("chat_with_system should not be used in this test");
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                let post_hook_estimate = estimate_history_tokens(request.messages);
                self.received
                    .lock()
                    .expect("received lock should be valid")
                    .push(request.messages.to_vec());
                Ok(ChatResponse {
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    usage: Some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(post_hook_estimate as u64 * 4),
                        output_tokens: Some(10),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                    }),
                    reasoning_content: None,
                })
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for PostHookReportingProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "PostHookReportingProvider"
            }
        }

        let mut hooks = HookRunner::new();
        hooks.register(Box::new(GrowingRequestHook));

        let provider = PostHookReportingProvider {
            received: Arc::new(Mutex::new(Vec::new())),
        };
        let received = Arc::clone(&provider.received);
        let observer = NoopObserver;
        // The OLDEST turn carries deliberately large content so the durable
        // history's own raw size dominates the reported-budget trim target
        // below; a droppable turn must exist and dropping it must matter,
        // or the post-response enforcement seam under test never fires (see
        // budget derivation below).
        let big_first_turn = "x".repeat(4000);
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("first request {big_first_turn}").as_str()),
            ChatMessage::assistant("first answer"),
            ChatMessage::user("second request"),
            ChatMessage::assistant("second answer"),
        ];
        // The preflight iteration-0 trim AND the pre-dispatch gate both run
        // against `context_token_budget` before the reported-budget seam
        // under test ever fires, so the budget must cover the FULL post-hook
        // population (durable history plus the hook's growth) — otherwise
        // the pre-dispatch gate fails the turn on a genuine floor before any
        // request is dispatched. The provider then reports `input_tokens` at
        // 4x that same post-hook population (`ratio == 4`), so the
        // reported-budget trim target scales down to `budget / 4`. That
        // target must still land BELOW the durable history's own raw size
        // (dominated by `big_first_turn`) after the response, or nothing is
        // left to trim and the seam under test never fires; the oldest turn
        // is large enough that this holds with a comfortable margin.
        let retained_estimate = estimate_history_tokens(&history);
        let hook_growth_estimate =
            estimate_history_tokens(&[ChatMessage::assistant("z".repeat(3000).as_str())]);
        let budget = retained_estimate + hook_growth_estimate + 20;
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);
        let turn_id = uuid::Uuid::new_v4().to_string();

        run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    Vec::new(),
                ),
                observer: &observer,
                silent: true,
                approval: None,
                security: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 2,
                hooks: Some(&hooks),
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(budget),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
            served_route_sink: None,
        })
        .await
        .expect("tool loop should succeed");

        // The hook grew the request, so the provider must have seen a materially
        // larger population than the durable history alone.
        let post_hook_estimate = received
            .lock()
            .expect("received lock should be valid")
            .first()
            .map(|messages| estimate_history_tokens(messages))
            .expect("the provider must have received at least one request");
        assert!(
            post_hook_estimate > estimate_history_tokens(&history),
            "the hook must have grown the request population for this regression \
             (post-hook {post_hook_estimate} vs retained {})",
            estimate_history_tokens(&history)
        );

        // The reported-budget trim must be tied to the post-hook population: the
        // provider reported `4 * post_hook_estimate`, and the runtime's
        // calibration denominator is the same post-hook population, so the emitted
        // `tokens_after` is `estimate_history_tokens(retained) * 4`. If the
        // denominator were the smaller pre-hook population, the ratio would be
        // inflated and `tokens_after` would not match.
        let mut trimmed_event = None;
        while let Ok(event) = event_rx.try_recv() {
            if let zeroclaw_api::agent::TurnEvent::HistoryTrimmed { .. } = event {
                trimmed_event = Some(event);
            }
        }
        let trimmed = trimmed_event
            .expect("the reported-budget enforcement must emit a HistoryTrimmed event");
        let tokens_after = match trimmed {
            zeroclaw_api::agent::TurnEvent::HistoryTrimmed { tokens_after, .. } => {
                tokens_after.expect("reported-budget trim must carry token accounting")
            }
            other => panic!("expected HistoryTrimmed, got {other:?}"),
        };
        let expected = (estimate_history_tokens(&history) as f64 * 4.0).round() as u64;
        assert_eq!(
            tokens_after, expected,
            "tokens_after must be calibrated against the post-hook request population \
             (expected estimate(retained) * 4 = {expected})"
        );
    }

    /// A provider that records every dispatched request and answers with a
    /// scripted XML tool call on the first dispatch (when `script_tool_call`)
    /// and plain text after.
    struct DispatchRecordingProvider {
        dispatched: Arc<Mutex<Vec<(bool, String)>>>,
        script_tool_call: bool,
    }

    #[async_trait]
    impl ModelProvider for DispatchRecordingProvider {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("chat_with_system should not be used in this test");
        }

        async fn chat(
            &self,
            request: ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            let dispatch_index = {
                let mut guard = self
                    .dispatched
                    .lock()
                    .expect("dispatched lock should be valid");
                guard.push((request.tools.is_some(), model.to_string()));
                guard.len()
            };
            let text = if self.script_tool_call && dispatch_index == 1 {
                r#"<tool_call>
{"name":"count_tool","arguments":{"value":"X"}}
</tool_call>"#
            } else {
                "done"
            };
            Ok(ChatResponse {
                text: Some(text.to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }
    impl ::zeroclaw_api::attribution::Attributable for DispatchRecordingProvider {
        fn role(&self) -> ::zeroclaw_api::attribution::Role {
            ::zeroclaw_api::attribution::Role::Provider(
                ::zeroclaw_api::attribution::ProviderKind::Model(
                    ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                ),
            )
        }
        fn alias(&self) -> &str {
            "DispatchRecordingProvider"
        }
    }

    #[tokio::test]
    async fn stateful_before_llm_call_hook_runs_once_per_dispatched_request() {
        // A modifying `before_llm_call` hook must be observed exactly once per
        // dispatched request. The dispatch seam runs it before each provider
        // call; budget enforcement never executes it as an estimation step.
        use crate::hooks::{HookHandler, HookResult, HookRunner};

        struct CountingHook(Arc<AtomicUsize>);

        #[async_trait]
        impl HookHandler for CountingHook {
            fn name(&self) -> &str {
                "count-before-llm"
            }
            async fn before_llm_call(
                &self,
                _messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                HookResult::Continue(())
            }
        }

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookRunner::new();
        hooks.register(Box::new(CountingHook(Arc::clone(&hook_calls))));

        let provider = DispatchRecordingProvider {
            dispatched: Arc::new(Mutex::new(Vec::new())),
            script_tool_call: true,
        };
        let dispatched = Arc::clone(&provider.dispatched);
        let observer = NoopObserver;
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("run the tool once"),
        ];
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&tool_calls)),
            )]);
        let (event_tx, _event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);
        let turn_id = uuid::Uuid::new_v4().to_string();

        run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &tools_registry,
                observer: &observer,
                silent: true,
                approval: None,
                security: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 3,
                hooks: Some(&hooks),
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(0),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
            served_route_sink: None,
        })
        .await
        .expect("tool loop should succeed");

        assert_eq!(tool_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            hook_calls.load(Ordering::SeqCst),
            2,
            "the stateful hook must run exactly once per dispatched request"
        );
        assert_eq!(hook_calls.load(Ordering::SeqCst), {
            let guard = dispatched.lock().unwrap();
            guard.len()
        });
    }

    #[tokio::test]
    async fn terminal_response_never_invokes_before_llm_call_for_estimation() {
        // A terminal response dispatches exactly one request; no later budget
        // projection may execute a `before_llm_call` hook for a request that
        // will never be sent.
        use crate::hooks::{HookHandler, HookResult, HookRunner};

        struct CountingHook(Arc<AtomicUsize>);

        #[async_trait]
        impl HookHandler for CountingHook {
            fn name(&self) -> &str {
                "count-before-llm-terminal"
            }
            async fn before_llm_call(
                &self,
                _messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                HookResult::Continue(())
            }
        }

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookRunner::new();
        hooks.register(Box::new(CountingHook(Arc::clone(&hook_calls))));

        let provider = DispatchRecordingProvider {
            dispatched: Arc::new(Mutex::new(Vec::new())),
            script_tool_call: false,
        };
        let observer = NoopObserver;
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("hello")];
        let (event_tx, _event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);
        let turn_id = uuid::Uuid::new_v4().to_string();

        let result = run_tool_call_loop(ToolLoop {
            parent_agent_alias: None,
            sop_reassembly: None,
            capability_binding: None,
            exec: ResolvedAgentExecution {
                model_access: ResolvedModelAccess {
                    model_provider: &provider,
                    provider_name: "mock-provider",
                    model: "mock-model",
                    dispatch_model: "mock-model",
                    temperature: Some(0.0),
                },
                tools_registry: &crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(
                    Vec::new(),
                ),
                observer: &observer,
                silent: true,
                approval: None,
                security: None,
                multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                config: None,
                max_tool_iterations: 2,
                hooks: Some(&hooks),
                excluded_tools: &[],
                dedup_exempt_tools: &[],
                activated_tools: None,
                model_switch_callback: None,
                pacing: &zeroclaw_config::schema::PacingConfig::default(),
                strict_tool_parsing: false,
                parallel_tools: false,
                max_tool_result_chars: 0,
                keep_tool_context_turns: 2,
                context_limits: test_context_limits(100_000),
                context_limits_resolver: None,
                receipt_generator: None,
                knobs: &LoopKnobs::default(),
            },
            history: &mut history,
            // Test transcripts start fresh: no prior trim, no crumb.
            history_has_trim_breadcrumb: &mut false,
            injected_memory_preamble: &mut None,
            channel_name: "test",
            channel_reply_target: None,
            cancellation_token: None,
            on_delta: None,
            shared_budget: None,
            channel: None,
            collected_receipts: None,
            event_tx: Some(event_tx),
            steering: None,
            new_messages_out: None,
            image_cache: None,
            memory: None,
            ingress: IngressContext::sub_turn(),
            agent_alias: None,
            turn_id: &turn_id,
            served_route_sink: None,
        })
        .await
        .expect("tool loop should succeed");

        assert_eq!(result, "done");
        assert_eq!(
            hook_calls.load(Ordering::SeqCst),
            1,
            "a single-shot turn must invoke the hook only for its one dispatched request"
        );
    }

    #[derive(Clone, Copy)]
    enum HookBudgetScenario {
        NativeToPlain,
        NativeToPlainWithCalibration,
        PlainToNativeTrim,
        PlainToNativeFloor,
        SameModelCalibrated,
        SummaryTrim,
        SummaryCalibrated,
        SummaryFloor,
    }

    async fn assert_hook_selected_request_budget(
        scenario: HookBudgetScenario,
        allow_soft_floor: bool,
    ) {
        use crate::agent::system_prompt::{NATIVE_TOOLS_TASK_FRAMING, NO_TOOLS_TASK_FRAMING};
        use crate::agent::turn::{ToolProtocolPrompts, scope_tool_protocol_prompts};
        use crate::hooks::{HookHandler, HookResult, HookRunner};

        struct SelectNextModel {
            calls: Arc<AtomicUsize>,
            next_model: &'static str,
        }

        #[async_trait]
        impl HookHandler for SelectNextModel {
            fn name(&self) -> &str {
                "select-next-model"
            }

            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                model: &mut String,
            ) -> HookResult<()> {
                messages.push(ChatMessage::assistant("hook suffix"));
                if self.calls.fetch_add(1, Ordering::SeqCst) >= 1 {
                    *model = self.next_model.to_string();
                }
                HookResult::Continue(())
            }
        }

        struct LargeSchemaTool {
            result_chars: usize,
        }

        #[async_trait]
        impl crate::tools::Tool for LargeSchemaTool {
            fn name(&self) -> &str {
                "budget_tool"
            }
            fn description(&self) -> &str {
                "Return a bounded result"
            }
            fn parameters_schema(&self) -> serde_json::Value {
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "value": {"type": "string", "description": "schema".repeat(1000)}
                    }
                })
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
            ) -> anyhow::Result<crate::tools::ToolResult> {
                Ok(crate::tools::ToolResult {
                    success: true,
                    output: "r".repeat(self.result_chars).into(),
                    error: None,
                })
            }
        }
        impl zeroclaw_api::attribution::Attributable for LargeSchemaTool {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
            }
            fn alias(&self) -> &str {
                "budget_tool"
            }
        }

        struct RecordedRequest {
            model: String,
            messages: Vec<ChatMessage>,
            schema_tokens: usize,
        }

        struct ReportingProvider {
            requests: Arc<Mutex<Vec<RecordedRequest>>>,
            usage_multiplier: u64,
        }

        #[async_trait]
        impl ModelProvider for ReportingProvider {
            fn capabilities_for_model(&self, model: &str) -> ProviderCapabilities {
                ProviderCapabilities {
                    native_tool_calling: model == "native-model",
                    ..ProviderCapabilities::default()
                }
            }
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("test must exercise chat requests")
            }
            async fn chat(
                &self,
                request: ChatRequest<'_>,
                model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                let schema_tokens = request
                    .tools
                    .map_or(0, crate::agent::history::estimate_tool_schema_tokens);
                let estimated = estimate_history_tokens(request.messages) + schema_tokens;
                let mut requests = self.requests.lock().unwrap();
                let first = requests.is_empty();
                requests.push(RecordedRequest {
                    model: model.to_string(),
                    messages: request.messages.to_vec(),
                    schema_tokens,
                });
                let native_call = first && request.tools.is_some();
                Ok(ChatResponse {
                    text: if native_call {
                        None
                    } else if first {
                        Some(
                            r#"<tool_call>{"name":"budget_tool","arguments":{}}</tool_call>"#
                                .to_string(),
                        )
                    } else {
                        Some("done".to_string())
                    },
                    tool_calls: if native_call {
                        vec![ToolCall {
                            id: "budget-call".to_string(),
                            name: "budget_tool".to_string(),
                            arguments: "{}".to_string(),
                            extra_content: None,
                        }]
                    } else {
                        Vec::new()
                    },
                    usage: first.then_some(zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(estimated as u64 * self.usage_multiplier),
                        output_tokens: Some(10),
                        cached_input_tokens: None,
                        cache_creation_input_tokens: None,
                    }),
                    reasoning_content: None,
                })
            }
        }
        impl zeroclaw_api::attribution::Attributable for ReportingProvider {
            fn role(&self) -> zeroclaw_api::attribution::Role {
                zeroclaw_api::attribution::Role::System
            }
            fn alias(&self) -> &str {
                "budget-provider"
            }
        }

        let (first_model, next_model, usage_multiplier) = match scenario {
            HookBudgetScenario::NativeToPlain => ("native-model", "plain-model", 1),
            HookBudgetScenario::NativeToPlainWithCalibration => ("native-model", "plain-model", 4),
            HookBudgetScenario::PlainToNativeTrim | HookBudgetScenario::PlainToNativeFloor => {
                ("plain-model", "native-model", 1)
            }
            HookBudgetScenario::SameModelCalibrated => ("plain-model", "plain-model", 2),
            HookBudgetScenario::SummaryTrim | HookBudgetScenario::SummaryFloor => {
                ("plain-model", "plain-model", 1)
            }
            HookBudgetScenario::SummaryCalibrated => ("plain-model", "plain-model", 2),
        };
        let summary = matches!(
            scenario,
            HookBudgetScenario::SummaryTrim
                | HookBudgetScenario::SummaryCalibrated
                | HookBudgetScenario::SummaryFloor
        );
        let calibrated = matches!(
            scenario,
            HookBudgetScenario::SameModelCalibrated | HookBudgetScenario::SummaryCalibrated
        );
        let native_prompt = format!("system\n{NATIVE_TOOLS_TASK_FRAMING}\n\n## Safety\nsafe");
        let text_prompt =
            format!("system\n{NO_TOOLS_TASK_FRAMING}\n\n## Tools\nbudget_tool\n\n## Safety\nsafe");
        let mut history = vec![
            ChatMessage::system(if first_model == "native-model" {
                &native_prompt
            } else {
                &text_prompt
            }),
            ChatMessage::user(format!("retained older turn {}", "o".repeat(2400))),
            ChatMessage::assistant("older answer"),
            ChatMessage::user("run the tool once"),
        ];
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                LargeSchemaTool {
                    result_chars: if matches!(scenario, HookBudgetScenario::SummaryFloor) {
                        4000
                    } else {
                        1600
                    },
                },
            )]);
        let schema_tokens =
            crate::agent::history::estimate_tool_schema_tokens(&[tools_registry[0].spec()]);
        let initial_tokens = estimate_history_tokens(&history);
        let result_tokens = estimate_history_tokens(&[ChatMessage::assistant("r".repeat(1600))]);
        let budget = match scenario {
            HookBudgetScenario::NativeToPlain
            | HookBudgetScenario::NativeToPlainWithCalibration => {
                initial_tokens + schema_tokens + 100
            }
            HookBudgetScenario::PlainToNativeTrim => schema_tokens + result_tokens + 200,
            HookBudgetScenario::PlainToNativeFloor => schema_tokens - 1,
            HookBudgetScenario::SameModelCalibrated => initial_tokens + result_tokens + 200,
            HookBudgetScenario::SummaryTrim | HookBudgetScenario::SummaryFloor => {
                initial_tokens + 50
            }
            HookBudgetScenario::SummaryCalibrated => initial_tokens + result_tokens + 300,
        };
        let over_soft_budget = matches!(
            scenario,
            HookBudgetScenario::PlainToNativeFloor | HookBudgetScenario::SummaryFloor
        );
        let floor = over_soft_budget && !allow_soft_floor;
        let capacity = if floor { budget } else { 32_768 };
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookRunner::new();
        hooks.register(Box::new(SelectNextModel {
            calls: Arc::clone(&hook_calls),
            next_model,
        }));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let provider = ReportingProvider {
            requests: Arc::clone(&requests),
            usage_multiplier,
        };
        let mut crumb_present = false;
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);
        let turn_id = uuid::Uuid::new_v4().to_string();
        let result = scope_tool_protocol_prompts(
            Arc::new(ToolProtocolPrompts::new(native_prompt, text_prompt)),
            run_tool_call_loop(ToolLoop {
                parent_agent_alias: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "budget-provider",
                        model: first_model,
                        dispatch_model: first_model,
                        temperature: Some(0.0),
                    },
                    tools_registry: &tools_registry,
                    observer: &NoopObserver,
                    silent: true,
                    approval: None,
                    security: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations: if summary { 1 } else { 3 },
                    hooks: Some(&hooks),
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    context_limits: test_context_limits(budget),
                    context_limits_resolver: Some(Arc::new(move |_, selected_model| {
                        zeroclaw_config::schema::ResolvedContextLimits {
                            model_context_window: if summary || selected_model == next_model {
                                capacity
                            } else {
                                32_768
                            },
                            ..test_context_limits(budget)
                        }
                    })),
                    receipt_generator: None,
                    knobs: &LoopKnobs::default(),
                },
                history: &mut history,
                history_has_trim_breadcrumb: &mut crumb_present,
                injected_memory_preamble: &mut None,
                channel_name: "test",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: None,
                event_tx: Some(event_tx),
                steering: None,
                new_messages_out: None,
                image_cache: None,
                memory: None,
                ingress: IngressContext::sub_turn(),
                agent_alias: None,
                turn_id: &turn_id,
                served_route_sink: None,
            }),
        )
        .await;

        let untrimmed = matches!(
            scenario,
            HookBudgetScenario::NativeToPlain | HookBudgetScenario::NativeToPlainWithCalibration
        );
        if floor {
            let error = result.expect_err("a model-capacity floor must fail");
            let exceeded = crate::agent::context_window_exceeded_from_error(&error)
                .expect("capacity failure must retain its typed cause");
            assert_eq!(exceeded.model_context_window, capacity);
            assert!(exceeded.estimated_tokens > capacity);
            // The shares are what lets an operator see what filled the window.
            assert!(
                exceeded.system_tokens > 0,
                "the request's system prompt must be accounted for"
            );
            if matches!(scenario, HookBudgetScenario::SummaryFloor) {
                assert_eq!(
                    exceeded.tool_schema_tokens, 0,
                    "the graceful summary is tools-free, so no schema share"
                );
            } else {
                assert!(
                    exceeded.tool_schema_tokens > 0,
                    "a native-tools request must report its schema share"
                );
            }
            // Raw shares are parts of the raw total, and calibration only
            // ever scales that total up, so neither ordering can invert.
            assert!(
                exceeded.system_tokens + exceeded.tool_schema_tokens
                    <= exceeded.raw_estimated_tokens,
                "the shares must be parts of the raw total"
            );
            assert!(
                exceeded.raw_estimated_tokens <= exceeded.estimated_tokens,
                "calibration only ever scales the total up"
            );
        } else {
            let text = result.expect("request must fit");
            if summary {
                assert!(text.starts_with("done"));
            } else {
                assert_eq!(text, "done");
            }
        }
        assert_eq!(
            hook_calls.load(Ordering::SeqCst),
            2,
            "one hook per preparation"
        );
        let captured = requests.lock().unwrap();
        assert_eq!(captured.len(), if floor { 1 } else { 2 });
        assert_eq!(captured[0].model, first_model);
        for request in captured.iter() {
            let tokens = estimate_history_tokens(&request.messages) + request.schema_tokens;
            assert!(
                tokens <= if allow_soft_floor { capacity } else { budget },
                "an oversized request reached the provider"
            );
        }
        if !floor {
            let next = &captured[1];
            assert_eq!(next.model, next_model);
            assert!(
                next.messages
                    .iter()
                    .any(|m| m.content == "run the tool once"),
                "normalized results must not displace the newest real user"
            );
            assert!(
                next.messages
                    .iter()
                    .any(|m| m.content.contains(&"r".repeat(1600))),
                "the newest tool result must remain paired with its request"
            );
            if !summary {
                assert_eq!(
                    next.messages
                        .iter()
                        .filter(|m| m.content == "hook suffix")
                        .count(),
                    1
                );
            }
            assert_eq!(next.schema_tokens > 0, next_model == "native-model");
            assert_eq!(
                next.messages
                    .iter()
                    .any(|m| m.content.starts_with("retained older turn")),
                untrimmed,
            );
            let framing = if next_model == "native-model" {
                NATIVE_TOOLS_TASK_FRAMING
            } else {
                NO_TOOLS_TASK_FRAMING
            };
            assert!(next.messages[0].content.contains(framing));
            if calibrated {
                assert!(
                    (estimate_history_tokens(&next.messages) + next.schema_tokens) * 2 <= budget,
                    "same-model usage must still constrain the next request"
                );
            }
            if untrimmed {
                assert!(
                    estimate_history_tokens(&next.messages) + schema_tokens > budget,
                    "the stale native-schema projection must exceed this test's budget"
                );
            }
            if summary {
                assert_eq!(next.schema_tokens, 0, "the summary is tools-free");
                let mut tail = next.messages.iter().rev();
                assert_eq!(tail.next().unwrap().content, "hook suffix");
                assert!(
                    tail.next()
                        .unwrap()
                        .content
                        .starts_with("Agent exceeded maximum tool iterations")
                );
                assert!(
                    next.messages
                        .iter()
                        .any(|m| m.content == "run the tool once")
                );
                assert!(
                    next.messages
                        .iter()
                        .any(|m| m.content.contains(&"r".repeat(1600)))
                );
            }
        }
        assert!(
            history.iter().any(|m| m.content == "run the tool once"),
            "keep the newest real turn"
        );
        if summary && floor {
            assert!(
                history
                    .iter()
                    .any(|m| m.content.contains(&"r".repeat(4000)))
            );
            assert!(
                !history.iter().any(|m| m
                    .content
                    .starts_with("Agent exceeded maximum tool iterations")),
                "failed summary must not append a synthetic user turn"
            );
        }
        assert_eq!(
            history
                .iter()
                .any(|m| m.content.starts_with("retained older turn")),
            untrimmed,
        );
        assert_eq!(crumb_present, !untrimmed);
        let mut trims = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
                tokens_after,
                tokens_after_source,
                unsatisfiable_floor,
                ..
            } = event
            {
                trims.push((tokens_after, tokens_after_source, unsatisfiable_floor));
            }
        }
        assert_eq!(trims.len(), usize::from(!untrimmed));
        if let Some((tokens_after, source, unsatisfiable)) = trims.first() {
            assert_eq!(*unsatisfiable, floor.then_some(true));
            assert_eq!(tokens_after.unwrap() > budget as u64, over_soft_budget);
            let expected_source = if calibrated {
                zeroclaw_api::agent::TokenCountSource::Calibrated
            } else {
                zeroclaw_api::agent::TokenCountSource::Estimated
            };
            assert_eq!(*source, Some(expected_source));
            if !floor {
                let actual = (estimate_history_tokens(&captured[1].messages)
                    + captured[1].schema_tokens) as u64
                    * if calibrated { usage_multiplier } else { 1 };
                assert_eq!(
                    *tokens_after,
                    Some(actual),
                    "trim event must count the exact dispatched messages and schemas"
                );
            }
        }
    }

    #[tokio::test]
    async fn hook_native_to_plain_preserves_history_not_needed_for_schemas() {
        assert_hook_selected_request_budget(HookBudgetScenario::NativeToPlain, false).await;
        assert_hook_selected_request_budget(
            HookBudgetScenario::NativeToPlainWithCalibration,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn hook_plain_to_native_trims_the_actual_next_request() {
        assert_hook_selected_request_budget(HookBudgetScenario::PlainToNativeTrim, false).await;
    }

    #[tokio::test]
    async fn hook_plain_to_native_floor_never_dispatches_oversized_request() {
        assert_hook_selected_request_budget(HookBudgetScenario::PlainToNativeFloor, false).await;
    }

    #[tokio::test]
    async fn next_request_keeps_same_model_reported_usage_calibration() {
        assert_hook_selected_request_budget(HookBudgetScenario::SameModelCalibrated, false).await;
    }

    #[tokio::test]
    async fn max_iteration_summary_trims_the_prepared_request() {
        assert_hook_selected_request_budget(HookBudgetScenario::SummaryTrim, false).await;
        assert_hook_selected_request_budget(HookBudgetScenario::SummaryCalibrated, false).await;
    }

    #[tokio::test]
    async fn max_iteration_summary_floor_preserves_the_latest_real_turn() {
        assert_hook_selected_request_budget(HookBudgetScenario::SummaryFloor, false).await;
    }

    #[tokio::test]
    async fn hook_selected_native_schema_soft_floor_still_dispatches() {
        assert_hook_selected_request_budget(HookBudgetScenario::PlainToNativeFloor, true).await;
    }

    #[tokio::test]
    async fn max_iteration_summary_soft_floor_still_dispatches() {
        assert_hook_selected_request_budget(HookBudgetScenario::SummaryFloor, true).await;
    }

    #[tokio::test]
    async fn stateful_varying_growth_hook_fails_the_turn_instead_of_dispatching_oversized_request()
    {
        // A STATEFUL `before_llm_call` hook whose growth varies by iteration:
        // it adds nothing to the first request and a materially large message
        // to the second. The pre-dispatch gate measures the EXACT population
        // about to be sent at each seam; a genuine floor on the second
        // dispatch must surface the explicit unsatisfiable-floor outcome AND
        // fail the turn instead of sending the request the gate just
        // declared unsatisfiable.
        use crate::agent::turn::{ToolProtocolPrompts, scope_tool_protocol_prompts};
        use crate::hooks::{HookHandler, HookResult, HookRunner};

        struct GrowOnSecondCall(Arc<AtomicUsize>);

        #[async_trait]
        impl HookHandler for GrowOnSecondCall {
            fn name(&self) -> &str {
                "grow-on-second-call"
            }
            async fn before_llm_call(
                &self,
                messages: &mut Vec<ChatMessage>,
                _model: &mut String,
            ) -> HookResult<()> {
                if self.0.fetch_add(1, Ordering::SeqCst) >= 1 {
                    messages.push(ChatMessage::assistant("y".repeat(30_000)));
                }
                HookResult::Continue(())
            }
        }

        #[derive(Default)]
        struct CapturingProvider {
            requests: Arc<Mutex<Vec<Vec<String>>>>,
        }

        #[async_trait]
        impl ModelProvider for CapturingProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("chat_with_system should not be used in this test");
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                self.requests
                    .lock()
                    .expect("requests lock should be valid")
                    .push(request.messages.iter().map(|m| m.content.clone()).collect());
                let count = self.requests.lock().unwrap().len();
                let text = if count == 1 {
                    r#"<tool_call>
{"name":"count_tool","arguments":{"value":"X"}}
</tool_call>"#
                } else {
                    "done"
                };
                Ok(ChatResponse {
                    text: Some(text.to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for CapturingProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "CapturingProvider"
            }
        }

        let hook_calls = Arc::new(AtomicUsize::new(0));
        let mut hooks = HookRunner::new();
        hooks.register(Box::new(GrowOnSecondCall(Arc::clone(&hook_calls))));

        let provider = CapturingProvider::default();
        let requests = Arc::clone(&provider.requests);
        let observer = NoopObserver;
        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user("run the tool once"),
        ];
        let mut crumb_present = false;
        let tool_calls = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&tool_calls)),
            )]);
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);
        let turn_id = uuid::Uuid::new_v4().to_string();
        let prompts = Arc::new(ToolProtocolPrompts::new(
            "native prompt".to_string(),
            "text prompt".to_string(),
        ));

        scope_tool_protocol_prompts(
            prompts,
            run_tool_call_loop(ToolLoop {
                parent_agent_alias: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "mock-provider",
                        model: "plain-model",
                        dispatch_model: "plain-model",
                        temperature: Some(0.0),
                    },
                    tools_registry: &tools_registry,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    security: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations: 3,
                    hooks: Some(&hooks),
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    // Tight enough that the second request's hook-grown
                    // population exceeds it, but comfortable for the first.
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                        model_context_window: 2_000,
                        ..test_context_limits(2_000)
                    },
                    context_limits_resolver: None,
                    receipt_generator: None,
                    knobs: &LoopKnobs::default(),
                },
                history: &mut history,
                history_has_trim_breadcrumb: &mut crumb_present,
                injected_memory_preamble: &mut None,
                channel_name: "test",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: None,
                event_tx: Some(event_tx),
                steering: None,
                new_messages_out: None,
                image_cache: None,
                memory: None,
                ingress: IngressContext::sub_turn(),
                agent_alias: None,
                turn_id: &turn_id,
                served_route_sink: None,
            }),
        )
        .await
        .expect_err("a genuine floor must fail the turn instead of dispatching");

        let captured = requests.lock().unwrap().clone();
        assert_eq!(
            captured.len(),
            1,
            "the oversized second request must never reach the provider"
        );
        assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
        assert!(
            !captured[0].iter().any(|content| content.starts_with("yyy")),
            "the first request must not carry the hook growth"
        );

        let mut saw_floor = false;
        while let Ok(event) = event_rx.try_recv() {
            if let zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
                unsatisfiable_floor: Some(true),
                token_budget: Some(2_000),
                ..
            } = event
            {
                saw_floor = true;
            }
        }
        assert!(
            saw_floor,
            "the suppressed oversized dispatch must still emit the explicit floor outcome"
        );
    }

    async fn assert_context_floor_dispatch(
        context_token_budget: usize,
        model_context_window: usize,
        mut history: Vec<ChatMessage>,
        should_dispatch: bool,
        streaming: bool,
    ) {
        // Both the fixed prompt and newest turn exceed the soft threshold.
        // Neither may be discarded to make that threshold fit.
        use crate::agent::turn::{ToolProtocolPrompts, scope_tool_protocol_prompts};

        let provider = RecordingModelProvider::new().with_vision_support();
        let stream_provider =
            StreamingNativeToolEventModelProvider::with_turns(vec![NativeStreamTurn::Text(
                "done".into(),
            )]);
        let observer = NoopObserver;
        let retained: Vec<_> = history
            .iter()
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();
        let mut crumb_present = false;
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);
        let turn_id = uuid::Uuid::new_v4().to_string();
        let prompts = Arc::new(ToolProtocolPrompts::new(
            "native prompt".to_string(),
            "text prompt".to_string(),
        ));

        let result = scope_tool_protocol_prompts(
            prompts,
            run_tool_call_loop(ToolLoop {
                parent_agent_alias: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: if streaming {
                            &stream_provider
                        } else {
                            &provider
                        },
                        provider_name: "mock-provider",
                        model: "plain-model",
                        dispatch_model: "plain-model",
                        temperature: Some(0.0),
                    },
                    tools_registry: &tools_registry,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    security: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations: 3,
                    hooks: None,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                        model_context_window,
                        ..test_context_limits(context_token_budget)
                    },
                    context_limits_resolver: None,
                    receipt_generator: None,
                    knobs: &LoopKnobs::default(),
                },
                history: &mut history,
                history_has_trim_breadcrumb: &mut crumb_present,
                injected_memory_preamble: &mut None,
                channel_name: "test",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: None,
                event_tx: Some(event_tx),
                steering: None,
                new_messages_out: None,
                image_cache: None,
                memory: None,
                ingress: IngressContext::sub_turn(),
                agent_alias: None,
                turn_id: &turn_id,
                served_route_sink: None,
            }),
        )
        .await;

        assert_eq!(
            provider.requests.lock().unwrap().len(),
            usize::from(should_dispatch && !streaming)
        );
        assert_eq!(
            stream_provider.stream_calls.load(Ordering::SeqCst),
            usize::from(should_dispatch && streaming),
            "only requests within model capacity may reach stream_chat",
        );
        assert_eq!(stream_provider.chat_calls.load(Ordering::SeqCst), 0);
        assert!(
            !crumb_present,
            "a floor cannot claim to have dropped a turn"
        );
        let after: Vec<_> = history
            .iter()
            .take(retained.len())
            .map(|message| (message.role.clone(), message.content.clone()))
            .collect();
        assert_eq!(
            after, retained,
            "the complete newest turn must remain intact"
        );
        let mut saw_floor = false;
        let mut delivered = String::new();
        while let Ok(event) = event_rx.try_recv() {
            match event {
                zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
                    unsatisfiable_floor: Some(true),
                    dropped_messages: 0,
                    ..
                } => saw_floor = true,
                zeroclaw_api::agent::TurnEvent::Chunk { delta } => delivered.push_str(&delta),
                _ => {}
            }
        }
        assert_eq!(delivered, if should_dispatch { "done" } else { "" });
        assert_eq!(saw_floor, !should_dispatch);
        if should_dispatch {
            result.expect("a soft floor within model capacity must reach the provider");
            if !streaming {
                let requests = provider.requests.lock().unwrap();
                assert!(estimate_history_tokens(&requests[0]) <= model_context_window);
            }
        } else {
            let error =
                result.expect_err("a true model-capacity floor must not reach the provider");
            let exceeded = crate::agent::context_window_exceeded_from_error(&error)
                .expect("capacity failure must retain its typed cause");
            assert_eq!(exceeded.model_context_window, model_context_window);
            assert!(exceeded.estimated_tokens > model_context_window);
        }
    }

    fn context_floor_history() -> Vec<ChatMessage> {
        vec![
            ChatMessage::system(format!("text prompt {}", "s".repeat(4000))),
            ChatMessage::user("x".repeat(20_000)),
        ]
    }

    #[tokio::test]
    async fn soft_context_floor_dispatches_the_complete_latest_turn() {
        assert_context_floor_dispatch(100, 32_768, context_floor_history(), true, false).await;
        let history = context_floor_history();
        let exact_capacity = estimate_history_tokens(&history);
        assert_context_floor_dispatch(100, exact_capacity, history, true, false).await;
    }

    #[tokio::test]
    async fn genuine_floor_with_no_droppable_turn_never_dispatches() {
        assert_context_floor_dispatch(100, 100, context_floor_history(), false, false).await;
        assert_context_floor_dispatch(100_000, 100, context_floor_history(), false, false).await;
    }

    #[tokio::test]
    async fn disabled_soft_budget_still_enforces_model_capacity() {
        assert_context_floor_dispatch(0, 100, context_floor_history(), false, false).await;
        assert_context_floor_dispatch(0, 32_768, context_floor_history(), true, false).await;
    }

    #[tokio::test]
    async fn prepared_image_capacity_is_enforced_with_soft_trimming_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("shot.png");
        // Use a fully decodable image: the multimodal boundary intentionally
        // rejects files that merely carry a valid signature, and the
        // capacity estimate charges a fixed per-image cost regardless of size.
        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let image_bytes = STANDARD.decode(PNG_B64).expect("valid PNG fixture");
        std::fs::write(&image_path, image_bytes).unwrap();
        let history = vec![
            ChatMessage::system("text prompt"),
            ChatMessage::user(format!("inspect [IMAGE:{}]", image_path.display())),
        ];
        assert!(
            estimate_history_tokens(&history) > 100,
            "the image's fixed token cost must exceed model capacity"
        );
        assert_context_floor_dispatch(0, 100, history, false, false).await;
    }

    #[tokio::test]
    async fn streaming_context_floor_uses_model_capacity_not_the_soft_budget() {
        assert_context_floor_dispatch(100, 32_768, context_floor_history(), true, true).await;
        assert_context_floor_dispatch(100, 100, context_floor_history(), false, true).await;
        assert_context_floor_dispatch(0, 100, context_floor_history(), false, true).await;
    }

    #[tokio::test]
    async fn dropping_an_old_multimodal_turn_does_not_report_a_false_floor() {
        // The pre-dispatch gate's internal trim loop measures a raw
        // marker-based estimate for durable history but reserves a "growth"
        // delta computed against the ACTUAL post-preparation population
        // (which expands `[IMAGE:...]` markers into real base64 payloads).
        // When the image-bearing turn is the one dropped, that delta is
        // stale: the image is gone, but the heuristic still reserves its
        // size and can internally conclude the request is an unsatisfiable
        // floor. The caller must re-measure the actually-rebuilt request
        // (which no longer contains the dropped image) and must NOT surface
        // a floor that the real, smaller request does not hit.

        #[derive(Default)]
        struct CapturingVisionProvider {
            requests: Arc<Mutex<Vec<Vec<String>>>>,
        }

        #[async_trait]
        impl ModelProvider for CapturingVisionProvider {
            async fn chat_with_system(
                &self,
                _system_prompt: Option<&str>,
                _message: &str,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<String> {
                anyhow::bail!("chat_with_system should not be used in this test");
            }

            async fn chat(
                &self,
                request: ChatRequest<'_>,
                _model: &str,
                _temperature: Option<f64>,
            ) -> anyhow::Result<ChatResponse> {
                self.requests
                    .lock()
                    .expect("requests lock should be valid")
                    .push(request.messages.iter().map(|m| m.content.clone()).collect());
                Ok(ChatResponse {
                    text: Some("done".to_string()),
                    tool_calls: Vec::new(),
                    usage: None,
                    reasoning_content: None,
                })
            }

            fn supports_vision(&self) -> bool {
                // A vision-capable provider: the image marker is expanded in
                // place rather than routed to a separate vision provider or
                // stripped, matching the common case this bug affects.
                true
            }
        }
        impl ::zeroclaw_api::attribution::Attributable for CapturingVisionProvider {
            fn role(&self) -> ::zeroclaw_api::attribution::Role {
                ::zeroclaw_api::attribution::Role::Provider(
                    ::zeroclaw_api::attribution::ProviderKind::Model(
                        ::zeroclaw_api::attribution::ModelProviderKind::Custom,
                    ),
                )
            }
            fn alias(&self) -> &str {
                "CapturingVisionProvider"
            }
        }

        use crate::agent::turn::{ToolProtocolPrompts, scope_tool_protocol_prompts};

        let temp = tempfile::tempdir().unwrap();
        let image_path = temp.path().join("shot.png");
        // Use a fully decodable image: the multimodal boundary intentionally
        // rejects files that merely carry a valid signature.
        const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        let image_bytes = STANDARD.decode(PNG_B64).expect("valid PNG fixture");
        std::fs::write(&image_path, &image_bytes).unwrap();
        let marker = format!("[IMAGE:{}]", image_path.display());

        let mut history = vec![
            ChatMessage::system("system"),
            ChatMessage::user(format!("old turn with an attachment {marker}")),
            ChatMessage::assistant("ok".to_string()),
            ChatMessage::user("run once, no attachment this time".to_string()),
        ];
        let mut crumb_present = false;
        let mut image_cache = zeroclaw_providers::multimodal::LocalImageCache::new();

        let provider = CapturingVisionProvider::default();
        let requests = Arc::clone(&provider.requests);
        let observer = NoopObserver;
        let tools_registry = crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![]);
        let (event_tx, mut event_rx) =
            tokio::sync::mpsc::channel::<zeroclaw_api::agent::TurnEvent>(64);
        let turn_id = uuid::Uuid::new_v4().to_string();
        let prompts = Arc::new(ToolProtocolPrompts::new(
            "native prompt".to_string(),
            "text prompt".to_string(),
        ));

        scope_tool_protocol_prompts(
            prompts,
            run_tool_call_loop(ToolLoop {
                parent_agent_alias: None,
                sop_reassembly: None,
                capability_binding: None,
                exec: ResolvedAgentExecution {
                    model_access: ResolvedModelAccess {
                        model_provider: &provider,
                        provider_name: "mock-provider",
                        model: "plain-model",
                        dispatch_model: "plain-model",
                        temperature: Some(0.0),
                    },
                    tools_registry: &tools_registry,
                    observer: &observer,
                    silent: true,
                    approval: None,
                    security: None,
                    multimodal_config: &zeroclaw_config::schema::MultimodalConfig::default(),
                    config: None,
                    max_tool_iterations: 3,
                    hooks: None,
                    excluded_tools: &[],
                    dedup_exempt_tools: &[],
                    activated_tools: None,
                    model_switch_callback: None,
                    pacing: &zeroclaw_config::schema::PacingConfig::default(),
                    strict_tool_parsing: false,
                    parallel_tools: false,
                    max_tool_result_chars: 0,
                    keep_tool_context_turns: 2,
                    // Between the image-expanded population (well over
                    // 1,000 estimated tokens for a ~3KB attachment) and the
                    // real rebuilt population once that turn is dropped
                    // (well under 100 tokens for two short text messages).
                    context_limits: zeroclaw_config::schema::ResolvedContextLimits {
                        model_context_window: 500,
                        ..test_context_limits(0)
                    },
                    context_limits_resolver: None,
                    receipt_generator: None,
                    knobs: &LoopKnobs::default(),
                },
                history: &mut history,
                history_has_trim_breadcrumb: &mut crumb_present,
                injected_memory_preamble: &mut None,
                channel_name: "test",
                channel_reply_target: None,
                cancellation_token: None,
                on_delta: None,
                shared_budget: None,
                channel: None,
                collected_receipts: None,
                event_tx: Some(event_tx),
                steering: None,
                new_messages_out: None,
                image_cache: Some(crate::agent::turn::ToolLoopImageState {
                    cache: &mut image_cache,
                    provider_state: &mut crate::agent::turn::ProviderImageState::default(),
                }),
                memory: None,
                ingress: IngressContext::sub_turn(),
                agent_alias: None,
                turn_id: &turn_id,
                served_route_sink: None,
            }),
        )
        .await
        .expect("tool loop should succeed");

        let captured = requests.lock().unwrap().clone();
        assert_eq!(captured.len(), 1, "one iteration must dispatch one request");
        assert!(
            !captured[0]
                .iter()
                .any(|content| content.contains("old turn with an attachment")),
            "the dispatched request must not contain the dropped old turn"
        );

        let mut saw_trim = false;
        let mut saw_false_floor = false;
        while let Ok(event) = event_rx.try_recv() {
            if let zeroclaw_api::agent::TurnEvent::HistoryTrimmed {
                unsatisfiable_floor,
                dropped_messages,
                ..
            } = event
            {
                if dropped_messages > 0 {
                    saw_trim = true;
                }
                if unsatisfiable_floor == Some(true) {
                    saw_false_floor = true;
                }
            }
        }
        assert!(
            saw_trim,
            "the old image-bearing turn must actually be dropped"
        );
        assert!(
            !saw_false_floor,
            "the rebuilt request no longer carries the dropped image and fits \
             the budget, so it must not be reported as an unsatisfiable floor"
        );
    }

    #[tokio::test]
    async fn agent_turn_propagates_resolved_agent_alias_to_observer_events() {
        // Regression guard: process_message resolves agent_alias but
        // agent_turn hardcoded `agent_alias: None` in the ToolLoop it built,
        // so every lifecycle event on this path violated the
        // (channel, agent_alias, turn_id) contract that
        // assert_all_events_share_turn_id enforces.
        let model_provider = ScriptedModelProvider::from_text_responses(vec![
            r#"<tool_call>
{"name":"count_tool","arguments":{"value":"X"}}
</tool_call>"#,
            "done",
        ]);
        let invocations = Arc::new(AtomicUsize::new(0));
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(vec![Box::new(
                CountingTool::new("count_tool", Arc::clone(&invocations)),
            )]);
        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];

        let result = agent_turn(
            None,
            &model_provider,
            &mut history,
            &mut false,
            &mut None,
            &tools_registry,
            observer.as_ref(),
            "mock-provider",
            "mock-model",
            Some(0.0),
            true,
            "daemon",
            None,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            4,
            None,
            None, // security: policy not under test here
            &[],
            &[],
            None,
            None,
            false,
            false,
            0,
            2, // keep_tool_context_turns
            0,
            None,
            TurnOrigin::SubTurn,
            None,
            Some("test-agent"),
            None, // turn_id: self-minted
        )
        .await
        .expect("agent_turn should complete");

        assert_eq!(result, "done");
        assert_eq!(invocations.load(Ordering::SeqCst), 1);

        let events = capturing.events.lock();
        assert_all_events_share_turn_id(&events, Some("test-agent"), Some("daemon"));
    }

    /// `agent_turn` (the `process_message` path: gateway webhook chat and
    /// peer messages) must bracket every turn with exactly one
    /// `AgentStart`/`AgentEnd` pair carrying the same `(channel, agent_alias,
    /// turn_id)` triple as the inner engine events. Regression guard for the
    /// fix where channel/daemon turns never emitted these lifecycle events,
    /// so `/api/events/history` had `llm_request` but no
    /// `agent_start`/`agent_end`.
    #[tokio::test]
    async fn agent_turn_brackets_turn_with_agent_start_and_agent_end() {
        let model_provider = ScriptedModelProvider::from_text_responses(vec!["done"]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let capturing = Arc::new(CapturingObserver::default());
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];

        let result = agent_turn(
            None, // config: configless test
            &model_provider,
            &mut history,
            &mut false,
            &mut None,
            &tools_registry,
            capturing.as_ref(),
            "mock-provider",
            "mock-model",
            Some(0.0),
            true,
            "daemon",
            None,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            4,
            None,
            None, // security: policy not under test here
            &[],
            &[],
            None,
            None,
            false,
            false, // parallel_tools
            0,     // max_tool_result_chars: disabled for test
            2,     // keep_tool_context_turns
            0,     // context_token_budget: disabled for test
            None,  // channel
            TurnOrigin::SubTurn,
            None,
            Some("test-agent"),
            None, // turn_id: self-minted
        )
        .await
        .expect("turn should succeed");
        assert_eq!(result, "done");

        let events = capturing.events.lock();
        let starts = events
            .iter()
            .filter(|e| matches!(e, ObserverEvent::AgentStart { .. }))
            .count();
        let ends = events
            .iter()
            .filter(|e| matches!(e, ObserverEvent::AgentEnd { .. }))
            .count();
        assert_eq!(starts, 1, "exactly one AgentStart, got {events:?}");
        assert_eq!(ends, 1, "exactly one AgentEnd, got {events:?}");
        assert!(
            matches!(events.first(), Some(ObserverEvent::AgentStart { .. })),
            "first event must be AgentStart, got {events:?}"
        );
        assert!(
            matches!(events.last(), Some(ObserverEvent::AgentEnd { .. })),
            "last event must be AgentEnd, got {events:?}"
        );

        // The brackets and the inner engine events they wrap must agree on
        // the full (channel, agent_alias, turn_id) triple — the same
        // expectation every other bracketed entry point is held to.
        assert_all_events_share_turn_id(&events, Some("test-agent"), Some("daemon"));
    }

    /// When the caller pre-mints a turn id (`process_message` does, so its
    /// pre-turn RAG retrieval correlates with the turn), `agent_turn` must
    /// bracket the turn with that id instead of minting its own.
    #[tokio::test]
    async fn agent_turn_uses_the_pre_minted_turn_id_on_its_bracket() {
        // Harness mirrors agent_turn_brackets_turn_with_agent_start_and_agent_end.
        let model_provider = ScriptedModelProvider::from_text_responses(vec!["done"]);
        let tools_registry =
            crate::tools::scoped::ScopedToolRegistry::from_raw_for_test(Vec::new());
        let capturing = Arc::new(CapturingObserver::default());
        let mut history = vec![ChatMessage::system("test"), ChatMessage::user("hello")];

        let result = agent_turn(
            None, // config
            &model_provider,
            &mut history,
            &mut false,
            &mut None,
            &tools_registry,
            capturing.as_ref(),
            "mock-provider",
            "mock-model",
            Some(0.0),
            true,
            "daemon",
            None,
            &zeroclaw_config::schema::MultimodalConfig::default(),
            4,
            None,
            None, // security: policy not under test here
            &[],
            &[],
            None,
            None,
            false,
            false, // parallel_tools
            0,
            2,    // max_tool_result_chars: disabled for test
            0,    // context_token_budget: disabled for test
            None, // channel
            TurnOrigin::SubTurn,
            None,
            Some("test-agent"),
            Some("pre-minted-turn"),
        )
        .await
        .expect("turn should succeed");
        assert_eq!(result, "done");

        let events = capturing.events.lock();
        match events
            .iter()
            .find(|e| matches!(e, ObserverEvent::AgentStart { .. }))
            .expect("agent_turn must emit AgentStart")
        {
            ObserverEvent::AgentStart { turn_id, .. } => {
                assert_eq!(turn_id.as_deref(), Some("pre-minted-turn"));
            }
            _ => unreachable!(),
        }

        // The bracket and the inner engine events must also agree on the
        // full (channel, agent_alias, turn_id) triple with the pre-minted id.
        assert_all_events_share_turn_id(&events, Some("test-agent"), Some("daemon"));
    }

    /// `run()` (the CLI/daemon direct-turn entry point) was the last
    /// production site that open-coded its own `AgentStart`/`AgentEnd`
    /// instead of going through `AgentTurnGuard` like every other entry
    /// point (`agent_turn`, `Agent::turn`/`turn_streamed`, the
    /// orchestrator's `process_channel_message`). Between the open-coded
    /// events sat roughly a dozen exit paths (`?`, early `return`) where
    /// `AgentStart` fired but `AgentEnd` never did, leaving observers
    /// permanently unbalanced. `run()` builds its own observer and model
    /// provider internally with no injection seam, so these tests drive it
    /// end to end: a real `Config`, the real tool registry, and a local
    /// HTTP server standing in for the model. Event capture leans on the
    /// process-wide broadcast hook the gateway uses to fan events out to
    /// `/api/events` (`observability::set_scoped_broadcast_hook`);
    /// `observability::HOOK_TEST_LOCK` serializes against
    /// `observability::mod`'s own hook tests so neither steals the other's
    /// events off the single global hook slot.
    // `config.providers.models.ollama.*` dispatches through the OpenAI-
    // compatible wire (`OllamaModelProviderConfig::create_provider` builds an
    // `OpenAiCompatibleModelProvider` labeled "Ollama"), so the scripted
    // response is OpenAI's `choices[0].message.content` shape at
    // `/v1/chat/completions`, not the native `/api/chat` shape.
    async fn respond_with_done() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({
            "choices": [{"message": {"content": "done"}}]
        }))
    }

    fn lifecycle_events_for_alias(events: &[ObserverEvent], alias: &str) -> (usize, usize) {
        let starts = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ObserverEvent::AgentStart { agent_alias, .. }
                        if agent_alias.as_deref() == Some(alias)
                )
            })
            .count();
        let ends = events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ObserverEvent::AgentEnd { agent_alias, .. }
                        if agent_alias.as_deref() == Some(alias)
                )
            })
            .count();
        (starts, ends)
    }

    /// The target alias's own `AgentStart`/`AgentEnd` events, in capture order.
    ///
    /// The `run()` lifecycle tests install a *process-wide* broadcast hook, so
    /// the raw capture can interleave events emitted by other agents —
    /// including other tests executing concurrently under the parallel runtime
    /// gate. Ordering assertions (first is `AgentStart`, last is `AgentEnd`)
    /// must therefore scope to the target alias before inspecting the ends of
    /// the sequence; asserting on the raw stream's `first()`/`last()` is a
    /// cross-talk flake.
    fn alias_lifecycle_sequence<'a>(
        events: &'a [ObserverEvent],
        alias: &str,
    ) -> Vec<&'a ObserverEvent> {
        events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    ObserverEvent::AgentStart { agent_alias, .. }
                        | ObserverEvent::AgentEnd { agent_alias, .. }
                        if agent_alias.as_deref() == Some(alias)
                )
            })
            .collect()
    }

    /// Regression guard for the parallel-gate flake: the `run()` lifecycle tests
    /// capture through a process-wide hook, so unrelated observer traffic (e.g. a
    /// concurrent runtime test) can land at the head or tail of the raw stream.
    /// `alias_lifecycle_sequence` must scope ordering to the target alias so
    /// foreign `AgentStart`/`AgentEnd` events cannot invalidate the first/last
    /// assertions. This is deterministic (no scheduling dependence), unlike the
    /// intermittent CI failure it guards against.
    #[test]
    fn alias_lifecycle_sequence_scopes_out_foreign_observer_traffic() {
        fn start(alias: &str) -> ObserverEvent {
            ObserverEvent::AgentStart {
                model_provider: "p".into(),
                model: "m".into(),
                channel: None,
                agent_alias: Some(alias.into()),
                turn_id: Some("t".into()),
            }
        }
        fn end(alias: &str) -> ObserverEvent {
            ObserverEvent::AgentEnd {
                model_provider: "p".into(),
                model: "m".into(),
                duration: std::time::Duration::from_millis(0),
                tokens_used: None,
                cost_usd: None,
                channel: None,
                agent_alias: Some(alias.into()),
                turn_id: Some("t".into()),
            }
        }

        // Foreign events bracket the target's own pair on both ends — exactly
        // the interleaving that made the raw first()/last() assertions flake.
        let events = vec![
            end("other-agent"), // foreign AgentEnd at the head
            start("target-agent"),
            start("other-agent"),
            end("target-agent"),
            start("other-agent"), // foreign AgentStart at the tail
        ];

        // Counts stay scoped to the target alias (unchanged behavior).
        assert_eq!(lifecycle_events_for_alias(&events, "target-agent"), (1, 1));

        // The raw stream's ends are foreign, so the old unscoped assertions
        // would fail here — which is the bug.
        assert!(!matches!(
            events.first(),
            Some(ObserverEvent::AgentStart { .. })
        ));
        assert!(!matches!(
            events.last(),
            Some(ObserverEvent::AgentEnd { .. })
        ));

        // The alias-scoped sequence is exactly [AgentStart, AgentEnd] regardless
        // of the foreign cross-talk.
        let lifecycle = alias_lifecycle_sequence(&events, "target-agent");
        assert!(matches!(
            lifecycle.as_slice(),
            [
                ObserverEvent::AgentStart { .. },
                ObserverEvent::AgentEnd { .. }
            ]
        ));
        assert!(matches!(
            lifecycle.first(),
            Some(ObserverEvent::AgentStart { .. })
        ));
        assert!(matches!(
            lifecycle.last(),
            Some(ObserverEvent::AgentEnd { .. })
        ));
    }

    /// A `Config::default()` rooted under a fresh temp dir instead of the
    /// real `$HOME/.zeroclaw`. `Config::default()` points `data_dir` (the
    /// sqlite memory db, `{data_dir}/memory/brain.db`) and `config_path`
    /// (whose parent `install_root_dir()` backs `agent_workspace_dir`, i.e.
    /// `{install_root}/agents/<alias>/workspace`) at the real home
    /// directory, so a `run()`-driving test that doesn't override them
    /// creates/writes real files on every dev and CI machine and, under the
    /// crate's parallel test gate, has every such test contend on the same
    /// `brain.db`. The returned `TempDir` must be kept alive for the
    /// duration of the test — it deletes the directory on drop.
    fn isolated_run_test_config() -> (tempfile::TempDir, Config) {
        let tmp = tempdir().expect("temp dir for isolated run() test config should create");
        let config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        (tmp, config)
    }

    // Inline run() is shared by unsupported child surfaces. Their serialized
    // provider request must use their own prompt, not the primary turn's pair.
    #[tokio::test]
    async fn inline_run_never_inherits_attachment_protocol_prompts() {
        use axum::{Json, Router, routing::post};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig,
        };
        let requests = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let captured = requests.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(request): Json<serde_json::Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(request);
                    Json(serde_json::json!({"choices": [{"message": {"content": "done"}}]}))
                }
            }),
        );
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (tmp, mut config) = isolated_run_test_config();
        config.providers.models.ollama.insert(
            "default".into(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("child-scope-test".into()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{addr}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "child-scope-test".into(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".into(), Default::default());
        let parent =
            "PARENT_SYSTEM_MARKER\n\n## Session Prompts\n- id: \"task\"; content: \"RUN_CANARY\"\n";
        let result = crate::agent::turn::scope_tool_protocol_prompts(
            Arc::new(
                crate::agent::turn::ToolProtocolPrompts::with_required_prompts(
                    parent.into(),
                    parent.into(),
                ),
            ),
            Box::pin(super::run(
                config,
                "child-scope-test",
                Some("run job".into()),
                None,
                None,
                None,
                Vec::new(),
                false,
                Some(tmp.path().join("child-state.json")),
                None,
                TurnOrigin::Cron,
                super::AgentRunOverrides::default(),
            )),
        )
        .await;
        server.abort();
        assert_eq!(result.unwrap(), "done");
        let captured = requests.lock().unwrap();
        assert!(!captured.is_empty());
        for request in captured.iter() {
            let serialized = request.to_string();
            assert!(!serialized.contains("RUN_CANARY"));
            assert!(!serialized.contains("PARENT_SYSTEM_MARKER"));
        }
    }

    #[tokio::test]
    async fn run_cron_rejects_inherited_session_prompt_capability() {
        use axum::{Json, Router, routing::post};
        use tokio::net::TcpListener;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
            SessionPromptApproval,
        };
        use zeroclaw_infra::session_backend::{
            SessionBackend, SessionPromptBudget, SessionPromptTurn,
        };

        let requests = Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let captured = requests.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(request): Json<serde_json::Value>| {
                let captured = captured.clone();
                async move {
                    let mut requests = captured.lock().unwrap();
                    requests.push(request);
                    if requests.len() == 1 {
                        // Force the calls even when absent from the advertised catalog:
                        // omission alone must not authorize guessed tool names.
                        Json(serde_json::json!({"choices": [{"message": {
                            "content": null,
                            "tool_calls": [
                                {"id":"list", "type":"function", "function": {
                                    "name":"session_prompt_list", "arguments":"{}"}},
                                {"id":"set", "type":"function", "function": {
                                    "name":"session_prompt_set", "arguments":
                                    "{\"id\":\"indirect\",\"content\":\"unexpected write\"}"}},
                                {"id":"delete", "type":"function", "function": {
                                    "name":"session_prompt_delete", "arguments":"{\"id\":\"task\"}"}}
                            ]
                        }}]}))
                    } else {
                        Json(serde_json::json!({"choices": [{"message": {"content":"done"}}]}))
                    }
                }
            }),
        );
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let (tmp, mut config) = isolated_run_test_config();
        config.channels.session_prompts_enabled = true;
        // This must be a capability refusal, not an incidental approval refusal.
        config.session_prompt_approval = SessionPromptApproval::Disabled;
        config.providers.models.ollama.insert(
            "default".into(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("cron-scope-test".into()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{addr}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "cron-scope-test".into(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config.risk_profiles.insert(
            "default".into(),
            RiskProfileConfig {
                level: crate::security::AutonomyLevel::Full,
                ..Default::default()
            },
        );
        let backend: Arc<dyn SessionBackend> = Arc::new(
            zeroclaw_infra::session_sqlite::SqliteSessionBackend::new(tmp.path()).unwrap(),
        );
        let canary = "parent-private-prompt-canary";
        backend
            .set_session_prompt("parent", "task", canary)
            .unwrap();
        let owner = backend.admit_session_prompt_owner("parent").unwrap();
        let before = backend.list_session_prompts("parent").unwrap();
        let result = SessionPromptTurn::scope(
            true,
            Some(SessionPromptTurn {
                backend: backend.clone(),
                owner: Some(owner),
                budget: Some(SessionPromptBudget::new(100, 100_000)),
            }),
            zeroclaw_api::TOOL_LOOP_SESSION_KEY.scope(Some("parent".into()), async {
                // This is the same inline run entry used by cron_run's scheduler.
                let result = Box::pin(super::run(
                    config,
                    "cron-scope-test",
                    Some("run job".into()),
                    None,
                    None,
                    None,
                    Vec::new(),
                    false,
                    Some(tmp.path().join("cron-state.json")),
                    None,
                    TurnOrigin::Cron,
                    super::AgentRunOverrides::default(),
                ))
                .await;
                assert!(
                    zeroclaw_api::TOOL_LOOP_SESSION_PROMPTS_ALLOWED.with(|allowed| *allowed),
                    "nested refusal must restore the parent chat capability"
                );
                result
            }),
        )
        .await;
        server.abort();
        assert_eq!(result.unwrap(), "done");
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            2,
            "forced calls must complete a result round"
        );
        let advertised = requests[0]["tools"].as_array().unwrap();
        for name in zeroclaw_api::SESSION_PROMPT_TOOL_NAMES {
            assert!(
                !advertised
                    .iter()
                    .any(|tool| tool["function"]["name"] == name),
                "cron must not advertise {name}"
            );
        }
        assert!(
            !serde_json::to_string(&*requests).unwrap().contains(canary),
            "the cron provider must never receive the parent attachment"
        );
        let results: Vec<_> = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .collect();
        assert_eq!(results.len(), 3, "all guessed calls must produce refusals");
        assert!(
            results
                .iter()
                .all(|message| message["content"].as_str().unwrap().contains("Error")),
            "each forced session-prompt call must fail: {results:?}"
        );
        assert_eq!(
            backend.list_session_prompts("parent").unwrap(),
            before,
            "cron must neither set nor delete parent attachments"
        );
    }

    #[tokio::test]
    async fn run_brackets_successful_turn_with_agent_start_and_agent_end() {
        use axum::{Router, routing::post};
        use tokio::net::TcpListener;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        let _hook_lock = observability::HOOK_TEST_LOCK.lock().await;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let app = Router::new().route("/v1/chat/completions", post(respond_with_done));
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test server should run");
        });

        let (_tmp, mut config) = isolated_run_test_config();
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("run-lifecycle-success-model".to_string()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{addr}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "run-lifecycle-success-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let hook_guard = observability::set_scoped_broadcast_hook(observer);

        let result = super::run(
            config,
            "run-lifecycle-success-agent",
            Some("hello".to_string()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;

        drop(hook_guard);
        server.abort();

        let output = result.expect("run() should complete the scripted turn");
        assert_eq!(output, "done");

        let events = capturing.events.lock();
        let (starts, ends) = lifecycle_events_for_alias(&events, "run-lifecycle-success-agent");
        assert_eq!(starts, 1, "exactly one AgentStart, got {events:?}");
        assert_eq!(ends, 1, "exactly one AgentEnd, got {events:?}");
        // Scope ordering to the target agent: the process-wide hook can capture
        // unrelated events from concurrently executing tests.
        let lifecycle = alias_lifecycle_sequence(&events, "run-lifecycle-success-agent");
        assert!(
            matches!(lifecycle.first(), Some(ObserverEvent::AgentStart { .. })),
            "the target agent's first lifecycle event must be AgentStart, \
             got {lifecycle:?} (full captured stream: {events:?})"
        );
        assert!(
            matches!(lifecycle.last(), Some(ObserverEvent::AgentEnd { .. })),
            "the target agent's last lifecycle event must be AgentEnd, \
             got {lifecycle:?} (full captured stream: {events:?})"
        );
    }

    /// The `run` seam (daemon/CLI/cron entry) carries the agent policy into
    /// the turn through its own `ResolvedIo` wiring: same refusal as the
    /// wrapper path. No HTTP server is needed: the gate fires before any
    /// dispatch, so the dead endpoint is never contacted; if the gate
    /// regressed, the connection error would fail the capability downcast
    /// below.
    #[tokio::test]
    async fn run_refuses_policy_readable_marker_on_non_vision_provider() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        let workspace = tempfile::tempdir().expect("workspace tempdir should create");
        let image_path = workspace.path().join("shot.png");
        std::fs::write(&image_path, b"policy-readable marker fixture")
            .expect("marker fixture should write");

        let (_tmp, mut config) = isolated_run_test_config();
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("run-vision-gate-model".to_string()),
                    timeout_secs: Some(1),
                    uri: Some("http://127.0.0.1:9".to_string()),
                    vision: Some(false),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "run-vision-gate-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                workspace: zeroclaw_config::multi_agent::AgentWorkspaceConfig {
                    path: Some(workspace.path().to_path_buf()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let result = super::run(
            config,
            "run-vision-gate-agent",
            Some(format!("look at this [IMAGE: {}]", image_path.display())),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;

        let err = result.expect_err(
            "a policy-readable marker under the agent workspace must refuse through run",
        );
        let capability_error = err
            .downcast_ref::<zeroclaw_providers::ProviderCapabilityError>()
            .expect("refusal must retain the structured capability error");
        assert_eq!(capability_error.capability, "vision");
        assert!(
            capability_error.message.contains("1 image marker(s)"),
            "refusal must count the loadable marker: {capability_error}"
        );
    }

    /// The core regression this fix addresses: before it, a model-call
    /// failure inside `run()` propagated out through `?` while the
    /// open-coded `AgentStart` had already fired, so `AgentEnd` never did.
    /// With `AgentTurnGuard` in place, `Drop` closes the bracket on this
    /// early-return path too.
    #[tokio::test]
    async fn run_still_closes_the_bracket_when_the_model_call_fails() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, OllamaModelProviderConfig, RiskProfileConfig,
        };

        let _hook_lock = observability::HOOK_TEST_LOCK.lock().await;

        // Bind an ephemeral port and immediately drop the listener: any
        // connection attempt against it fails fast and deterministically
        // (connection refused) without depending on a hardcoded "probably
        // unused" port number.
        let addr = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("test listener should bind");
            listener.local_addr().expect("listener should have address")
        };

        let (_tmp, mut config) = isolated_run_test_config();
        config.providers.models.ollama.insert(
            "default".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("run-lifecycle-error-model".to_string()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{addr}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "run-lifecycle-error-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let hook_guard = observability::set_scoped_broadcast_hook(observer);

        let result = super::run(
            config,
            "run-lifecycle-error-agent",
            Some("hello".to_string()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;

        drop(hook_guard);

        assert!(
            result.is_err(),
            "run() should surface the model provider's connection failure, got {result:?}"
        );

        let events = capturing.events.lock();
        let (starts, ends) = lifecycle_events_for_alias(&events, "run-lifecycle-error-agent");
        assert_eq!(
            starts, 1,
            "exactly one AgentStart even on the error path, got {events:?}"
        );
        assert_eq!(
            ends, 1,
            "AgentEnd must still fire via Drop on the early-return error path \
             (the regression this fix closes), got {events:?}"
        );
        // Scope ordering to the target agent: the process-wide hook can
        // capture unrelated events from concurrently executing tests.
        let lifecycle = alias_lifecycle_sequence(&events, "run-lifecycle-error-agent");
        assert!(
            matches!(lifecycle.first(), Some(ObserverEvent::AgentStart { .. })),
            "the target agent's first lifecycle event must be AgentStart, \
             got {lifecycle:?} (full captured stream: {events:?})"
        );
        assert!(
            matches!(lifecycle.last(), Some(ObserverEvent::AgentEnd { .. })),
            "the target agent's last lifecycle event must be AgentEnd even on the \
             error path, got {lifecycle:?} (full captured stream: {events:?})"
        );
    }

    /// An in-loop model switch (the real `model_switch` tool, driven exactly
    /// as production traffic would) must still close the bracket with
    /// exactly one balanced pair, attributed to the switched-TO route — the
    /// second open-coded `AgentStart` this fix replaced with
    /// `turn_guard.set_model_route(..)` would have shown up here as two
    /// `AgentStart`s for one `AgentEnd`.
    #[tokio::test]
    async fn run_model_switch_emits_single_balanced_pair_for_the_switched_route() {
        use axum::{Json, Router, extract::State, routing::post};
        use tokio::net::TcpListener;
        use zeroclaw_config::scattered_types::{CloudEscalationPolicy, EffortRoutingConfig};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, ModelRouteConfig, OllamaModelProviderConfig,
            RiskProfileConfig, RuntimeProfileConfig,
        };

        let _hook_lock = observability::HOOK_TEST_LOCK.lock().await;

        // The simple prompt stays on the local route. First response: a native
        // tool call requesting a different model on that allowed provider.
        // Second response (only reachable once the switched-to model is
        // actually in use): plain "done".
        type CallCount = Arc<std::sync::atomic::AtomicUsize>;

        async fn respond_switch_then_done(
            State(calls): State<CallCount>,
        ) -> Json<serde_json::Value> {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                Json(serde_json::json!({
                    "choices": [{
                        "message": {
                            "content": null,
                            "tool_calls": [{
                                "id": "call-switch-1",
                                "type": "function",
                                "function": {
                                    "name": "model_switch",
                                    "arguments": "{\"action\":\"set\",\"model_provider\":\"ollama.default\",\"model\":\"switched-model\"}"
                                }
                            }]
                        }
                    }]
                }))
            } else {
                Json(serde_json::json!({
                    "choices": [{"message": {"content": "done"}}]
                }))
            }
        }

        let calls: CallCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener should bind");
        let addr = listener.local_addr().expect("listener should have address");
        let app = Router::new()
            .route("/v1/chat/completions", post(respond_switch_then_done))
            .with_state(calls);
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("test server should run");
        });

        let (_tmp, mut config) = isolated_run_test_config();
        config.tools.optional = vec!["model_switch".into()];
        for (alias, vision) in [("default", true), ("switched", false), ("vision", true)] {
            config.providers.models.ollama.insert(
                alias.to_string(),
                OllamaModelProviderConfig {
                    base: ModelProviderConfig {
                        model: Some(format!("run-lifecycle-switch-{alias}-model")),
                        timeout_secs: Some(5),
                        uri: Some(format!("http://{addr}")),
                        vision: Some(vision),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
        config.agents.insert(
            "run-lifecycle-switch-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.default".into(),
                risk_profile: "default".into(),
                runtime_profile: "effort".into(),
                ..Default::default()
            },
        );
        config.model_routes = vec![
            ModelRouteConfig {
                hint: "local".into(),
                model_provider: "ollama.default".into(),
                model: "run-lifecycle-switch-default-model".into(),
                api_key: None,
            },
            ModelRouteConfig {
                hint: "cloud".into(),
                model_provider: "ollama.switched".into(),
                model: "switched-model".into(),
                api_key: None,
            },
        ];
        config.runtime_profiles.insert(
            "effort".to_string(),
            RuntimeProfileConfig {
                effort_routing: Some(EffortRoutingConfig {
                    local_hint: "local".into(),
                    cloud_hint: "cloud".into(),
                    cloud_escalation: CloudEscalationPolicy::Auto,
                }),
                ..Default::default()
            },
        );
        // This run is unattended (no operator), so a tool the profile does not
        // auto-approve is denied; the switch under test must be auto-approved.
        config.risk_profiles.insert(
            "default".to_string(),
            RiskProfileConfig {
                auto_approve: vec!["model_switch".into()],
                ..RiskProfileConfig::default()
            },
        );
        config.multimodal.vision_model_provider = Some("ollama.vision".to_string());

        let capturing = Arc::new(CapturingObserver::default());
        let observer: Arc<dyn Observer> = capturing.clone();
        let hook_guard = observability::set_scoped_broadcast_hook(observer);

        let result = super::run(
            config,
            "run-lifecycle-switch-agent",
            Some("please switch models [IMAGE:data:image/png;base64,aQ==]".to_string()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;

        drop(hook_guard);
        server.abort();

        let output = result.expect("run() should complete after the model switch");
        assert_eq!(output, "done");

        let events = capturing.events.lock();
        let (starts, ends) = lifecycle_events_for_alias(&events, "run-lifecycle-switch-agent");
        assert_eq!(
            starts, 1,
            "a model switch must not open a second bracket, got {events:?}"
        );
        assert_eq!(
            ends, 1,
            "a model switch must still close with exactly one AgentEnd, got {events:?}"
        );
        // Scope ordering to the target agent: the process-wide hook can
        // capture unrelated events from concurrently executing tests.
        let lifecycle = alias_lifecycle_sequence(&events, "run-lifecycle-switch-agent");
        assert!(
            matches!(lifecycle.first(), Some(ObserverEvent::AgentStart { .. })),
            "the target agent's first lifecycle event must be AgentStart, \
             got {lifecycle:?} (full captured stream: {events:?})"
        );
        assert!(
            matches!(lifecycle.last(), Some(ObserverEvent::AgentEnd { .. })),
            "the target agent's last lifecycle event must be AgentEnd, \
             got {lifecycle:?} (full captured stream: {events:?})"
        );

        let end_route = events
            .iter()
            .find_map(|e| match e {
                ObserverEvent::AgentEnd {
                    agent_alias,
                    model_provider,
                    model,
                    ..
                } if agent_alias.as_deref() == Some("run-lifecycle-switch-agent") => {
                    Some((model_provider.clone(), model.clone()))
                }
                _ => None,
            })
            .expect("AgentEnd for the switch agent should be present");
        assert_eq!(
            end_route,
            ("ollama.default".to_string(), "switched-model".to_string()),
            "AgentEnd must be attributed to the switched-TO route (set_model_route), \
             not the original one, got {events:?}"
        );
    }

    #[tokio::test]
    async fn run_never_effort_policy_blocks_model_issued_cloud_switch() {
        use axum::{Json, Router, extract::State, routing::post};
        use tokio::net::TcpListener;
        use zeroclaw_config::scattered_types::{CloudEscalationPolicy, EffortRoutingConfig};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, ModelRouteConfig, OllamaModelProviderConfig,
            RiskProfileConfig, RuntimeProfileConfig,
        };

        type CallCount = Arc<std::sync::atomic::AtomicUsize>;

        async fn local_switch_then_done(State(calls): State<CallCount>) -> Json<serde_json::Value> {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                Json(serde_json::json!({
                    "choices": [{
                        "message": {
                            "content": null,
                            "tool_calls": [{
                                "id": "call-blocked-cloud-switch",
                                "type": "function",
                                "function": {
                                    "name": "model_switch",
                                    "arguments": "{\"action\":\"set\",\"model_provider\":\"ollama.cloud\",\"model\":\"cloud-model\"}"
                                }
                            }]
                        }
                    }]
                }))
            } else {
                Json(serde_json::json!({
                    "choices": [{"message": {"content": "done"}}]
                }))
            }
        }

        async fn cloud_response(State(calls): State<CallCount>) -> Json<serde_json::Value> {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Json(serde_json::json!({
                "choices": [{"message": {"content": "cloud must not be called"}}]
            }))
        }

        let local_calls: CallCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("local test listener should bind");
        let local_addr = local_listener
            .local_addr()
            .expect("local listener should have address");
        let local_app = Router::new()
            .route("/v1/chat/completions", post(local_switch_then_done))
            .with_state(Arc::clone(&local_calls));
        let local_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(local_listener, local_app)
                .await
                .expect("local test server should run");
        });

        let cloud_calls: CallCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloud_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("cloud test listener should bind");
        let cloud_addr = cloud_listener
            .local_addr()
            .expect("cloud listener should have address");
        let cloud_app = Router::new()
            .route("/v1/chat/completions", post(cloud_response))
            .with_state(Arc::clone(&cloud_calls));
        let cloud_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(cloud_listener, cloud_app)
                .await
                .expect("cloud test server should run");
        });

        let (_tmp, mut config) = isolated_run_test_config();
        for (alias, model, uri) in [
            ("local", "local-model", format!("http://{local_addr}")),
            ("cloud", "cloud-model", format!("http://{cloud_addr}")),
        ] {
            config.providers.models.ollama.insert(
                alias.to_string(),
                OllamaModelProviderConfig {
                    base: ModelProviderConfig {
                        model: Some(model.to_string()),
                        timeout_secs: Some(5),
                        uri: Some(uri),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            );
        }
        config.agents.insert(
            "never-cloud-switch-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.local".into(),
                risk_profile: "default".into(),
                runtime_profile: "effort".into(),
                ..Default::default()
            },
        );
        config.model_routes = vec![
            ModelRouteConfig {
                hint: "local".into(),
                model_provider: "ollama.local".into(),
                model: "local-model".into(),
                api_key: None,
            },
            ModelRouteConfig {
                hint: "cloud".into(),
                model_provider: "ollama.cloud".into(),
                model: "cloud-model".into(),
                api_key: None,
            },
        ];
        config.runtime_profiles.insert(
            "effort".to_string(),
            RuntimeProfileConfig {
                effort_routing: Some(EffortRoutingConfig {
                    local_hint: "local".into(),
                    cloud_hint: "cloud".into(),
                    cloud_escalation: CloudEscalationPolicy::Never,
                }),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());

        let result = super::run(
            config,
            "never-cloud-switch-agent",
            Some("please switch models".to_string()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;

        local_server.abort();
        cloud_server.abort();

        assert_eq!(
            result.expect("local provider should complete the turn"),
            "done"
        );
        assert_eq!(
            local_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the local provider should receive the initial call and the post-tool continuation"
        );
        assert_eq!(
            cloud_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a model-issued switch must not reach the cloud provider under cloud_escalation = never"
        );
    }

    #[tokio::test]
    async fn run_never_effort_policy_keeps_cloud_fallback_out_after_local_switch() {
        use axum::{
            Json, Router,
            extract::State,
            http::StatusCode,
            response::{IntoResponse, Response},
            routing::post,
        };
        use tokio::net::TcpListener;
        use zeroclaw_config::scattered_types::{CloudEscalationPolicy, EffortRoutingConfig};
        use zeroclaw_config::schema::{
            AliasedAgentConfig, ModelProviderConfig, ModelRouteConfig, OllamaModelProviderConfig,
            RiskProfileConfig, RuntimeProfileConfig,
        };

        type CallCount = Arc<std::sync::atomic::AtomicUsize>;

        async fn local_switch_then_fail(State(calls): State<CallCount>) -> Response {
            let call = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                return Json(serde_json::json!({
                    "choices": [{
                        "message": {
                            "content": null,
                            "tool_calls": [{
                                "id": "call-local-switch-before-failure",
                                "type": "function",
                                "function": {
                                    "name": "model_switch",
                                    "arguments": "{\"action\":\"set\",\"model_provider\":\"ollama.local\",\"model\":\"switched-local-model\"}"
                                }
                            }]
                        }
                    }]
                }))
                .into_response();
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "local failure after switch"})),
            )
                .into_response()
        }

        async fn cloud_response(State(calls): State<CallCount>) -> Json<serde_json::Value> {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Json(serde_json::json!({
                "choices": [{"message": {"content": "cloud must not be called"}}]
            }))
        }

        let local_calls: CallCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let local_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("local test listener should bind");
        let local_addr = local_listener
            .local_addr()
            .expect("local listener should have address");
        let local_app = Router::new()
            .route("/v1/chat/completions", post(local_switch_then_fail))
            .with_state(Arc::clone(&local_calls));
        let local_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(local_listener, local_app)
                .await
                .expect("local test server should run");
        });

        let cloud_calls: CallCount = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cloud_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("cloud test listener should bind");
        let cloud_addr = cloud_listener
            .local_addr()
            .expect("cloud listener should have address");
        let cloud_app = Router::new()
            .route("/v1/chat/completions", post(cloud_response))
            .with_state(Arc::clone(&cloud_calls));
        let cloud_server = zeroclaw_spawn::spawn!(async move {
            axum::serve(cloud_listener, cloud_app)
                .await
                .expect("cloud test server should run");
        });

        let (_tmp, mut config) = isolated_run_test_config();
        config.providers.models.ollama.insert(
            "local".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("local-model".to_string()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{local_addr}")),
                    fallback: vec![zeroclaw_config::providers::ModelProviderRef::new(
                        "ollama.cloud",
                    )],
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.providers.models.ollama.insert(
            "cloud".to_string(),
            OllamaModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("cloud-model".to_string()),
                    timeout_secs: Some(5),
                    uri: Some(format!("http://{cloud_addr}")),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.agents.insert(
            "never-cloud-fallback-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "ollama.local".into(),
                risk_profile: "default".into(),
                runtime_profile: "effort".into(),
                ..Default::default()
            },
        );
        config.model_routes = vec![
            ModelRouteConfig {
                hint: "local".into(),
                model_provider: "ollama.local".into(),
                model: "local-model".into(),
                api_key: None,
            },
            ModelRouteConfig {
                hint: "cloud".into(),
                model_provider: "ollama.cloud".into(),
                model: "cloud-model".into(),
                api_key: None,
            },
        ];
        config.runtime_profiles.insert(
            "effort".to_string(),
            RuntimeProfileConfig {
                effort_routing: Some(EffortRoutingConfig {
                    local_hint: "local".into(),
                    cloud_hint: "cloud".into(),
                    cloud_escalation: CloudEscalationPolicy::Never,
                }),
                ..Default::default()
            },
        );
        config
            .risk_profiles
            .insert("default".to_string(), RiskProfileConfig::default());
        config.reliability.provider_retries = 0;

        let result = super::run(
            config,
            "never-cloud-fallback-agent",
            Some("please switch local models".to_string()),
            None,
            None,
            None,
            Vec::new(),
            false,
            None,
            None,
            TurnOrigin::SubTurn,
            super::AgentRunOverrides::default(),
        )
        .await;

        local_server.abort();
        cloud_server.abort();

        assert!(
            result.is_err(),
            "the turn should surface the local failure instead of escaping to cloud"
        );
        assert_eq!(
            local_calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the local provider should receive the initial call and the post-switch failure"
        );
        assert_eq!(
            cloud_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a rebuild after an accepted local switch must keep configured cloud fallback outside the never-policy boundary"
        );
    }

    /// `build_hardware_context` must forward the caller's TurnMeta onto the
    /// RagRetrieve event it emits. Prior review flagged that RagRetrieve
    /// correlation had no executing assertion anywhere.
    #[test]
    fn build_hardware_context_forwards_turn_meta() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("datasheets");
        std::fs::create_dir_all(&base).unwrap();
        let content = r#"# Test Board
## Pin Aliases
red_led: 13
## GPIO
Pin 13: LED
"#;
        std::fs::write(base.join("test-board.md"), content).unwrap();
        let rag = crate::rag::HardwareRag::load(tmp.path(), "datasheets").unwrap();
        let boards = vec!["test-board".to_string()];
        let observer = CapturingObserver::default();

        let _ = build_hardware_context(
            &rag,
            &observer,
            "led",
            &boards,
            5,
            TurnMeta {
                parent_agent_alias: None,
                agent_alias: Some("coder"),
                turn_id: "turn-7",
                channel_name: "daemon",
            },
        );

        let events = observer.events.lock();
        match events
            .iter()
            .find(|e| matches!(e, ObserverEvent::RagRetrieve { .. }))
            .expect("build_hardware_context must emit RagRetrieve")
        {
            ObserverEvent::RagRetrieve {
                turn_id,
                channel,
                agent_alias,
                ..
            } => {
                assert_eq!(turn_id.as_deref(), Some("turn-7"));
                assert_eq!(channel.as_deref(), Some("daemon"));
                assert_eq!(agent_alias.as_deref(), Some("coder"));
            }
            _ => unreachable!(),
        }
    }

    /// `read_capped_line` returns a full line and [`CappedLine::Line`]
    /// when the input is under the cap. EOF with no bytes returns
    /// [`CappedLine::Eof`]. Regression guard for the happy path.
    #[test]
    fn read_capped_line_returns_full_line_under_cap() {
        let mut cursor = std::io::Cursor::new(b"hello\n".to_vec());
        match read_capped_line(&mut cursor, 1024).unwrap() {
            CappedLine::Line(line) => assert_eq!(line, "hello"),
            other => panic!("expected Line, got {other:?}"),
        }

        // EOF without any bytes.
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
        assert!(matches!(
            read_capped_line(&mut cursor, 1024).unwrap(),
            CappedLine::Eof
        ));

        // EOF with bytes but no trailing newline.
        let mut cursor = std::io::Cursor::new(b"no newline at eof".to_vec());
        match read_capped_line(&mut cursor, 1024).unwrap() {
            CappedLine::Line(line) => assert_eq!(line, "no newline at eof"),
            other => panic!("expected Line, got {other:?}"),
        }
    }

    #[test]
    fn read_capped_line_truncates_at_cap() {
        let cap = 64usize;

        // A line that exceeds the cap and ends with a newline.
        let mut input = vec![b'a'; cap + 100];
        input.push(b'\n');
        assert!(matches!(
            read_capped_line(&mut std::io::Cursor::new(input), cap).unwrap(),
            CappedLine::Truncated
        ));

        // A line that exceeds the cap with no newline.
        let input = vec![b'a'; cap + 100];
        assert!(matches!(
            read_capped_line(&mut std::io::Cursor::new(input), cap).unwrap(),
            CappedLine::Truncated
        ));
    }

    #[test]
    fn read_capped_line_truncates_inside_multibyte_chars_safely() {
        // "🦀" is 4 bytes; cap of 5 will land mid-codepoint.
        let cap = 5usize;
        let input = "🦀".repeat(10);
        let bytes = input.as_bytes();
        assert!(matches!(
            read_capped_line(&mut std::io::Cursor::new(bytes.to_vec()), cap).unwrap(),
            CappedLine::Truncated
        ));
    }

    #[test]
    fn read_capped_line_at_exact_cap_is_not_truncated() {
        let cap = 8usize;
        let input: Vec<u8> = vec![b'x'; cap];
        match read_capped_line(&mut std::io::Cursor::new(input), cap).unwrap() {
            CappedLine::Line(line) => {
                assert_eq!(line.len(), cap);
            }
            other => panic!("expected Line, got {other:?}"),
        }
    }

    #[test]
    fn read_capped_line_drains_truncated_line_remainder() {
        let cap = 8usize;
        // One oversized line + one normal line.
        let oversized_line = vec![b'a'; cap * 3];
        let second_line = b"short\n";
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(&oversized_line);
        input.push(b'\n');
        input.extend_from_slice(second_line);

        let mut cursor = std::io::Cursor::new(input);

        // First call: should cap and drain the rest of the line.
        assert!(matches!(
            read_capped_line(&mut cursor, cap).unwrap(),
            CappedLine::Truncated
        ));

        // Second call: should see the second line, not more 'a's.
        match read_capped_line(&mut cursor, cap).unwrap() {
            CappedLine::Line(line) => assert_eq!(line, "short"),
            other => panic!("expected Line, got {other:?}"),
        }
    }

    #[test]
    fn read_capped_line_drain_does_not_eat_next_line() {
        let cap = 8usize;
        // Oversized line (no trailing \n in mid-data), then a line
        // right up to the cap.
        let oversized = vec![b'x'; cap * 2];
        let second: Vec<u8> = vec![b'y'; cap]; // exactly 'cap' bytes, no \n
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(&oversized);
        input.push(b'\n');
        input.extend_from_slice(&second);
        // The second line has no trailing \n — it is the last line
        // before EOF.

        let mut cursor = std::io::Cursor::new(input);

        assert!(matches!(
            read_capped_line(&mut cursor, cap).unwrap(),
            CappedLine::Truncated
        ));

        match read_capped_line(&mut cursor, cap).unwrap() {
            CappedLine::Line(line) => {
                assert_eq!(line.len(), second.len());
                assert_eq!(line.as_bytes(), &second);
            }
            other => panic!("expected Line, got {other:?}"),
        }
    }

    #[test]
    fn read_capped_line_bounded_drain_preserves_next_line() {
        let cap = 64usize;
        let oversized = vec![b'z'; cap * 100];
        let next = b"next-line\n";
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(&oversized);
        input.push(b'\n');
        input.extend_from_slice(next);

        let mut cursor = std::io::Cursor::new(input);

        assert!(matches!(
            read_capped_line(&mut cursor, cap).unwrap(),
            CappedLine::Truncated
        ));

        match read_capped_line(&mut cursor, cap).unwrap() {
            CappedLine::Line(line) => assert_eq!(line, "next-line"),
            other => panic!("expected Line, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod capability_entry_point_tests {
    use crate::composition::test_support::{
        NoTools, RecordingMemory, RecordingProviders, STUB_REPLY, SeenProviderRequest,
        recording_capabilities,
    };
    use std::sync::Arc;
    use zeroclaw_api::ingress::TurnOrigin;
    use zeroclaw_api::principal::PrincipalId;
    use zeroclaw_config::schema::{
        AliasedAgentConfig, Config, ModelProviderConfig, OpenAIModelProviderConfig,
        RiskProfileConfig,
    };

    /// The shared turn loop resolves an image turn's vision route through the
    /// turn's supplied source, for its principal, and stops at a refusal
    /// rather than building the configured (unreachable) route from config.
    #[tokio::test]
    async fn process_message_asks_the_supplied_source_for_the_vision_route() {
        use crate::composition::test_support::{
            IMAGE_TURN, VISION_REFUSAL, VisionRouteProviders, capabilities_with_providers,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config
            .risk_profiles
            .insert("test-profile".to_string(), RiskProfileConfig::default());
        for (alias, model) in [("fast", "gpt-4o-mini"), ("vision", "gpt-4o")] {
            config.providers.models.openai.insert(
                alias.to_string(),
                OpenAIModelProviderConfig {
                    base: ModelProviderConfig {
                        model: Some(model.to_string()),
                        // Unroutable: only the supplied source can answer.
                        uri: Some("http://127.0.0.1:9".to_string()),
                        ..Default::default()
                    },
                },
            );
        }
        config.multimodal.vision_model_provider = Some("openai.vision".to_string());
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.fast".into(),
                risk_profile: "test-profile".into(),
                ..Default::default()
            },
        );
        let providers = Arc::new(VisionRouteProviders::refusing());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-vision");

        let error = super::process_message_with_capabilities(
            Arc::new(config),
            capabilities_with_providers(Arc::clone(&providers) as _),
            Some(principal.clone()),
            "test-agent",
            IMAGE_TURN,
            None,
            TurnOrigin::SubTurn,
            None,
        )
        .await
        .expect_err("the source refuses the vision route");

        assert!(
            format!("{error:#}").contains(VISION_REFUSAL),
            "the source's refusal reaches the caller: {error:#}"
        );
        let vision = providers.vision.lock();
        assert!(
            !vision.is_empty(),
            "the vision route is asked of the source"
        );
        for request in vision.iter() {
            assert_eq!(
                request,
                &SeenProviderRequest {
                    agent_alias: "test-agent".into(),
                    provider_ref: Some("openai.vision".into()),
                    model: Some("gpt-4o".into()),
                    principal: Some(principal.clone()),
                }
            );
        }
    }

    #[tokio::test]
    async fn process_message_serves_the_turn_from_the_supplied_provider_for_the_principal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".to_string();
        config.memory.auto_save = false;
        config
            .risk_profiles
            .insert("test-profile".to_string(), RiskProfileConfig::default());
        config.providers.models.openai.insert(
            "fast".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o-mini".to_string()),
                    // Unroutable: only the supplied provider can answer.
                    uri: Some("http://127.0.0.1:9".to_string()),
                    ..Default::default()
                },
            },
        );
        config.agents.insert(
            "test-agent".to_string(),
            AliasedAgentConfig {
                model_provider: "openai.fast".into(),
                risk_profile: "test-profile".into(),
                ..Default::default()
            },
        );
        config.sop.sops_dir = Some(tmp.path().join("sops").display().to_string());
        let sop_state = config.data_dir.join("sop");
        assert!(!sop_state.exists());
        let providers = Arc::new(RecordingProviders::default());
        let memory = Arc::new(RecordingMemory::default());
        let principal = PrincipalId::for_oidc("https://issuer.example", "subject-2");

        let reply = super::process_message_with_capabilities(
            Arc::new(config),
            recording_capabilities(
                Arc::clone(&providers),
                Arc::clone(&memory),
                Arc::new(NoTools),
            ),
            Some(principal.clone()),
            "test-agent",
            "hello",
            None,
            TurnOrigin::SubTurn,
            None,
        )
        .await
        .expect("the turn completes on the supplied provider");

        assert!(reply.contains(STUB_REPLY), "unexpected reply: {reply}");
        assert!(
            !sop_state.exists(),
            "SuppliedOnly process_message must not construct a native SOP run store"
        );
        assert_eq!(
            *providers.seen.lock(),
            vec![SeenProviderRequest {
                agent_alias: "test-agent".into(),
                provider_ref: None,
                model: Some("gpt-4o-mini".into()),
                principal: Some(principal),
            }]
        );
        assert!(
            memory
                .agents
                .lock()
                .iter()
                .any(|alias| alias == "test-agent")
        );
    }

    const SWITCH_AGENT: &str = "supplied-cli-switch-agent";
    const START_REF: &str = "openai.initial";
    const START_MODEL: &str = "initial-model";
    const SWITCH_REF: &str = "openai.switched";
    const SWITCH_MODEL: &str = "switched-model";
    const SWITCH_REPLY: &str = "distinct supplied switch reply";
    const SWITCH_REFUSAL: &str = "supplied CLI switch refused";
    const STARTUP_REUSED: &str = "startup source was reused for a switch";
    const SWITCH_CHILD: &str =
        "agent::loop_::capability_entry_point_tests::supplied_cli_switch_child";
    const SWITCH_CASE_ENV: &str = "ZEROCLAW_TEST_SUPPLIED_CLI_SWITCH_CASE";

    #[derive(Default)]
    struct SwitchSeen {
        startup: std::sync::Mutex<Vec<SeenProviderRequest>>,
        switches: std::sync::Mutex<Vec<SeenProviderRequest>>,
        chats: std::sync::Mutex<Vec<(bool, String)>>,
        context_windows: std::sync::Mutex<Vec<usize>>,
    }

    struct SwitchSource {
        seen: Arc<SwitchSeen>,
        refuse: bool,
    }

    fn switch_request(request: &crate::composition::ProviderRequest<'_>) -> SeenProviderRequest {
        SeenProviderRequest {
            agent_alias: request.agent_alias.to_owned(),
            provider_ref: request.provider_ref.map(str::to_owned),
            model: request.model.map(str::to_owned),
            principal: request.principal.cloned(),
        }
    }

    impl crate::composition::ProviderSource for SwitchSource {
        fn model_provider(
            &self,
            request: &crate::composition::ProviderRequest<'_>,
        ) -> anyhow::Result<Arc<dyn zeroclaw_api::model_provider::ModelProvider>> {
            let mut startup = self.seen.startup.lock().unwrap();
            startup.push(switch_request(request));
            if startup.len() != 1
                || request.provider_ref != Some(START_REF)
                || request.model != Some(START_MODEL)
            {
                anyhow::bail!(STARTUP_REUSED);
            }
            self.seen.context_windows.lock().unwrap().push(
                request
                    .config
                    .resolved_context_limits_for_route(request.agent_alias, START_REF, START_MODEL)
                    .model_context_window,
            );
            Ok(Arc::new(SwitchProvider {
                switched: false,
                seen: self.seen.clone(),
            }))
        }

        fn switched_model_provider(
            &self,
            request: &crate::composition::ProviderRequest<'_>,
        ) -> anyhow::Result<Arc<dyn zeroclaw_api::model_provider::ModelProvider>> {
            self.seen
                .switches
                .lock()
                .unwrap()
                .push(switch_request(request));
            self.seen.context_windows.lock().unwrap().push(
                request
                    .config
                    .resolved_context_limits_for_route(
                        request.agent_alias,
                        request.provider_ref.expect("explicit switch target"),
                        request.model.expect("explicit switch model"),
                    )
                    .model_context_window,
            );
            if self.refuse {
                anyhow::bail!(SWITCH_REFUSAL);
            }
            Ok(Arc::new(SwitchProvider {
                switched: true,
                seen: self.seen.clone(),
            }))
        }
    }

    struct SwitchProvider {
        switched: bool,
        seen: Arc<SwitchSeen>,
    }

    impl zeroclaw_api::attribution::Attributable for SwitchProvider {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            use zeroclaw_api::attribution::{ModelProviderKind, ProviderKind, Role};
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }
        fn alias(&self) -> &str {
            if self.switched {
                "supplied-switched"
            } else {
                "supplied-initial"
            }
        }
    }

    #[async_trait::async_trait]
    impl zeroclaw_api::model_provider::ModelProvider for SwitchProvider {
        fn capabilities(&self) -> zeroclaw_api::model_provider::ProviderCapabilities {
            zeroclaw_api::model_provider::ProviderCapabilities {
                native_tool_calling: true,
                ..Default::default()
            }
        }

        async fn chat_with_system(
            &self,
            _system: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unexpected unstructured chat in CLI switch control")
        }

        async fn chat(
            &self,
            request: zeroclaw_api::model_provider::ChatRequest<'_>,
            model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<zeroclaw_api::model_provider::ChatResponse> {
            use zeroclaw_api::model_provider::{ChatResponse, ToolCall};
            {
                let mut chats = self.seen.chats.lock().unwrap();
                assert_eq!(
                    chats.len(),
                    usize::from(self.switched),
                    "unexpected provider retry"
                );
                chats.push((self.switched, model.to_owned()));
            }
            if self.switched {
                assert_eq!(model, SWITCH_MODEL);
                Ok(ChatResponse {
                    text: Some(SWITCH_REPLY.into()),
                    tool_calls: vec![],
                    usage: None,
                    reasoning_content: None,
                })
            } else {
                assert_eq!(model, START_MODEL);
                let tools = request
                    .tools
                    .expect("the actual native tool must be advertised");
                assert_eq!(tools.len(), 1);
                assert_eq!(tools[0].name, "model_switch");
                Ok(ChatResponse {
                    text: None,
                    tool_calls: vec![ToolCall {
                        id: "supplied-cli-switch-call".into(),
                        name: "model_switch".into(),
                        arguments: serde_json::json!({
                            "action": "set", "model_provider": SWITCH_REF, "model": SWITCH_MODEL,
                        })
                        .to_string(),
                        extra_content: None,
                    }],
                    usage: None,
                    reasoning_content: None,
                })
            }
        }
    }

    #[derive(Default)]
    struct SwitchObserver(std::sync::Mutex<Vec<zeroclaw_api::observability_traits::ObserverEvent>>);

    impl zeroclaw_api::observability_traits::Observer for SwitchObserver {
        fn record_event(&self, event: &zeroclaw_api::observability_traits::ObserverEvent) {
            self.0.lock().unwrap().push(event.clone());
        }
        fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}
        fn name(&self) -> &str {
            "supplied-cli-switch-control"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    struct SwitchCli(Arc<std::sync::Mutex<Vec<String>>>);

    struct SwitchChannels(Arc<std::sync::Mutex<Vec<String>>>);

    impl crate::composition::ChannelSource for SwitchChannels {
        fn channel(&self, alias: &str) -> Option<Arc<dyn zeroclaw_api::channel::Channel>> {
            (alias == "cli").then(|| {
                Arc::new(SwitchCli(self.0.clone())) as Arc<dyn zeroclaw_api::channel::Channel>
            })
        }
    }

    impl zeroclaw_api::attribution::Attributable for SwitchCli {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            use zeroclaw_api::attribution::{ChannelKind, Role};
            Role::Channel(ChannelKind::Cli)
        }
        fn alias(&self) -> &str {
            "cli"
        }
    }

    #[async_trait::async_trait]
    impl zeroclaw_api::channel::Channel for SwitchCli {
        fn name(&self) -> &str {
            "cli"
        }
        async fn send(&self, message: &zeroclaw_api::channel::SendMessage) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(message.content.clone());
            println!("{}", message.content);
            Ok(())
        }
        async fn listen(
            &self,
            _tx: tokio::sync::mpsc::Sender<zeroclaw_api::channel::ChannelMessage>,
        ) -> anyhow::Result<()> {
            panic!("the agent loop must read the child's actual stdin")
        }
    }

    async fn switch_endpoint_probe(
        endpoint: &crate::composition::test_support::CountingEndpoint,
        expected: usize,
    ) {
        use tokio::io::AsyncReadExt as _;

        assert_eq!(
            endpoint.connections(),
            expected - 1,
            "unexpected configured-provider connection before probe"
        );
        let address = endpoint
            .url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let mut probe = tokio::net::TcpStream::connect(address).await.unwrap();
            let mut acknowledgment = [0_u8; 1];
            assert_eq!(
                probe.read(&mut acknowledgment).await.unwrap(),
                0,
                "counting endpoint must close its accepted probe"
            );
        })
        .await
        .expect("the independent sentinel probe must be accepted");
        assert_eq!(
            endpoint.connections(),
            expected,
            "unexpected configured-provider connection"
        );
    }

    async fn exercise_cli_switch(interactive: bool, refuse: bool) {
        use crate::composition::test_support::{capabilities_with_providers, counting_endpoint};
        use zeroclaw_api::observability_traits::ObserverEvent;

        let endpoint = counting_endpoint().await;
        switch_endpoint_probe(&endpoint, 1).await;
        let tmp = tempfile::TempDir::new().unwrap();
        let mut config = Config {
            data_dir: tmp.path().join("data"),
            config_path: tmp.path().join("config.toml"),
            ..Default::default()
        };
        config.memory.backend = "none".into();
        config.memory.auto_save = false;
        config.plugins.enabled = false;
        config.plugins.auto_discover = false;
        config.mcp.enabled = false;
        config.skills.skill_creation.enabled = false;
        config.risk_profiles.insert(
            "switch-control".into(),
            RiskProfileConfig {
                allowed_tools: vec!["model_switch".into()],
                auto_approve: vec!["model_switch".into()],
                ..Default::default()
            },
        );
        config.runtime_profiles.insert(
            "switch-control".into(),
            zeroclaw_config::schema::RuntimeProfileConfig {
                deferred_builtin_tools: false,
                ..Default::default()
            },
        );
        for (alias, model, window) in [
            ("initial", START_MODEL, 64_000),
            ("switched", SWITCH_MODEL, 128_000),
        ] {
            config.providers.models.openai.insert(
                alias.into(),
                OpenAIModelProviderConfig {
                    base: ModelProviderConfig {
                        model: Some(model.into()),
                        uri: Some(endpoint.url.clone()),
                        api_key: Some("synthetic-switch-control".into()),
                        context_window: Some(window),
                        ..Default::default()
                    },
                },
            );
        }
        config.agents.insert(
            SWITCH_AGENT.into(),
            AliasedAgentConfig {
                model_provider: START_REF.into(),
                risk_profile: "switch-control".into(),
                runtime_profile: "switch-control".into(),
                ..Default::default()
            },
        );
        let principal = PrincipalId::for_oidc("https://issuer.example", "cli-switch-control");
        let source = Arc::new(SwitchSource {
            seen: Arc::new(SwitchSeen::default()),
            refuse,
        });
        let observer = Arc::new(SwitchObserver::default());
        let mut capabilities = capabilities_with_providers(source.clone());
        capabilities.observer = observer.clone();
        let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
        let channel_messages = sent.clone();
        capabilities.tools = Arc::new(crate::composition::defaults::NoSuppliedTools);
        capabilities.channels = Arc::new(SwitchChannels(sent.clone()));
        config.tools.optional = vec!["model_switch".into()];
        assert!(super::CLI_CHANNEL_FN.get().is_none());
        super::register_cli_channel_fn(Box::new(move || {
            Box::new(SwitchCli(channel_messages.clone()))
        }));
        let result = super::run_with_capabilities(
            config,
            capabilities,
            Some(principal.clone()),
            SWITCH_AGENT,
            (!interactive).then(|| "please switch models".to_owned()),
            None,
            None,
            None,
            Vec::new(),
            true,
            None,
            Some(vec!["model_switch".into()]),
            TurnOrigin::Interactive,
            super::AgentRunOverrides::default(),
        )
        .await;
        // A second independently accepted probe fences the zero-production-attempt assertion.
        switch_endpoint_probe(&endpoint, 2).await;
        let events = observer.0.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, ObserverEvent::ToolCall {
            tool, success: true, agent_alias, ..
        } if tool == "model_switch" && agent_alias.as_deref() == Some(SWITCH_AGENT)))
                .count(),
            1
        );
        println!("SUPPLIED_CLI_SWITCH_TOOL_COMPLETED");
        if refuse {
            let error =
                result.expect_err("the supplied switch source must refuse the actual CLI turn");
            assert!(
                error
                    .chain()
                    .any(|cause| cause.to_string() == SWITCH_REFUSAL),
                "{error:#}"
            );
        } else {
            assert_eq!(
                result.expect("the distinct supplied provider must serve the switched turn"),
                SWITCH_REPLY
            );
        }
        assert!(
            sent.lock().unwrap().is_empty(),
            "CLI response must use actual stdout"
        );
        assert_eq!(
            *source.seen.startup.lock().unwrap(),
            vec![SeenProviderRequest {
                agent_alias: SWITCH_AGENT.into(),
                provider_ref: Some(START_REF.into()),
                model: Some(START_MODEL.into()),
                principal: Some(principal.clone()),
            }]
        );
        assert_eq!(
            *source.seen.switches.lock().unwrap(),
            vec![SeenProviderRequest {
                agent_alias: SWITCH_AGENT.into(),
                provider_ref: Some(SWITCH_REF.into()),
                model: Some(SWITCH_MODEL.into()),
                principal: Some(principal),
            }]
        );
        let expected_chats: Vec<(bool, String)> = if refuse {
            vec![(false, START_MODEL.into())]
        } else {
            vec![(false, START_MODEL.into()), (true, SWITCH_MODEL.into())]
        };
        assert_eq!(*source.seen.chats.lock().unwrap(), expected_chats);
        assert_eq!(
            *source.seen.context_windows.lock().unwrap(),
            vec![64_000, 128_000]
        );
        let brackets: Vec<_> = events.iter().filter(|e| matches!(e,
            ObserverEvent::AgentStart { agent_alias, .. } | ObserverEvent::AgentEnd { agent_alias, .. }
            if agent_alias.as_deref() == Some(SWITCH_AGENT))).collect();
        assert_eq!(brackets.len(), 2, "{events:?}");
        assert!(matches!(brackets[0], ObserverEvent::AgentStart { .. }));
        match brackets[1] {
            ObserverEvent::AgentEnd {
                model_provider,
                model,
                ..
            } => {
                assert_eq!(model_provider, if refuse { START_REF } else { SWITCH_REF });
                assert_eq!(model, if refuse { START_MODEL } else { SWITCH_MODEL });
            }
            event => panic!("unbalanced CLI switch lifecycle: {event:?}"),
        }
    }

    // Only this explicitly selected child registers the process-global CLI factory.
    #[test]
    #[ignore = "private same-executable fixture, invoked by the six parent controls"]
    fn supplied_cli_switch_child() {
        let case = std::env::var(SWITCH_CASE_ENV).expect("explicit private CLI switch case");
        if matches!(case.as_str(), "no-channel" | "config-backed-channel") {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(15), async {
                    let tmp = tempfile::TempDir::new().unwrap();
                    let mut config = Config {
                        data_dir: tmp.path().join("data"),
                        config_path: tmp.path().join("config.toml"),
                        ..Default::default()
                    };
                    config.memory.auto_save = false;
                    config.sop.sops_dir = Some(tmp.path().join("sops").display().to_string());
                    let sop_state = config.data_dir.join("sop");
                    assert!(!sop_state.exists());
                    config
                        .risk_profiles
                        .insert("no-channel".into(), RiskProfileConfig::default());
                    config.providers.models.openai.insert(
                        "initial".into(),
                        OpenAIModelProviderConfig {
                            base: ModelProviderConfig {
                                model: Some(START_MODEL.into()),
                                ..Default::default()
                            },
                        },
                    );
                    config.agents.insert(
                        SWITCH_AGENT.into(),
                        AliasedAgentConfig {
                            model_provider: START_REF.into(),
                            risk_profile: "no-channel".into(),
                            ..Default::default()
                        },
                    );
                    let factory_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
                    let observed = factory_calls.clone();
                    assert!(super::CLI_CHANNEL_FN.get().is_none());
                    super::register_cli_channel_fn(Box::new(move || {
                        observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Box::new(SwitchCli(Default::default()))
                    }));
                    let providers = Arc::new(RecordingProviders::default());
                    let mut caps = recording_capabilities(
                        providers.clone(),
                        Arc::new(RecordingMemory::default()),
                        Arc::new(NoTools),
                    );
                    let observer = Arc::new(SwitchObserver::default());
                    caps.observer = observer.clone();
                    if case == "config-backed-channel" {
                        caps.channels = Arc::new(crate::composition::defaults::NoOutboundChannels);
                    }
                    let result = super::run_with_capabilities(
                        config,
                        caps,
                        None,
                        SWITCH_AGENT,
                        None,
                        None,
                        None,
                        None,
                        Vec::new(),
                        true,
                        None,
                        None,
                        TurnOrigin::Interactive,
                        super::AgentRunOverrides::default(),
                    )
                    .await;
                    if case == "config-backed-channel" {
                        assert_eq!(
                            result.expect("the config-backed CLI serves the turn"),
                            STUB_REPLY
                        );
                        assert_eq!(factory_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
                        let events = observer.0.lock().unwrap();
                        assert_eq!(
                            events
                                .iter()
                                .filter(|event| matches!(event,
                            zeroclaw_api::observability_traits::ObserverEvent::LlmResponse {
                                success: true, agent_alias: Some(alias), ..
                            } if alias == SWITCH_AGENT))
                                .count(),
                            1,
                            "exactly one served turn"
                        );
                        println!("CONFIG_BACKED_CLI_ONE_FACTORY_ONE_TURN");
                    } else {
                        let error = result.expect_err(
                            "NoChannels is authoritative even with a registered factory",
                        );
                        assert_eq!(
                            error.to_string(),
                            crate::i18n::get_required_cli_string(
                                "cli-agent-error-channel-unavailable"
                            )
                        );
                        assert_eq!(factory_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
                        println!("SUPPLIED_CLI_NO_CHANNEL_REFUSED");
                    }
                    assert_eq!(
                        providers.seen.lock().len(),
                        1,
                        "the real CLI reached its channel boundary after provider setup"
                    );
                    assert!(
                        !sop_state.exists(),
                        "SuppliedOnly run must not construct a native SOP run store"
                    );
                })
                .await
                .expect("bounded actual channel refusal");
            });
            println!("SUPPLIED_CLI_SWITCH_PASSED:{case}");
            return;
        }
        let (interactive, refuse) = match case.as_str() {
            "one-shot-serve" => (false, false),
            "one-shot-refuse" => (false, true),
            "interactive-serve" => (true, false),
            "interactive-refuse" => (true, true),
            _ => panic!("unknown private CLI switch case"),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(15),
                exercise_cli_switch(interactive, refuse),
            )
            .await
            .expect("bounded actual CLI switch case");
        });
        println!("SUPPLIED_CLI_SWITCH_PASSED:{case}");
    }

    struct SwitchChild {
        child: std::process::Child,
        reaped: bool,
    }

    impl SwitchChild {
        fn wait_until(&mut self, deadline: std::time::Instant) -> Option<std::process::ExitStatus> {
            loop {
                if let Some(status) = self.child.try_wait().expect("poll owned switch child") {
                    self.reaped = true;
                    return Some(status);
                }
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }

    impl Drop for SwitchChild {
        fn drop(&mut self) {
            if !self.reaped {
                // A direct Child remains unreaped here; never signal a stored numeric PID/group.
                match self.child.try_wait() {
                    Ok(Some(_)) => {
                        self.reaped = true;
                        return;
                    }
                    Ok(None) => {}
                    Err(_) => return, // Uncertain waitability never authorizes a signal.
                }
                let _ = self.child.kill();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
                while std::time::Instant::now() < deadline {
                    if let Ok(Some(_)) = self.child.try_wait() {
                        self.reaped = true;
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            }
        }
    }

    fn switch_child_output(
        reader: impl std::io::Read + Send + 'static,
    ) -> (
        std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::Read as _;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = reader.take(65_537).read_to_end(&mut bytes).and_then(|_| {
                if bytes.len() > 65_536 {
                    Err(std::io::Error::other(
                        "CLI switch child output exceeded its cap",
                    ))
                } else {
                    Ok(bytes)
                }
            });
            let _ = tx.send(result);
        });
        (rx, handle)
    }

    fn run_switch_child(case: &str) {
        use std::io::Write as _;
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                SWITCH_CHILD,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(SWITCH_CASE_ENV, case)
            .env_remove("ZEROCLAW_OPEN_SKILLS_ENABLED")
            .env_remove("ZEROCLAW_OPEN_SKILLS_DIR")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut owned = SwitchChild {
            child: command.spawn().unwrap(),
            reaped: false,
        };
        let (stdout, out_thread) = switch_child_output(owned.child.stdout.take().unwrap());
        let (stderr, err_thread) = switch_child_output(owned.child.stderr.take().unwrap());
        let mut input = owned.child.stdin.take().unwrap();
        let _ = input.write_all(b"please switch models\n");
        drop(input); // EOF is delivered through the real child's stdin, without fd mutation.
        let status = owned
            .wait_until(std::time::Instant::now() + std::time::Duration::from_secs(30))
            .expect("actual CLI switch child exceeded the parent deadline");
        let output = stdout
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap();
        let errors = stderr
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .unwrap();
        out_thread.join().unwrap();
        err_thread.join().unwrap();
        let output = String::from_utf8(output).unwrap();
        let errors = String::from_utf8(errors).unwrap();
        assert!(status.success(), "{case}: {status}\n{output}\n{errors}");
        assert_eq!(
            output.matches("SUPPLIED_CLI_SWITCH_TOOL_COMPLETED").count(),
            usize::from(!matches!(case, "no-channel" | "config-backed-channel"))
        );
        assert_eq!(
            output.matches("SUPPLIED_CLI_NO_CHANNEL_REFUSED").count(),
            usize::from(case == "no-channel")
        );
        assert_eq!(
            output
                .matches("CONFIG_BACKED_CLI_ONE_FACTORY_ONE_TURN")
                .count(),
            usize::from(case == "config-backed-channel")
        );
        assert_eq!(
            output.matches(STUB_REPLY).count(),
            usize::from(case == "config-backed-channel"),
            "the real CLI prints the one served response: {output}"
        );
        assert_eq!(
            output
                .matches(&format!("SUPPLIED_CLI_SWITCH_PASSED:{case}"))
                .count(),
            1
        );
        assert!(
            output.contains("1 passed; 0 failed"),
            "private fixture must actually execute: {output}"
        );
        assert_eq!(
            output.contains(SWITCH_REPLY),
            case.ends_with("-serve"),
            "{output}"
        );
    }

    #[test]
    fn run_supplied_one_shot_switch_uses_switch_source() {
        run_switch_child("one-shot-serve");
    }

    #[test]
    fn run_supplied_no_channels_refuses_without_global_factory_fallback() {
        run_switch_child("no-channel");
    }

    #[test]
    fn run_config_backed_cli_channel_factory_serves_exactly_one_turn() {
        run_switch_child("config-backed-channel");
    }

    #[test]
    fn run_supplied_one_shot_switch_refusal_has_no_startup_fallback() {
        run_switch_child("one-shot-refuse");
    }

    #[test]
    fn run_supplied_interactive_switch_uses_switch_source() {
        run_switch_child("interactive-serve");
    }

    #[test]
    fn run_supplied_interactive_switch_refusal_has_no_startup_fallback() {
        run_switch_child("interactive-refuse");
    }
}

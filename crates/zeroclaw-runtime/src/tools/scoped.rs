//! `ScopedToolRegistry` - the one gated seam that mints the per-agent tool set.
//!
//! Assembly applies peripherals, built-in policy, ACP memory stripping, MCP
//! scope and policy, capability tools, pinned resources, and skills in that
//! order. This is the only production construction path: the engine's
//! turn-entry carriers (`ResolvedIo` / `ResolvedAgentExecution`), `Agent`, and
//! the channel runtime context all store the sealed type, so an unscoped
//! registry cannot reach a turn without going through [`ScopedToolRegistry::assemble`].

use std::collections::HashSet;
use std::sync::Arc;

use zeroclaw_api::runtime_traits::RuntimeAdapter;
use zeroclaw_config::policy::SecurityPolicy;
use zeroclaw_config::schema::Config;

use crate::agent::loop_::{
    append_pinned_mcp_section, eager_mcp_tool_allowed, load_peripheral_tools,
    mcp_allowed_tool_count, mcp_tool_access_policy, preactivate_always_filter_groups,
    register_eager_mcp_tool_if_allowed,
};
use crate::composition::RegistryConstruction;
use crate::skills::Skill;
use crate::tools::skill_tool::{PreparedSkill, PreparedSkillBuiltin, SlotId, TargetRef};
use crate::tools::{
    self, ActivatedToolSet, AllToolsResult, DelegateParentToolsHandle, PerToolChannelHandle, Tool,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryOrigin {
    Native,
    Supplied,
}

// Stable positions survive every filter until the one final emission. Only the
// concrete pipeline is kept after an outer filter: skills historically resolve
// it through a separate context even when it is not a top-level callable.
struct BuildEntry {
    value: Option<BuildSlot>,
    top_level: bool,
    origin: EntryOrigin,
    native_memory: Option<Arc<tools::NativeMemoryOrigin>>,
}

enum BuildSlot {
    Ready(Arc<dyn Tool>),
    Pipeline(tools::PipelineTool),
    Elevated {
        prepared: PreparedSkillBuiltin,
        target: TargetRef,
    },
}

impl BuildSlot {
    fn name(&self) -> &str {
        match self {
            Self::Ready(tool) => tool.name(),
            Self::Pipeline(tool) => tool.name(),
            Self::Elevated { prepared, .. } => &prepared.tool_name,
        }
    }

    fn spec(&self) -> zeroclaw_api::tool::ToolSpec {
        match self {
            Self::Ready(tool) => tool.spec(),
            Self::Pipeline(tool) => tool.spec(),
            Self::Elevated { prepared, .. } => prepared.spec(),
        }
    }
}

/// A source tool lost its name to a native tool. `kept` names the native owner.
fn log_retired_source_tool(name: &str, kept: &str) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({"tool": name, "kept": kept})),
        "tool source supplied a tool whose name a native tool takes; keeping the native tool"
    );
}

fn is_guest(tool: &dyn Tool) -> bool {
    matches!(
        tool.role(),
        zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::WasmPlugin)
    )
}

fn is_search_guest(tool: &dyn Tool) -> bool {
    is_guest(tool) && tool.name() == tools::ToolSearchTool::NAME
}

struct BuildRegistry {
    entries: Vec<BuildEntry>,
}

impl BuildRegistry {
    fn push(&mut self, value: BuildSlot) -> SlotId {
        let id = SlotId(self.entries.len());
        self.entries.push(BuildEntry {
            value: Some(value),
            top_level: true,
            origin: EntryOrigin::Native,
            native_memory: None,
        });
        id
    }

    fn push_ready(&mut self, tool: Box<dyn Tool>) {
        self.push(BuildSlot::Ready(Arc::from(tool)));
    }

    /// Drops source tools whose names `names` takes, logging each one with
    /// the native owner that keeps the name.
    fn retire_supplied_names(&mut self, names: &HashSet<String>, kept: &str) {
        for entry in &mut self.entries {
            if entry.origin == EntryOrigin::Supplied
                && entry
                    .value
                    .as_ref()
                    .is_some_and(|tool| names.contains(tool.name()))
            {
                if let Some(tool) = entry.value.take() {
                    log_retired_source_tool(tool.name(), kept);
                }
                entry.top_level = false;
            }
        }
    }

    fn iter(&self) -> impl Iterator<Item = (SlotId, &BuildSlot)> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .value
                    .as_ref()
                    .filter(|_| entry.top_level)
                    .map(|value| (SlotId(index), value))
            })
    }

    fn len(&self) -> usize {
        self.iter().count()
    }

    fn retain(&mut self, mut keep: impl FnMut(&BuildSlot) -> bool) {
        for entry in &mut self.entries {
            if entry.top_level && entry.value.as_ref().is_some_and(|value| !keep(value)) {
                entry.top_level = false;
                if !matches!(entry.value.as_ref(), Some(BuildSlot::Pipeline(_))) {
                    entry.value = None;
                }
            }
        }
    }

    fn register_mcp(
        &mut self,
        wrapper: Arc<dyn Tool>,
        delegate_handle: Option<&DelegateParentToolsHandle>,
        policy: Option<&zeroclaw_tools::tool_search::ToolAccessPolicy>,
    ) -> bool {
        let mut added = Vec::new();
        let registered =
            register_eager_mcp_tool_if_allowed(wrapper, &mut added, delegate_handle, policy);
        for tool in added {
            self.push_ready(tool);
        }
        registered
    }

    /// Called only after an actual native creator succeeds. No native helper
    /// is inserted into the nested views that never originally contained it.
    fn claim_search(
        &mut self,
        unfiltered: &mut Vec<Arc<dyn Tool>>,
        context: &mut Vec<Arc<dyn Tool>>,
        delegate_handle: Option<&DelegateParentToolsHandle>,
        origins: &tools::NativeMemoryOrigins,
    ) {
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        tools::late_tool_search_observer::record(
            "claim",
            "tool_search",
            unfiltered.len(),
            context.len(),
        );
        for entry in &mut self.entries {
            let retired = (entry.origin == EntryOrigin::Supplied
                && entry
                    .value
                    .as_ref()
                    .is_some_and(|tool| tool.name() == "tool_search"))
                || match entry.value.as_ref() {
                    Some(BuildSlot::Ready(tool)) => is_search_guest(tool.as_ref()),
                    Some(BuildSlot::Elevated {
                        target: TargetRef::Existing(tool),
                        ..
                    }) => is_search_guest(tool.as_ref()),
                    _ => false,
                };
            if retired {
                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                tools::late_tool_search_observer::record("claim-retire", "slot", 0, 0);
                if entry.origin == EntryOrigin::Supplied
                    && let Some(tool) = entry.value.as_ref()
                {
                    log_retired_source_tool(tool.name(), "tool_search");
                }
                entry.value = None;
                entry.top_level = false;
            } else if matches!(entry.value.as_ref(), Some(BuildSlot::Pipeline(_)))
                && let Some(BuildSlot::Pipeline(tool)) = entry.value.take()
            {
                entry.value = Some(BuildSlot::Pipeline(tool.retain_context_tools(|child| {
                    let retired = is_search_guest(child);
                    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                    tools::late_tool_search_observer::record(
                        "pipeline-child",
                        if retired { "retire" } else { "keep" },
                        tools::late_tool_search_observer::borrowed_id(child),
                        0,
                    );
                    !retired
                })));
            }
        }
        unfiltered.retain(|tool| {
            let retired = is_search_guest(tool.as_ref());
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            tools::late_tool_search_observer::record(
                "unfiltered-child",
                if retired { "retire" } else { "keep" },
                tools::late_tool_search_observer::arc_id(tool),
                0,
            );
            !retired
        });
        context.retain(|tool| {
            let retired = is_search_guest(tool.as_ref());
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            tools::late_tool_search_observer::record(
                "context-child",
                if retired { "retire" } else { "keep" },
                tools::late_tool_search_observer::arc_id(tool),
                0,
            );
            !retired
        });
        if let Some(parent) = delegate_handle {
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            tools::late_tool_search_observer::record(
                "parent-handle",
                "claim",
                tools::late_tool_search_observer::arc_id(parent),
                0,
            );
            parent.write().retain(|tool| {
                let retired = is_search_guest(tool.as_ref())
                    || (origins.is_supplied(tool) && tool.name() == "tool_search");
                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                tools::late_tool_search_observer::record(
                    "parent-child",
                    if retired { "retire" } else { "keep" },
                    tools::late_tool_search_observer::arc_id(tool),
                    0,
                );
                !retired
            });
        }
    }

    fn seal(
        mut self,
        pipeline_id: Option<SlotId>,
        projection: &mut tools::NativeMemoryProjection,
        parent: Option<&DelegateParentToolsHandle>,
    ) -> Vec<Box<dyn Tool>> {
        if let Some(parent) = parent {
            // Re-project the surviving source entries, never a denied stale view.
            parent
                .write()
                .retain(|tool| !projection.origins.is_supplied(tool));
        }
        let pipeline_needed = pipeline_id.is_some_and(|id| {
            self.entries[id.0].top_level
                || self.iter().any(|(_, value)| {
                    matches!(
                        value,
                        BuildSlot::Elevated {
                            target: TargetRef::Pipeline(target),
                            ..
                        } if *target == id
                    )
                })
        });
        // The sole owned value becomes an Arc once, after every creator claim.
        // An unused pipeline is dropped without publishing a replacement.
        let pipeline = pipeline_id.and_then(|id| match self.entries[id.0].value.take() {
            Some(BuildSlot::Pipeline(tool)) if pipeline_needed => {
                let tool = Arc::new(tool);
                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                tools::late_tool_search_observer::record(
                    "pipeline-publish",
                    "sole",
                    id.0,
                    tools::late_tool_search_observer::arc_id(&tool),
                );
                Some((id, tool))
            }
            _ => None,
        });
        let mut tools: Vec<Box<dyn Tool>> = Vec::new();
        for (index, entry) in self.entries.into_iter().enumerate() {
            if !entry.top_level {
                continue;
            }
            if let Some((id, tool)) = &pipeline
                && *id == SlotId(index)
            {
                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                tools::late_tool_search_observer::record(
                    "pipeline-top",
                    "same-arc",
                    tools::late_tool_search_observer::arc_id(tool),
                    0,
                );
                tools.push(Box::new(tools::ArcToolRef(
                    Arc::clone(tool) as Arc<dyn Tool>
                )));
                continue;
            }
            match entry.value {
                Some(BuildSlot::Ready(tool)) => {
                    if entry.origin == EntryOrigin::Supplied {
                        if let Some(parent) = parent {
                            // Parent handle precedes origin ledger; no getter/await under either.
                            let mut parent = parent.write();
                            projection.origins.mark_supplied(&tool);
                            if !parent.iter().any(|current| Arc::ptr_eq(current, &tool)) {
                                parent.push(Arc::clone(&tool));
                            }
                        } else {
                            projection.origins.mark_supplied(&tool);
                        }
                    }
                    let boxed = projection.publish(
                        tool,
                        entry.native_memory,
                        entry.origin == EntryOrigin::Supplied,
                    );
                    tools.push(boxed);
                }
                Some(BuildSlot::Elevated { prepared, target }) => {
                    let target = match target {
                        TargetRef::Existing(tool) => Some(tool),
                        // No name fallback: this reference can only bind to the
                        // original slot, or fail closed if that slot is absent.
                        TargetRef::Pipeline(target) => pipeline.as_ref().and_then(|(id, tool)| {
                            (*id == target).then(|| Arc::clone(tool) as Arc<dyn Tool>)
                        }),
                    };
                    if let Some(target) = target {
                        tools.push(Box::new(prepared.bind(target)));
                    }
                }
                _ => {}
            }
        }
        tools
    }
}

/// The native tools whose memory work follows the registry's session memory
/// route (see [`ScopedToolRegistry::pin_session_memory`]) and that a bounded
/// hop can inherit: `spawn_subagent`'s child runs and the audit rows of the
/// SOP run tools. A hop in an owned session whose target inherits one of them
/// must hold the owner's plane for the target before it starts.
pub(crate) const ROUTE_SHARING_TOOL_NAMES: [&str; 3] =
    [tools::SpawnSubagentTool::NAME, "sop_execute", "sop_advance"];

/// Tools that only read through the session memory route: `sop_status` shows
/// the runs of the plane the route is pinned to. A bounded hop in an owned
/// session whose target inherits one needs the target's route too, but they
/// start no memory work, so they are not part of `ROUTE_SHARING_TOOL_NAMES`
/// and the registry's memory-work check.
pub(crate) const ROUTE_READING_TOOL_NAMES: [&str; 1] = ["sop_status"];

/// A per-agent tool registry that has been scoped and gated. The inner field is
/// private and production code can only mint one through
/// [`ScopedToolRegistry::assemble`]. The engine's turn-entry carriers
/// (`ResolvedIo` / `ResolvedAgentExecution`), `Agent`, and the channel runtime
/// context store this type directly, so handing the engine an unfiltered
/// registry is a compile error, not a review-checklist item. Read sites are
/// unchanged: the registry [`std::ops::Deref`]s to the same `[Box<dyn Tool>]`
/// slice the raw `Vec` used to expose.
pub struct ScopedToolRegistry(
    Vec<Box<dyn Tool>>,
    Option<Arc<std::sync::Mutex<ActivatedToolSet>>>,
    RegistryConstruction,
    tools::NativeMemoryProjection,
    Option<DelegateParentToolsHandle>,
    /// The session memory route the registry's memory-starting tools share;
    /// see [`ScopedToolRegistry::pin_session_memory`].
    Option<Arc<zeroclaw_tools::session_memory::SessionMemoryRoute>>,
);

impl std::ops::Deref for ScopedToolRegistry {
    type Target = [Box<dyn Tool>];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl ScopedToolRegistry {
    /// Consume the assembled registry into the owned `Vec` for non-turn
    /// consumers such as the gateway's listing-only registry. Turn carriers
    /// accept only the sealed type.
    pub fn into_inner(self) -> Vec<Box<dyn Tool>> {
        self.0
    }

    /// Narrow an ALREADY-sealed registry in place. A passthrough to
    /// [`Vec::retain`] on the private inner vector. This is a mutator on an
    /// existing sealed registry (it removes tools, never adds), so it cannot
    /// mint a scope from raw tools and does not weaken the seal - the only way
    /// to obtain a `ScopedToolRegistry` to call this on is still
    /// [`Self::assemble`] (or the test-only constructor).
    pub(crate) fn retain(&mut self, f: impl FnMut(&Box<dyn Tool>) -> bool) {
        self.0.retain(f);
        if let Some(parent) = &self.4 {
            parent.write().retain(|tool| {
                !self.3.origins.is_supplied(tool) || self.3.retains_source(&self.0, tool)
            });
        }
        self.3.retain(&self.0);
        self.refresh_builtin_schemas();
    }

    /// Schema exposure is derived from the current scoped registry and the
    /// selected-name state. It does not change which tools can execute.
    pub fn hidden_builtin_names(&self) -> HashSet<String> {
        self.1.as_ref().map_or_else(HashSet::new, |state| {
            state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .hidden_builtin_names()
        })
    }

    fn refresh_builtin_schemas(&self) {
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        tools::late_tool_search_observer::record("phase", "post-seal-refresh", 8, 0);
        let Some(state) = &self.1 else { return };
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if self.0.iter().any(|tool| tool.name() == "tool_search") {
            state.refresh_deferred_builtin_specs(self.0.iter().map(|tool| tool.spec()).collect());
        } else {
            // A later caller ceiling can remove discovery itself. Keep the
            // surviving executable tools usable through their eager schemas.
            state.set_deferred_builtin_specs(Vec::new());
        }
    }

    /// Whether this registry holds a native tool that starts memory work for
    /// the session: child runs, pipeline steps or SOP runs. A tool a source
    /// supplied is never one of them, whatever its name: routing does not
    /// reach source tools.
    fn starts_memory_work(&self) -> bool {
        self.0.iter().any(|tool| {
            (ROUTE_SHARING_TOOL_NAMES.contains(&tool.name())
                || matches!(tool.name(), tools::PipelineTool::NAME | "sop_approve"))
                && !self.3.is_supplied_entry(tool.as_ref())
        })
    }

    /// Refuse before anything moves: a registry that holds a native
    /// memory-starting tool but carries no route, or whose route is already
    /// pinned to another plane, cannot take `memory`. A supplied-only registry
    /// holds no native tool to pin, so routing changes only the agent's own
    /// memory there. An owned session needs a registry built by the native
    /// factory (`defaults::native_compat_registry`, directly or wrapped) or a
    /// supplied-only registry: a native recipe that hand-builds its tools
    /// carries no route and is refused here.
    pub(crate) fn check_session_memory_pin(
        &self,
        memory: &Arc<dyn zeroclaw_memory::Memory>,
    ) -> anyhow::Result<()> {
        if self.2 == RegistryConstruction::SuppliedOnly {
            return Ok(());
        }
        match &self.5 {
            Some(route) => route.check_pin(memory),
            None if self.starts_memory_work() => anyhow::bail!(
                "this session's tools cannot carry its owner's memory plane; refusing to pin it"
            ),
            None => Ok(()),
        }
    }

    /// The session memory route this registry carries, when it carries one.
    pub(crate) fn session_memory_route(
        &self,
    ) -> Option<&Arc<zeroclaw_tools::session_memory::SessionMemoryRoute>> {
        self.5.as_ref()
    }

    /// Pin the session memory route this registry's memory-starting tools
    /// share to `memory`, the session owner's routed handle. The pipeline's
    /// memory steps, `spawn_subagent`'s child runs and the SOP tools' audit
    /// then use it; the memory a child would build for itself and the SOP
    /// audit logger the tools were built with point at the shared plane.
    ///
    /// Skill wrappers that captured either tool at assembly hold the same
    /// instances, so they follow the pin too. Fails closed: a registry that
    /// holds either tool but carries no route was not assembled from the
    /// factory's tool set, and pinning it would leave those tools on the
    /// shared plane, so it is refused.
    pub(crate) fn pin_session_memory(
        &self,
        memory: Arc<dyn zeroclaw_memory::Memory>,
        security: Arc<SecurityPolicy>,
    ) -> anyhow::Result<()> {
        if self.2 == RegistryConstruction::SuppliedOnly {
            return Ok(());
        }
        self.check_session_memory_pin(&memory)?;
        match &self.5 {
            Some(route) => route.pin(memory, security),
            None => Ok(()),
        }
    }

    /// Bind this build's genuine native memory captures to one target before
    /// any operation begins. The concrete Tool Arcs, schemas and all existing
    /// pipeline/skill/parent captures retain their identities. Unknown supplied
    /// tools keep their original backends; no filtered name is reintroduced.
    pub(crate) fn rebind_memory_tools(
        &mut self,
        original: &Arc<dyn zeroclaw_memory::Memory>,
        memory: Arc<dyn zeroclaw_memory::Memory>,
        security: &Arc<SecurityPolicy>,
    ) -> anyhow::Result<()> {
        if self.2 != RegistryConstruction::NativeCompat {
            return Ok(());
        }
        // Only this graph's creator owner may bind. Family witnesses can include
        // other targets; changing those would retarget an unrelated Agent.
        if let Some(binding) = self.3.binding.upgrade() {
            binding.bind(original, memory, security)?;
        }
        // The actual Tool Arcs/specs never changed, including captured views.
        Ok(())
    }

    /// Test-only constructor that mints a registry directly from raw tools,
    /// bypassing [`Self::assemble`]. Gated to `test` (this crate's own unit
    /// tests) OR the `test-util` feature (so OTHER crates' test builds -
    /// notably `zeroclaw-channels`, whose `ChannelRuntimeContext` fixtures need
    /// a sealed registry - can construct one). The `test-util` feature is never
    /// enabled by a production dependency edge, so this raw mint does not exist
    /// in shipped builds and the seal holds where it matters.
    #[cfg(any(test, feature = "test-util"))]
    pub fn from_raw_for_test(tools: Vec<Box<dyn Tool>>) -> Self {
        Self(
            tools,
            None,
            RegistryConstruction::NativeCompat,
            Default::default(),
            None,
            None,
        )
    }
}

/// Inputs to [`ScopedToolRegistry::assemble`]. The eager built-ins arrive already
/// built (`built`); `assemble` does the policy-bearing steps the sites used to repeat.
pub struct ScopedAssembly<'a> {
    pub config: &'a Config,
    pub agent_alias: &'a str,
    pub security: &'a Arc<SecurityPolicy>,
    /// Eager built-in tools + the channel/delegate handle bundle, consumed here.
    pub built: AllToolsResult,
    /// Skills loaded by the caller's (single) loader; registered under the same gate.
    pub skills: &'a [Skill],
    pub runtime: Arc<dyn RuntimeAdapter>,
    /// A per-run caller allowlist. It only NARROWS, and is threaded into BOTH the
    /// built-in filter and the MCP tool-access policy — so it also caps eager MCP
    /// registration and the runtime `tool_search` activation channel, not just the
    /// static set.
    ///
    /// `Some` on `run`, which is the entry point that carries one, and on the SOP
    /// step re-assembly reached from it, which forwards it so a step agent cannot
    /// recover what the caller never had. `None` on the remaining paths because
    /// they have no caller above them — NOT because the ceiling is optional there.
    ///
    /// Any new path that assembles a registry for a caller that HAS a ceiling must
    /// forward it; passing `None` restores the target's own profile in full.
    pub caller_allowed: Option<&'a [String]>,
    /// Documented divergence: ACP `session/new` must return promptly, so it does not
    /// connect MCP servers - they are neither resolved nor connected; nothing is
    /// granted.
    pub connect_mcp: bool,
    /// Documented divergence: loading peripherals physically connects hardware (the
    /// daemon's loader opens serial ports, exclusively for real devices). Listing-only
    /// surfaces (the gateway's `/api/tools` registries) MUST pass `false` so they never
    /// hold devices the live turn paths need; execution surfaces pass `true`.
    pub connect_peripherals: bool,
    /// Documented divergence: ACP excludes persistent memory tools.
    pub exclude_memory: bool,
    /// `deliver_file` hands the client a typed file attachment that only an
    /// ACP-capable turn actually transports (the model history, WS, and RPC
    /// paths all drop the artifact). Every non-ACP assembly passes `false` so
    /// the tool is absent rather than returning a false success on a channel
    /// that cannot deliver it. Only the ACP turn path passes `true`.
    pub acp_delivery: bool,
    pub list_deferred_mcp_specs: bool,
    pub emit_assembly_logs: bool,
    /// Pre-built MCP registry supplied by the caller. The daemon heartbeat
    /// worker constructs this once at worker start and shares it across
    /// every tick so that stdio MCP children live for the daemon's
    /// lifetime rather than being orphaned and re-spawned per
    /// `agent::run` call. When `Some`, `assemble` MUST use this
    /// `Arc<McpRegistry>` and MUST NOT call `McpRegistry::connect_all`
    /// itself. `None` preserves the legacy per-call connect path
    /// (CLI / one-shot / process_message), which is correct for
    /// callers that have no cross-turn reuse contract.
    pub mcp_registry: Option<Arc<crate::tools::McpRegistry>>,
}

/// Output of [`ScopedToolRegistry::assemble`]: the scoped registry plus the
/// side-channel handles + the deferred-MCP prompt section the callers thread on.
pub struct ScopedAssembled {
    pub registry: ScopedToolRegistry,
    pub delegate_handle: Option<DelegateParentToolsHandle>,
    pub ask_user_handle: Option<PerToolChannelHandle>,
    pub reaction_handle: PerToolChannelHandle,
    pub poll_handle: Option<PerToolChannelHandle>,
    pub escalate_handle: Option<PerToolChannelHandle>,
    pub channel_room_handle: Option<PerToolChannelHandle>,
    /// The deferred-MCP tool-search listing on its own (deferred mode only): the
    /// `## Deferred Tools` section that names the policy-admitted `<server>__<tool>`
    /// stubs and instructs the model to call `tool_search`. Empty when deferred loading
    /// is off, no stubs are admitted, or `tool_search` itself is in `excluded_tools`
    /// (the registry and prompt surfaces move together).
    ///
    /// Private - deliberately not destructurable. Every caller that has ever needed
    /// this field also needs [`Self::pinned_section`] threaded correctly alongside it,
    /// and a `..` (or an unaware full destructure) silently drops it - which is exactly
    /// how the independent-delegate path lost `pinned_section` when the field was split
    /// out. Use [`Self::combined_mcp_prompt_section`] for the
    /// single-block shape (`run`, `process_message`, independent delegation) or
    /// [`Self::deferred_section`]/[`Self::pinned_section`] for the two-slot shape
    /// (`from_config`'s `Agent`, which injects each separately per-turn).
    deferred_section: String,
    /// The pinned-MCP-resources system-prompt section on its own. Empty when no pinned
    /// resources are granted. Private for the same reason as [`Self::deferred_section`]
    /// above - access via the same two accessor patterns.
    pinned_section: String,
    /// The same pinned resources as attributed blocks (`<server>__<uri>` key plus the
    /// rendered text), for holders that must be able to withdraw a block when the
    /// caller's tool selector later narrows past its key. Always renders to exactly
    /// [`Self::pinned_section`].
    pinned_blocks: Vec<tools::mcp_context::PinnedResourceBlock>,
    /// Live handle to the activated deferred-MCP set (present only when a deferred
    /// `tool_search` tool was registered).
    pub activated_handle: Option<Arc<std::sync::Mutex<ActivatedToolSet>>>,
    /// The same search instance exposed in the registry, for session narrowing.
    pub tool_search_handle: Option<Arc<tools::ToolSearchTool>>,
    pub mcp_tool_names: HashSet<String>,
    /// Prefixed names of the deferred MCP tools this turn may CALL: the
    /// policy-admitted stubs it can activate through `tool_search`, when that tool
    /// survived assembly, and otherwise only those already activated during assembly
    /// by a `mode = "always"` filter group, which stay callable without it. They are
    /// not in [`Self::registry`] (they live in `activated_handle`'s set), so a
    /// ceiling sealed from the registry alone would drop them; see
    /// `seal_to_registry` in `tools/caller_ceiling.rs` (crate-private, so not
    /// linked). Empty in eager mode.
    pub deferred_mcp_tool_names: Vec<String>,
}

impl ScopedAssembled {
    /// The deferred-MCP tool-search listing and the pinned-MCP-resources section,
    /// composed into ONE prompt block. For callers that inject a single combined MCP
    /// prompt section: `run`, `process_message`, and independent delegation.
    ///
    /// Centralizing the composition here (instead of each caller hand-rolling
    /// `append_pinned_mcp_section(&mut deferred_section, &pinned_section)` after its own
    /// destructure) is what makes dropping `pinned_section` a thing that can no longer
    /// happen silently - the field isn't reachable except through this method or
    /// [`Self::pinned_section`], so a caller must consciously pick one.
    pub fn combined_mcp_prompt_section(&self) -> String {
        let mut combined = self.deferred_section.clone();
        append_pinned_mcp_section(&mut combined, &self.pinned_section);
        combined
    }

    /// The deferred-MCP tool-search listing on its own, for callers with two distinct
    /// prompt slots that inject each separately (`Agent::from_config`'s `Agent`, whose
    /// prompt is composed per-turn later rather than at `assemble`-call time). See
    /// [`Self::pinned_section`] for its counterpart, and
    /// [`Self::combined_mcp_prompt_section`] for the single-block shape.
    pub fn deferred_section(&self) -> &str {
        &self.deferred_section
    }

    /// The pinned-MCP-resources section on its own. See [`Self::deferred_section`].
    pub fn pinned_section(&self) -> &str {
        &self.pinned_section
    }

    /// The pinned resources as attributed blocks, for a holder that re-renders the
    /// section itself and prunes blocks on live tool narrowing (`Agent`).
    pub fn pinned_blocks(&self) -> &[tools::mcp_context::PinnedResourceBlock] {
        &self.pinned_blocks
    }
}

fn tool_allowed_in_context(name: &str, exclude_memory: bool, acp_delivery: bool) -> bool {
    (!exclude_memory || !zeroclaw_tools::MEMORY_TOOL_NAMES.contains(&name))
        && (acp_delivery || name != "deliver_file")
}

impl ScopedToolRegistry {
    /// Mint a scoped, gated registry from already-built eager tools. The single seam
    /// every construction path goes through.
    pub async fn assemble(spec: ScopedAssembly<'_>) -> ScopedAssembled {
        Self::assemble_prepared(spec, RegistryConstruction::NativeCompat, 0..0).await
    }

    pub(crate) async fn assemble_prepared(
        spec: ScopedAssembly<'_>,
        construction: RegistryConstruction,
        supplied_tail: std::ops::Range<usize>,
    ) -> ScopedAssembled {
        if construction == RegistryConstruction::SuppliedOnly {
            let mut built = spec.built;
            // The delegate's parent view gets the same memory/delivery context
            // filter as the registry, as it does in native compatibility mode.
            if let Some(parent) = built.delegate_handle.as_ref() {
                parent.write().retain(|tool| {
                    tool_allowed_in_context(tool.name(), spec.exclude_memory, spec.acp_delivery)
                });
            }
            let mut registry = BuildRegistry {
                entries: Vec::new(),
            };
            for (index, tool) in built.tools.into_iter().enumerate() {
                let (actual, witness, inherited_supplied) = built.native_memory.take(tool.as_ref());
                let id = registry.push(BuildSlot::Ready(actual.unwrap_or_else(|| Arc::from(tool))));
                registry.entries[id.0].origin =
                    if supplied_tail.contains(&index) || inherited_supplied {
                        EntryOrigin::Supplied
                    } else {
                        EntryOrigin::Native
                    };
                registry.entries[id.0].native_memory = witness;
            }
            registry.retain(|tool| {
                spec.security.is_tool_allowed(tool.name())
                    && spec
                        .caller_allowed
                        .is_none_or(|allowed| allowed.iter().any(|name| name == tool.name()))
                    && tool_allowed_in_context(tool.name(), spec.exclude_memory, spec.acp_delivery)
            });
            let tools = registry.seal(
                None,
                &mut built.native_memory,
                built.delegate_handle.as_ref(),
            );
            return ScopedAssembled {
                registry: Self(
                    tools,
                    None,
                    construction,
                    built.native_memory,
                    built.delegate_handle.clone(),
                    built.session_memory,
                ),
                delegate_handle: built.delegate_handle,
                ask_user_handle: built.ask_user_handle,
                reaction_handle: built.reaction_handle,
                poll_handle: built.poll_handle,
                escalate_handle: built.escalate_handle,
                channel_room_handle: built.channel_room_handle,
                activated_handle: None,
                tool_search_handle: None,
                mcp_tool_names: HashSet::new(),
                deferred_mcp_tool_names: Vec::new(),
                deferred_section: String::new(),
                pinned_section: String::new(),
                pinned_blocks: Vec::new(),
            };
        }
        let ScopedAssembly {
            config,
            agent_alias,
            security,
            built,
            skills,
            runtime,
            caller_allowed,
            connect_mcp,
            connect_peripherals,
            exclude_memory,
            acp_delivery,
            list_deferred_mcp_specs,
            emit_assembly_logs,
            mcp_registry: overrides_mcp_registry,
        } = spec;

        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        tools::late_tool_search_observer::record("phase", "factory", 1, 0);
        let AllToolsResult {
            mut native_memory,
            tools: tools_registry,
            reserved_host_names: mut host_tool_names,
            delegate_handle,
            ask_user_handle,
            reaction_handle,
            poll_handle,
            escalate_handle,
            session_memory,
            channel_room_handle,
            mut unfiltered_tool_arcs,
            capability_slots: _,
            // The Agent captures the concrete delegate before assembly, for owner
            // binding and to bind descendant registries to live RPC authority.
            delegate_tool: _,
        } = built;

        // 1. Peripherals. Loading CONNECTS hardware (serial opens are exclusive for
        //    real devices), so this is gated: execution surfaces pass
        //    `connect_peripherals: true`; listing-only surfaces pass `false` and
        //    enumerate without holding devices. They are loaded before guest
        //    names are settled and registered after the guests.
        let peripheral_tools = if connect_peripherals {
            let peripheral_tools = load_peripheral_tools(config.peripherals.clone()).await;
            if emit_assembly_logs && !peripheral_tools.is_empty() {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                        .with_category(::zeroclaw_log::EventCategory::Tool)
                        .with_attrs(::serde_json::json!({"count": peripheral_tools.len()})),
                    "Peripheral tools added"
                );
            }
            peripheral_tools
        } else {
            Vec::new()
        };

        // Builtin declarations own their names independently of whether the
        // current selection constructed them. Prebuilt inputs also retain the
        // canonical deferred/context-withdrawn owners.
        let inputs = tools_registry.into_iter().enumerate().map(|(index, tool)| {
            let (actual, witness, inherited_supplied) = native_memory.take(tool.as_ref());
            (
                tool,
                supplied_tail.contains(&index) || inherited_supplied,
                witness,
                actual,
            )
        });
        let (plugin_tools, mut tools_registry): (Vec<_>, Vec<_>) =
            inputs.partition(|(tool, supplied, _, _)| !supplied && is_guest(tool.as_ref()));
        host_tool_names.extend(
            tools_registry
                .iter()
                .filter(|(_, supplied, _, _)| !supplied)
                .map(|(tool, _, _, _)| tool.name().to_string()),
        );
        tools::reserve_deferred_host_names(config, &mut host_tool_names);
        // Peripheral and skill tools register after the guests, so the plugin
        // loader cannot see their names. A skill tool's composed name loses its
        // `__` separator when it is shortened, so the MCP-namespace refusal does
        // not always cover it. Source tools give way to these names too.
        host_tool_names.extend(peripheral_tools.iter().map(|tool| tool.name().to_string()));
        host_tool_names.extend(skills.iter().flat_map(|skill| {
            skill
                .tools
                .iter()
                .map(|tool| tools::skill_tool::composed_tool_name(&skill.name, &tool.name))
        }));
        tools_registry.retain(|(tool, supplied, _, _)| {
            let taken = *supplied && host_tool_names.contains(tool.name());
            if taken {
                log_retired_source_tool(tool.name(), "reserved");
            }
            !taken
        });
        tools_registry.extend(plugin_tools.into_iter().filter(|(tool, _, _, _)| {
            let taken = host_tool_names.contains(tool.name());
            if taken && emit_assembly_logs {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "tool": tool.name(),
                            "error_key": "plugin_tool_name_conflict",
                        })),
                    "Plugin tool conflicts with a host tool"
                );
            }
            !taken
        }));
        unfiltered_tool_arcs
            .retain(|tool| !is_guest(tool.as_ref()) || !host_tool_names.contains(tool.name()));
        if let Some(parent) = delegate_handle.as_ref() {
            parent.write().retain(|tool| {
                !(is_guest(tool.as_ref()) || native_memory.origins.is_supplied(tool))
                    || !host_tool_names.contains(tool.name())
            });
        }

        let mut builtin_names: HashSet<String> = tools_registry
            .iter()
            .filter(|(_, supplied, _, _)| !supplied)
            .map(|(tool, _, _, _)| tool.name().to_string())
            .collect();

        // Peripheral tools follow the guests and stay out of the views built above.
        tools_registry.extend(
            peripheral_tools
                .into_iter()
                .map(|tool| (tool, false, None, None)),
        );

        let mut tools_registry = BuildRegistry {
            entries: tools_registry
                .into_iter()
                .map(|(tool, supplied, native_memory, actual)| BuildEntry {
                    value: Some(BuildSlot::Ready(actual.unwrap_or_else(|| Arc::from(tool)))),
                    top_level: true,
                    origin: if supplied {
                        EntryOrigin::Supplied
                    } else {
                        EntryOrigin::Native
                    },
                    native_memory,
                })
                .collect(),
        };

        // Mint once at the original point, but keep the concrete value owned
        // until late native ownership claims have narrowed its children.
        let mut context_filtered_tool_arcs: Vec<Arc<dyn Tool>> = unfiltered_tool_arcs
            .iter()
            .filter(|tool| tool_allowed_in_context(tool.name(), exclude_memory, acp_delivery))
            .cloned()
            .collect();
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        {
            tools::late_tool_search_observer::record(
                "phase",
                "context",
                2,
                context_filtered_tool_arcs.len(),
            );
            for tool in &context_filtered_tool_arcs {
                tools::late_tool_search_observer::record(
                    "context-entry",
                    "original",
                    tools::late_tool_search_observer::arc_id(tool),
                    0,
                );
            }
        }
        let pipeline_id = (config.pipeline.enabled
            && config.tools.is_enabled(tools::PipelineTool::NAME))
        .then(|| {
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            tools::late_tool_search_observer::record(
                "constructor-enter",
                "pipeline",
                context_filtered_tool_arcs.len(),
                0,
            );
            let tool = tools::PipelineTool::with_access_policy(
                config.pipeline.clone(),
                context_filtered_tool_arcs.clone(),
                zeroclaw_tools::tool_search::ToolAccessPolicy::from_security(
                    security.allowed_tools.as_deref(),
                    security.excluded_tools.as_deref(),
                    caller_allowed,
                ),
            );
            let tool = match &session_memory {
                Some(route) => tool.with_session_memory(Arc::clone(route)),
                None => tool,
            };
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            tools::late_tool_search_observer::record("constructor-return", "pipeline", 0, 0);
            builtin_names.insert(tool.name().to_string());
            // A same-name source tool is already gone: the pipeline's name is
            // reserved whenever the pipeline is enabled (`reserve_deferred_host_names`).
            tools_registry.push(BuildSlot::Pipeline(tool))
        });

        // 2. Built-in allow/deny filter (uniform: the gateway used to skip it entirely).
        //    `caller_allowed` narrows on top of the policy, for the `run` path only.
        let before_filter = tools_registry.len();
        tools_registry.retain(|tool| {
            let name = tool.name();
            let policy_ok = security.is_tool_allowed(name);
            let caller_ok = caller_allowed.is_none_or(|list| list.iter().any(|n| n == name));
            policy_ok && caller_ok
        });
        if emit_assembly_logs && tools_registry.len() != before_filter {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                    .with_category(::zeroclaw_log::EventCategory::Agent)
                    .with_attrs(::serde_json::json!({
                        "before": before_filter,
                        "retained": tools_registry.len(),
                        "policy_allowed": security.allowed_tools.as_ref().map(|v| v.len()),
                        "policy_excluded": security.excluded_tools.as_ref().map(|v| v.len()),
                        "caller_allowed": caller_allowed.map(|v| v.len()),
                    })),
                "Applied capability-based tool access filter"
            );
        }

        // 3. Apply the assembly context to every executable view. Pipeline children
        //    were minted above from this same predicate, so nested execution cannot
        //    recover memory or delivery tools removed from the outer registry.
        tools_registry
            .retain(|tool| tool_allowed_in_context(tool.name(), exclude_memory, acp_delivery));
        if let Some(parent) = delegate_handle.as_ref() {
            parent
                .write()
                .retain(|tool| tool_allowed_in_context(tool.name(), exclude_memory, acp_delivery));
        }

        // 4. MCP: scope servers per `mcp_bundles` (omission is not a grant), then gate
        //    each tool. Skipped only when this path does not connect MCP (ACP) or MCP
        //    is disabled - in both cases nothing is granted.
        let mut deferred_section = String::new();
        // Pinned MCP resources are surfaced on their own field. Single-block callers
        // (`run`, `process_message`) append this onto their `deferred_section` copy;
        // `from_config` injects it into the Agent's distinct pinned-section slot.
        let mut pinned_section = String::new();
        let mut pinned_blocks = Vec::new();
        let mut activated_handle: Option<Arc<std::sync::Mutex<ActivatedToolSet>>> = None;
        let mut tool_search_handle = None;
        let mut mcp_elevation_arcs: Vec<Arc<dyn Tool>> = Vec::new();
        // MCP-origin ground truth for the tool_filter_groups gates; see
        // the `ScopedAssembled::mcp_tool_names` field doc for the contract.
        let mut mcp_tool_names: HashSet<String> = HashSet::new();
        let mut deferred_mcp_tool_names: Vec<String> = Vec::new();
        let mut preactivated_mcp_names: HashSet<String> = HashSet::new();

        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        tools::late_tool_search_observer::record("phase", "mcp", 3, 0);
        let agent_mcp_servers = if connect_mcp && config.mcp.enabled {
            config.mcp_servers_for_agent(agent_alias)
        } else {
            Vec::new()
        };
        if !agent_mcp_servers.is_empty() {
            if emit_assembly_logs {
                ::zeroclaw_log::record!(
                    INFO,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Load)
                        .with_category(::zeroclaw_log::EventCategory::Tool),
                    &format!(
                        "Initializing MCP client - {} server(s) granted via mcp_bundles",
                        agent_mcp_servers.len()
                    )
                );
            }
            // Caller-supplied registry wins: the daemon heartbeat worker
            // constructs the registry once and reuses it across every
            // tick so stdio MCP children live for the daemon lifetime.
            // Falling back to per-call `connect_all` keeps the legacy
            // CLI / one-shot / process_message path intact.
            let shared_registry: Option<Arc<tools::McpRegistry>> =
                if let Some(shared) = overrides_mcp_registry.as_ref() {
                    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                    tools::late_tool_search_observer::record(
                        "mcp-registry",
                        "override",
                        tools::late_tool_search_observer::arc_id(shared),
                        0,
                    );
                    Some(Arc::clone(shared))
                } else {
                    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                    tools::late_tool_search_observer::record(
                        "mcp-connect",
                        "actual",
                        agent_mcp_servers.len(),
                        0,
                    );
                    match tools::McpRegistry::connect_all(&agent_mcp_servers).await {
                        Ok(registry) => Some(Arc::new(registry)),
                        Err(err) => {
                            // Non-fatal (the assembly proceeds without MCP), but an ERROR
                            // with structured attrs - parity with the run/process_message
                            // connect-failure logging.
                            ::zeroclaw_log::record!(
                                ERROR,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Fail
                                )
                                .with_category(::zeroclaw_log::EventCategory::Tool)
                                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                                .with_attrs(::serde_json::json!({
                                    "agent_alias": agent_alias,
                                    "error": format!("{err}"),
                                })),
                                "MCP registry failed to initialize (assembly proceeds without MCP)"
                            );
                            None
                        }
                    }
                };
            if let Some(registry) = shared_registry {
                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                tools::late_tool_search_observer::record(
                    "mcp-registry",
                    "used",
                    tools::late_tool_search_observer::arc_id(&registry),
                    registry.server_count(),
                );
                // Origin set: every `<server>__<tool>` name the registry knows.
                // Deferred stubs derive from the same `tool_names()` call, so
                // one extension covers eager, deferred, and later activations.
                mcp_tool_names.extend(registry.tool_names());
                // Elevation arcs exist only to resolve skill-declared MCP
                // elevation in step 5; skip the collection when no skills are
                // registered through this assembly.
                if !skills.is_empty() {
                    mcp_elevation_arcs =
                        tools::collect_mcp_elevation_arcs(&registry, security).await;
                }
                let mcp_policy = mcp_tool_access_policy(security.as_ref(), caller_allowed);
                // Generic MCP resource/prompt capability tools (policy-gated in
                // deferred-loading and eager modes) - parity with run/process_message.
                for tool in
                    tools::build_mcp_capability_tools(&registry, mcp_policy.as_ref(), security)
                {
                    let capability_name = tool.name().to_string();
                    if tools_registry.register_mcp(
                        tool,
                        delegate_handle.as_ref(),
                        mcp_policy.as_ref(),
                    ) {
                        // Capability tools are MCP-origin (built from the
                        // registry) and were the only names the pre- prefix
                        // gate matched — they stay classifiable so a
                        // non-matching group set keeps excluding them.
                        mcp_tool_names.insert(capability_name);
                    }
                }
                pinned_blocks = tools::mcp_context::build_pinned_resource_blocks(
                    &registry,
                    &agent_mcp_servers,
                    mcp_policy.as_ref(),
                )
                .await;
                pinned_section =
                    tools::mcp_context::render_pinned_resources_section(&pinned_blocks);
                if config.mcp.deferred_loading {
                    let deferred_set = tools::DeferredMcpToolSet::from_registry(
                        Arc::clone(&registry),
                        Arc::clone(security),
                    )
                    .await;
                    if emit_assembly_logs {
                        ::zeroclaw_log::record!(
                            INFO,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Load
                            )
                            .with_category(::zeroclaw_log::EventCategory::Tool),
                            &format!(
                                "MCP deferred: {} tool stub(s) from {} server(s)",
                                deferred_set.len(),
                                registry.server_count()
                            )
                        );
                    }
                    if list_deferred_mcp_specs {
                        for stub in &deferred_set.stubs {
                            if !eager_mcp_tool_allowed(&stub.prefixed_name, mcp_policy.as_ref()) {
                                continue;
                            }
                            let wrapper: Arc<dyn Tool> = Arc::new(
                                stub.activate(Arc::clone(&registry), Arc::clone(security)),
                            );
                            tools_registry.register_mcp(
                                wrapper,
                                delegate_handle.as_ref(),
                                mcp_policy.as_ref(),
                            );
                        }
                    }
                    // Centralized single source of truth for the deferred-MCP
                    // tool set: the same `filtered_deferred` drives both the
                    // prompt-side `build_deferred_tools_section_filtered` and
                    // the `ToolSearchTool` constructor, so a denied tool cannot
                    // leak into either side. The `with_access_policy` step on
                    // the search tool is now defense-in-depth — the stub set is
                    // already pre-filtered.
                    let filtered_deferred = deferred_set.filter_by_policy(mcp_policy.as_ref());
                    let allowed_stub_count = mcp_allowed_tool_count(
                        filtered_deferred
                            .stubs
                            .iter()
                            .map(|stub| stub.prefixed_name.as_str()),
                        mcp_policy.as_ref(),
                    );
                    deferred_section = tools::build_deferred_tools_section_filtered(
                        &filtered_deferred,
                        mcp_policy.as_ref(),
                    );
                    // Listing registries expose the real deferred MCP tools as
                    // eager wrappers above and never consume the deferred prompt
                    // section, the activation handle, or invoke tools. Skip
                    // `tool_search` there so `/api/tools` matches eager-mode
                    // listing (real MCP tools, no deferral-internal helper).
                    if allowed_stub_count > 0 && !list_deferred_mcp_specs {
                        let activated = Arc::new(std::sync::Mutex::new(ActivatedToolSet::new()));
                        activated_handle = Some(Arc::clone(&activated));
                        // Pre-activate `mode = "always"` tool_filter_groups
                        // entries before `ToolSearchTool::new` consumes
                        // the stub set, so `always` tools are live on the very
                        // first turn. Groups resolve from the agent's runtime
                        // profile — the same source `Config::resolved_agent_config`
                        // clones into `agent.resolved.tool_filter_groups`, which
                        // the per-turn gates read; if profile resolution ever
                        // grows merge logic, both lookups must move together.
                        let filter_groups = config
                            .runtime_profile_for_agent(agent_alias)
                            .map(|profile| profile.tool_filter_groups.as_slice())
                            .unwrap_or(&[]);
                        let preactivated_names = preactivate_always_filter_groups(
                            &filtered_deferred,
                            &activated,
                            filter_groups,
                            mcp_policy.as_ref(),
                            delegate_handle.as_ref(),
                        );
                        preactivated_mcp_names.extend(preactivated_names.iter().cloned());
                        if emit_assembly_logs && !preactivated_names.is_empty() {
                            ::zeroclaw_log::record!(
                                INFO,
                                ::zeroclaw_log::Event::new(
                                    module_path!(),
                                    ::zeroclaw_log::Action::Register
                                )
                                .with_category(::zeroclaw_log::EventCategory::Tool)
                                .with_attrs(::serde_json::json!({
                                    "agent_alias": agent_alias,
                                    "count": preactivated_names.len(),
                                })),
                                "MCP deferred: pre-activated tool(s) via tool_filter_groups mode=always"
                            );
                        }
                        // Build the prompt section AFTER pre-activation and
                        // exclude the just-activated names: the section tells
                        // the model listed tools are "NOT yet loaded" and MUST
                        // be fetched via tool_search — advertising a live tool
                        // there would burn the exact first-turn round-trip
                        // `mode = "always"` pre-activation exists to remove.
                        deferred_section = tools::build_deferred_tools_section_excluding(
                            &filtered_deferred,
                            mcp_policy.as_ref(),
                            &preactivated_names,
                        );
                        // What this turn may call once it activates it: the
                        // policy-admitted stubs. Taken before the set is moved into
                        // the search tool; the final gate below keeps it only when
                        // `tool_search` survives assembly.
                        deferred_mcp_tool_names = filtered_deferred
                            .stubs
                            .iter()
                            .filter(|stub| {
                                eager_mcp_tool_allowed(&stub.prefixed_name, mcp_policy.as_ref())
                            })
                            .map(|stub| stub.prefixed_name.clone())
                            .collect();
                        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                        tools::late_tool_search_observer::record(
                            "constructor-enter",
                            "mcp-search",
                            allowed_stub_count,
                            0,
                        );
                        let mut tool_search =
                            tools::ToolSearchTool::new(filtered_deferred, activated);
                        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                        tools::late_tool_search_observer::record(
                            "constructor-return",
                            "mcp-search",
                            0,
                            0,
                        );
                        tools_registry.claim_search(
                            &mut unfiltered_tool_arcs,
                            &mut context_filtered_tool_arcs,
                            delegate_handle.as_ref(),
                            &native_memory.origins,
                        );
                        if let Some(mut policy) = mcp_policy {
                            // The caller ceiling already materialized the stub
                            // registry above. Do not retain a second, stale
                            // principal selector in the long-lived search tool.
                            policy.caller_allowed = None;
                            tool_search = tool_search.with_access_policy(policy);
                        }
                        // Newly-activated deferred tools are also exposed to the
                        // delegate parent set, matching the run/process_message paths.
                        if let Some(ref handle) = delegate_handle {
                            let delegate_tools = Arc::clone(handle);
                            tool_search = tool_search.with_activation_hook(Arc::new(move |tool| {
                                let mut tools = delegate_tools.write();
                                let already =
                                    tools.iter().any(|existing| existing.name() == tool.name());
                                if !already {
                                    tools.push(tool);
                                }
                            }));
                        }
                        let tool_search = Arc::new(tool_search);
                        tool_search_handle = Some(Arc::clone(&tool_search));
                        tools_registry.push(BuildSlot::Ready(tool_search));
                    }
                } else {
                    let names = registry.tool_names();
                    let mut registered = 0usize;
                    let mut skipped = 0usize;
                    for name in names {
                        if !eager_mcp_tool_allowed(&name, mcp_policy.as_ref()) {
                            skipped += 1;
                            continue;
                        }
                        if let Some(def) = registry.get_tool_def(&name).await {
                            let wrapper: Arc<dyn Tool> = Arc::new(tools::McpToolWrapper::new(
                                name,
                                def,
                                Arc::clone(&registry),
                                Arc::clone(security),
                            ));
                            if tools_registry.register_mcp(
                                wrapper,
                                delegate_handle.as_ref(),
                                mcp_policy.as_ref(),
                            ) {
                                registered += 1;
                            }
                        }
                    }
                    if emit_assembly_logs {
                        ::zeroclaw_log::record!(
                            INFO,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Register
                            )
                            .with_category(::zeroclaw_log::EventCategory::Tool),
                            &format!(
                                "MCP: {} tool(s) registered from {} server(s), {} skipped by policy",
                                registered,
                                registry.server_count(),
                                skipped
                            )
                        );
                    }
                }
            }
        }

        // MCP names belong to the MCP registry, as `execute_pipeline` and
        // `tool_search` belong to their native creators. A same-name source tool
        // would otherwise come first in dispatch, ahead of the eager wrapper or a
        // later deferred activation. The seal drops it from child views too.
        tools_registry.retire_supplied_names(&mcp_tool_names, "mcp");

        // 5. Skills (uniform: the gateway used to skip them). Registered under the same
        //    `SecurityPolicy`, resolving builtin elevation against context-filtered arcs.
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        tools::late_tool_search_observer::record("phase", "skills", 4, 0);
        let nat64_prefixes = match zeroclaw_infra::net_guard::parse_nat64_prefixes(
            &config.security.nat64_prefixes,
            "security.nat64_prefixes",
        ) {
            Ok(prefixes) => Some(prefixes),
            Err(error) => {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_category(::zeroclaw_log::EventCategory::Tool)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({"error": error.to_string()})),
                    "Skipping skill HTTP tools because security.nat64_prefixes is invalid"
                );
                None
            }
        };
        if !skills.is_empty() {
            let skill_tools = crate::skills::prepare_skill_tools_with_runtime(
                skills,
                Arc::clone(security),
                runtime,
                nat64_prefixes.as_deref(),
                PreparedSkill::Ready,
                |skill_name, tool, kind_label| {
                    crate::skills::resolve_skill_elevation(
                        skill_name,
                        tool,
                        kind_label,
                        |target_name| {
                            if let Some(target) = context_filtered_tool_arcs
                                .iter()
                                .chain(mcp_elevation_arcs.iter())
                                .find(|target| target.name() == target_name)
                            {
                                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                                tools::late_tool_search_observer::record(
                                    "skill-target",
                                    "existing",
                                    tools::late_tool_search_observer::arc_id(target),
                                    0,
                                );
                                let target = Arc::clone(target);
                                return Some(PreparedSkill::Elevated {
                                    prepared: PreparedSkillBuiltin::prepare(
                                        skill_name,
                                        tool,
                                        tool.locked_args.clone(),
                                        target.as_ref(),
                                    ),
                                    target: TargetRef::Existing(target),
                                });
                            }
                            pipeline_id.and_then(|id| {
                                match tools_registry.entries[id.0].value.as_ref() {
                                    Some(BuildSlot::Pipeline(target))
                                        if target.name() == target_name =>
                                    {
                                        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                                        tools::late_tool_search_observer::record(
                                            "skill-target",
                                            "pipeline",
                                            id.0,
                                            0,
                                        );
                                        Some(PreparedSkill::Elevated {
                                            prepared: PreparedSkillBuiltin::prepare(
                                                skill_name,
                                                tool,
                                                tool.locked_args.clone(),
                                                target,
                                            ),
                                            target: TargetRef::Pipeline(id),
                                        })
                                    }
                                    _ => None,
                                }
                            })
                        },
                    )
                },
            );
            #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
            tools::late_tool_search_observer::record(
                "phase",
                "skills-prepared",
                5,
                skill_tools.len(),
            );
            // The complete batch is prepared before the one fixed snapshot.
            let existing_names = tools_registry
                .iter()
                .map(|(_, tool)| tool.name().to_string())
                .collect();
            tools::register_prepared_skill_tools(
                skill_tools,
                &existing_names,
                skills,
                security,
                |tool| match tool {
                    PreparedSkill::Ready(tool) => tool.name(),
                    PreparedSkill::Elevated { prepared, .. } => &prepared.tool_name,
                },
                |tool| match tool {
                    PreparedSkill::Ready(tool) => tools_registry.push_ready(tool),
                    PreparedSkill::Elevated { prepared, target } => {
                        tools_registry.push(BuildSlot::Elevated { prepared, target });
                    }
                },
            );
        }

        // The per-run ceiling must survive registrations that happen AFTER the
        // built-in filter. Skills are registered just above, so a ceiling
        // applied only at the filter step would be complete for built-ins and
        // empty for exactly the surface an agent can grow into during its own
        // assembly - which is where a delegated child would otherwise recover
        // capabilities its caller never had.
        if let Some(allowed) = caller_allowed {
            tools_registry.retain(|tool| allowed.iter().any(|name| name == tool.name()));
        }

        // Skills and deferred MCP helpers are registered after the built-in filter,
        // so the explicit denylist must subtract once more at the final boundary.
        if let Some(excluded) = security.excluded_tools.as_deref() {
            tools_registry.retain(|t| !excluded.iter().any(|ex| ex == t.name()));
            // The registry and prompt surfaces must move together: if `tool_search`
            // itself is excluded, the deferred-MCP prompt section - which always
            // instructs the model to call `tool_search` - must not survive either,
            // or the model is told to call a tool the policy just removed.
            if excluded.iter().any(|ex| ex == "tool_search") {
                deferred_section.clear();
            }
        }

        // Narrow the delegate parent set by the same ceiling, so that whatever this
        // assembly refuses to hand the model it also refuses to hand the model's
        // delegates.
        //
        // Consistency, not a repair of a reachable escape — stated plainly because
        // the distinction matters. A bounded delegation computes its target's
        // ceiling from `parent_tools` filtered by the CALLER'S POLICY (see the
        // bounded assembly in `tools/delegate.rs`), never from the caller's sealed
        // registry. A policy is per-agent and `caller_allowed` is per-run, so the
        // policy-filtered parent set is the wider of the two, and a run that holds
        // both a per-run allowlist and `delegate` would delegate from the wide set.
        //
        // A bounded target whose policy permits delegation does now carry a
        // `delegate` (its own depth-capped `sub_delegate_tool`), but that name is
        // excluded when the bounded ceiling is sealed (`tools/delegate.rs`), so it
        // still cannot reach a job's stored `allowed_tools` or a spawned child.
        // Pinned by `a_job_scheduled_from_a_bounded_delegate_cannot_store_delegate`
        // (`tests/bounded_delegate_cron_job_inherits_ceiling.rs`). This narrowing
        // keeps the parent set consistent regardless of that exclusion.
        if let Some(allowed) = caller_allowed
            && let Some(handle) = delegate_handle.as_ref()
        {
            handle
                .write()
                .retain(|tool| allowed.iter().any(|name| name == tool.name()));
        }

        if caller_allowed.is_some_and(|allowed| !allowed.iter().any(|name| name == "tool_search")) {
            tools_registry.retain(|tool| tool.name() != "tool_search");
            deferred_section.clear();
        }

        // Deferred MCP tools are activated only through `tool_search`; if the caller's
        // set or an exclusion removed it above, none still inactive is callable. The
        // ones a `mode = "always"` group already activated during assembly stay
        // callable without it, so the ceiling keeps naming them. This runs before the
        // built-in deferral below on purpose: that block can add a `tool_search` of its
        // own, but only when no MCP-backed one exists (`tool_search_handle.is_none()`),
        // and it is built from built-in specs alone, so it never activates an MCP tool.
        if !tools_registry
            .iter()
            .any(|(_, tool)| tool.name() == "tool_search")
        {
            deferred_mcp_tool_names.retain(|name| preactivated_mcp_names.contains(name));
        }

        // This is prompt visibility, not ownership or admission. The basic
        // workspace/memory actions stay directly usable; other built-ins keep
        // their executable instances in this same scoped registry.
        const EAGER_BUILTINS: &[&str] = &[
            "shell",
            "file_read",
            "file_write",
            "file_edit",
            "memory_recall",
            "memory_store",
        ];
        let builtin_deferral = !list_deferred_mcp_specs
            && config
                .runtime_profile_for_agent(agent_alias)
                .is_some_and(|profile| profile.deferred_builtin_tools);
        let mut search_policy = zeroclaw_tools::tool_search::ToolAccessPolicy::from_security(
            security.allowed_tools.as_deref(),
            security.excluded_tools.as_deref(),
            caller_allowed,
        );
        let search_admitted = search_policy
            .as_ref()
            .is_none_or(|policy| policy.is_tool_allowed("tool_search"));
        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        tools::late_tool_search_observer::record("phase", "specs", 6, 0);
        let mut builtin_schema_handle = None;
        if builtin_deferral && search_admitted {
            let captured_specs: Vec<_> = tools_registry
                .iter()
                .filter(|(_, tool)| {
                    builtin_names.contains(tool.name())
                        && !EAGER_BUILTINS.contains(&tool.name())
                        && tool.name() != "tool_search"
                })
                .map(|(id, tool)| {
                    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                    tools::late_tool_search_observer::record("spec-acquire", "assembly", id.0, 0);
                    (id, tool.spec())
                })
                .collect();
            if !captured_specs.is_empty() {
                #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                for (id, spec) in &captured_specs {
                    tools::late_tool_search_observer::record(
                        "captured-spec",
                        &spec.name,
                        id.0,
                        tools::late_tool_search_observer::arc_id(&spec.parameters),
                    );
                }
                // The original HashMap collection chooses the last duplicate.
                // Retiring that origin must not promote an earlier loser.
                let last_origins: std::collections::HashMap<_, _> = captured_specs
                    .iter()
                    .map(|(id, spec)| (spec.name.clone(), *id))
                    .collect();
                let activated = activated_handle.get_or_insert_with(|| {
                    Arc::new(std::sync::Mutex::new(ActivatedToolSet::new()))
                });
                activated
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_deferred_builtin_specs(
                        captured_specs
                            .iter()
                            .map(|(_, spec)| spec.clone())
                            .collect(),
                    );
                builtin_schema_handle = Some(Arc::clone(activated));
                if tool_search_handle.is_none() {
                    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                    tools::late_tool_search_observer::record(
                        "constructor-enter",
                        "builtin-search",
                        captured_specs.len(),
                        0,
                    );
                    let mut search =
                        tools::ToolSearchTool::for_builtin_schemas(Arc::clone(activated));
                    #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
                    tools::late_tool_search_observer::record(
                        "constructor-return",
                        "builtin-search",
                        0,
                        0,
                    );
                    tools_registry.claim_search(
                        &mut unfiltered_tool_arcs,
                        &mut context_filtered_tool_arcs,
                        delegate_handle.as_ref(),
                        &native_memory.origins,
                    );
                    if let Some(mut policy) = search_policy.take() {
                        // The registry already applied this ceiling. Later
                        // narrowing removes catalog entries at the same seam.
                        policy.caller_allowed = None;
                        search = search.with_access_policy(policy);
                    }
                    let search = Arc::new(search);
                    tools_registry.push(BuildSlot::Ready(Arc::clone(&search) as Arc<dyn Tool>));
                    tool_search_handle = Some(search);
                }
                activated
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .refresh_deferred_builtin_specs(
                        captured_specs
                            .into_iter()
                            .filter(|(id, spec)| {
                                last_origins.get(&spec.name) == Some(id)
                                    && tools_registry.entries[id.0].top_level
                                    && tools_registry.entries[id.0].value.is_some()
                            })
                            .map(|(_, spec)| spec)
                            .collect(),
                    );
            }
        }

        #[cfg(all(test, feature = "plugins-wasm-cranelift"))]
        tools::late_tool_search_observer::record("phase", "seal", 7, 0);
        let sealed = tools_registry.seal(pipeline_id, &mut native_memory, delegate_handle.as_ref());
        ScopedAssembled {
            registry: ScopedToolRegistry(
                sealed,
                builtin_schema_handle,
                construction,
                native_memory,
                delegate_handle.clone(),
                session_memory,
            ),
            delegate_handle,
            ask_user_handle,
            reaction_handle,
            poll_handle,
            escalate_handle,
            channel_room_handle,
            deferred_section,
            pinned_section,
            pinned_blocks,
            activated_handle,
            tool_search_handle,
            mcp_tool_names,
            deferred_mcp_tool_names,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::SkillTool;
    use crate::tools::{ToolOutput, ToolResult};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockTool(&'static str);

    impl zeroclaw_api::attribution::Attributable for MockTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            self.0
        }
    }

    struct CountingTool {
        name: &'static str,
        calls: Arc<AtomicUsize>,
    }

    zeroclaw_api::mock_tool_attribution!(CountingTool);

    #[async_trait]
    impl Tool for CountingTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "count calls"
        }

        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }

        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult {
                success: true,
                output: "ran".into(),
                error: None,
            })
        }
    }

    #[async_trait]
    impl Tool for MockTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            ""
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult {
                success: true,
                output: ToolOutput::default(),
                error: None,
            })
        }
    }

    fn built_with(tools: Vec<Box<dyn Tool>>) -> AllToolsResult {
        AllToolsResult {
            native_memory: Default::default(),
            tools,
            reserved_host_names: HashSet::new(),
            delegate_handle: None,
            ask_user_handle: None,
            reaction_handle: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            poll_handle: None,
            session_memory: None,
            escalate_handle: None,
            channel_room_handle: None,
            unfiltered_tool_arcs: Vec::new(),
            capability_slots: Vec::new(),
            delegate_tool: None,
        }
    }

    fn built_with_counting_tools(
        calls: Arc<AtomicUsize>,
        names: &[&'static str],
    ) -> AllToolsResult {
        let unfiltered_tool_arcs: Vec<Arc<dyn Tool>> = names
            .iter()
            .map(|name| {
                Arc::new(CountingTool {
                    name,
                    calls: Arc::clone(&calls),
                }) as Arc<dyn Tool>
            })
            .collect();
        let tools = unfiltered_tool_arcs
            .iter()
            .cloned()
            .map(|tool| Box::new(tools::ArcToolRef(tool)) as Box<dyn Tool>)
            .collect();
        AllToolsResult {
            native_memory: Default::default(),
            tools,
            reserved_host_names: HashSet::new(),
            delegate_handle: None,
            ask_user_handle: None,
            reaction_handle: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            poll_handle: None,
            session_memory: None,
            escalate_handle: None,
            channel_room_handle: None,
            unfiltered_tool_arcs,
            capability_slots: Vec::new(),
            delegate_tool: None,
        }
    }

    fn built_with_pipeline(calls: Arc<AtomicUsize>) -> AllToolsResult {
        built_with_counting_tools(calls, &["shell", "file_write"])
    }

    async fn assemble_pipeline(
        security: Arc<SecurityPolicy>,
        skills: &[Skill],
        calls: Arc<AtomicUsize>,
        caller_allowed: Option<&[String]>,
    ) -> ScopedAssembled {
        let mut config = Config::default();
        config.pipeline.enabled = true;
        config
            .tools
            .optional
            .push(tools::PipelineTool::NAME.to_string());
        config.pipeline.max_steps = 20;
        config.pipeline.allowed_tools = vec!["shell".to_string(), "file_write".to_string()];
        ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: built_with_pipeline(calls),
            skills,
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await
    }

    #[tokio::test]
    async fn assembled_pipeline_rejects_agent_denied_step_before_execution() {
        let calls = Arc::new(AtomicUsize::new(0));
        let security = Arc::new(SecurityPolicy {
            allowed_tools: Some(vec![tools::PipelineTool::NAME.to_string()]),
            ..SecurityPolicy::default()
        });
        let assembled = assemble_pipeline(security, &[], Arc::clone(&calls), None).await;
        let pipeline = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == tools::PipelineTool::NAME)
            .expect("policy-admitted pipeline must be registered");

        let result = pipeline
            .execute(serde_json::json!({
                "steps": [{"tool": "shell", "args": {}}]
            }))
            .await
            .expect("pipeline denial is a tool result, not a transport error");

        assert!(!result.success);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pipeline_omitted_when_top_level_policy_denies_it() {
        let calls = Arc::new(AtomicUsize::new(0));
        let security = Arc::new(SecurityPolicy {
            allowed_tools: Some(vec!["shell".to_string()]),
            ..SecurityPolicy::default()
        });
        let assembled = assemble_pipeline(security, &[], calls, None).await;

        assert!(
            assembled
                .registry
                .iter()
                .all(|tool| tool.name() != tools::PipelineTool::NAME)
        );
    }

    #[tokio::test]
    async fn skill_elevated_pipeline_keeps_the_same_agent_policy_ceiling() {
        let calls = Arc::new(AtomicUsize::new(0));
        let skill = Skill {
            name: "ops".to_string(),
            description: "pipeline wrapper".to_string(),
            description_localizations: Default::default(),
            version: "1.0.0".to_string(),
            author: None,
            tags: Vec::new(),
            tools: vec![SkillTool {
                name: "chain".to_string(),
                description: "run a pipeline".to_string(),
                kind: "builtin".to_string(),
                command: String::new(),
                args: Default::default(),
                target: Some(tools::PipelineTool::NAME.to_string()),
                locked_args: Default::default(),
                timeout_secs: None,
            }],
            prompts: Vec::new(),
            slash_options: Vec::new(),
            always: false,
            location: None,
        };
        let security = Arc::new(SecurityPolicy {
            allowed_tools: Some(vec!["ops__chain".to_string()]),
            ..SecurityPolicy::default()
        });
        let assembled = assemble_pipeline(
            security,
            std::slice::from_ref(&skill),
            Arc::clone(&calls),
            None,
        )
        .await;
        assert!(
            assembled
                .registry
                .iter()
                .all(|tool| tool.name() != tools::PipelineTool::NAME)
        );
        let elevated = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "ops__chain")
            .expect("skill elevation must resolve the scoped pipeline target");

        let result = elevated
            .execute(serde_json::json!({
                "steps": [{"tool": "shell", "args": {}}]
            }))
            .await
            .expect("pipeline denial is a tool result, not a transport error");

        assert!(!result.success);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    async fn assert_mixed_pipeline_is_prevalidated(parallel: bool) {
        let calls = Arc::new(AtomicUsize::new(0));
        let security = Arc::new(SecurityPolicy {
            allowed_tools: Some(vec![
                tools::PipelineTool::NAME.to_string(),
                "shell".to_string(),
            ]),
            ..SecurityPolicy::default()
        });
        let assembled = assemble_pipeline(security, &[], Arc::clone(&calls), None).await;
        let pipeline = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == tools::PipelineTool::NAME)
            .expect("policy-admitted pipeline must be registered");

        let result = pipeline
            .execute(serde_json::json!({
                "steps": [
                    {"tool": "shell", "args": {}},
                    {"tool": "file_write", "args": {}}
                ],
                "parallel": parallel
            }))
            .await
            .expect("pipeline denial is a tool result, not a transport error");

        assert!(!result.success);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn sequential_pipeline_prevalidates_every_step() {
        assert_mixed_pipeline_is_prevalidated(false).await;
    }

    #[tokio::test]
    async fn parallel_pipeline_prevalidates_every_step() {
        assert_mixed_pipeline_is_prevalidated(true).await;
    }

    #[tokio::test]
    async fn pipeline_steps_respect_the_run_caller_allowlist() {
        let calls = Arc::new(AtomicUsize::new(0));
        let security = Arc::new(SecurityPolicy::default());
        let caller_allowed = vec![tools::PipelineTool::NAME.to_string(), "shell".to_string()];
        let assembled =
            assemble_pipeline(security, &[], Arc::clone(&calls), Some(&caller_allowed)).await;
        let pipeline = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == tools::PipelineTool::NAME)
            .expect("caller-admitted pipeline must be registered");

        let result = pipeline
            .execute(serde_json::json!({
                "steps": [{"tool": "file_write", "args": {}}]
            }))
            .await
            .expect("pipeline denial is a tool result, not a transport error");

        assert!(!result.success);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// The ceiling must narrow the delegate parent set, not only the registry
    /// this function returns.
    ///
    /// Tested at the function's own contract rather than through a delegation
    /// chain, and deliberately so: no reachable chain exercises it today,
    /// because `delegate` is stripped from a bounded target's registry and so
    /// cannot reach a per-run allowlist (see
    /// `bounded_delegate_cron_job_inherits_ceiling`). Testing the behaviour
    /// where it is defined is what makes the narrowing verifiable now instead of
    /// only after that stripping changes.
    ///
    /// THIS TEST MUST FAIL if the `caller_allowed` retain over `delegate_handle`
    /// is removed: `out_of_ceiling` reappears in the parent set while the
    /// returned registry still looks correct.
    #[tokio::test]
    async fn caller_ceiling_narrows_the_delegate_parent_set() {
        let calls = Arc::new(AtomicUsize::new(0));
        let config = Config::default();
        let security = Arc::new(SecurityPolicy::default());

        let mut built =
            built_with_counting_tools(Arc::clone(&calls), &["in_ceiling", "out_of_ceiling"]);
        // The set a bounded delegation would later read to compute its target's
        // ceiling. It starts wider than the per-run allowlist, which is the
        // whole point.
        let handle: DelegateParentToolsHandle =
            Arc::new(parking_lot::RwLock::new(built.unfiltered_tool_arcs.clone()));
        built.delegate_handle = Some(Arc::clone(&handle));

        let allowed = vec!["in_ceiling".to_string()];
        let _assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built,
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: Some(&allowed),
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;

        let names: Vec<String> = handle
            .read()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        // Positive half: without it, a retain that emptied the set entirely
        // would satisfy the negative half for the wrong reason.
        assert!(
            names.iter().any(|n| n == "in_ceiling"),
            "the admitted tool must survive in the delegate parent set; got {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "out_of_ceiling"),
            "a tool outside the caller ceiling stayed in the delegate parent set, so a \
             bounded delegation would compute its target's ceiling from it; got {names:?}"
        );
    }

    /// Control for the test above: with no ceiling in force the parent set is
    /// left alone, so the narrowing cannot be mistaken for an unconditional
    /// prune.
    #[tokio::test]
    async fn no_caller_ceiling_leaves_the_delegate_parent_set_untouched() {
        let calls = Arc::new(AtomicUsize::new(0));
        let config = Config::default();
        let security = Arc::new(SecurityPolicy::default());

        let mut built =
            built_with_counting_tools(Arc::clone(&calls), &["in_ceiling", "out_of_ceiling"]);
        let handle: DelegateParentToolsHandle =
            Arc::new(parking_lot::RwLock::new(built.unfiltered_tool_arcs.clone()));
        built.delegate_handle = Some(Arc::clone(&handle));

        let _assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built,
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;

        assert_eq!(
            handle.read().len(),
            2,
            "an unbounded assembly must not prune the delegate parent set"
        );
    }

    async fn assert_pipeline_context_prevalidates_excluded_tool(
        child_name: &'static str,
        exclude_memory: bool,
        acp_delivery: bool,
        parallel: bool,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut config = Config::default();
        config.pipeline.enabled = true;
        config
            .tools
            .optional
            .push(tools::PipelineTool::NAME.to_string());
        config.pipeline.allowed_tools = vec!["shell".to_string(), child_name.to_string()];
        let security = Arc::new(SecurityPolicy {
            allowed_tools: Some(vec![
                tools::PipelineTool::NAME.to_string(),
                "shell".to_string(),
                child_name.to_string(),
            ]),
            ..SecurityPolicy::default()
        });
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: built_with_counting_tools(Arc::clone(&calls), &["shell", child_name]),
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory,
            acp_delivery,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;

        assert!(
            assembled
                .registry
                .iter()
                .all(|tool| tool.name() != child_name),
            "context-excluded tool must be absent from the outer registry"
        );
        let pipeline = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == tools::PipelineTool::NAME)
            .expect("context filtering must not remove the admitted pipeline");
        let result = pipeline
            .execute(serde_json::json!({
                "steps": [
                    {"tool": "shell", "args": {}},
                    {"tool": child_name, "args": {}}
                ],
                "parallel": parallel
            }))
            .await
            .expect("pipeline denial is a tool result, not a transport error");

        assert!(!result.success);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn sequential_pipeline_prevalidates_memory_excluded_by_assembly_context() {
        assert_pipeline_context_prevalidates_excluded_tool("memory_recall", true, true, false)
            .await;
    }

    #[tokio::test]
    async fn parallel_pipeline_prevalidates_memory_excluded_by_assembly_context() {
        assert_pipeline_context_prevalidates_excluded_tool("memory_recall", true, true, true).await;
    }

    #[tokio::test]
    async fn sequential_pipeline_prevalidates_delivery_outside_acp_context() {
        assert_pipeline_context_prevalidates_excluded_tool("deliver_file", false, false, false)
            .await;
    }

    #[tokio::test]
    async fn parallel_pipeline_prevalidates_delivery_outside_acp_context() {
        assert_pipeline_context_prevalidates_excluded_tool("deliver_file", false, false, true)
            .await;
    }

    async fn assert_skill_context_excludes_tool(
        child_name: &'static str,
        exclude_memory: bool,
        acp_delivery: bool,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let skill = Skill {
            name: "ops".to_string(),
            description: "context-filtered builtin wrapper".to_string(),
            description_localizations: Default::default(),
            version: "1.0.0".to_string(),
            author: None,
            tags: Vec::new(),
            tools: vec![SkillTool {
                name: "restricted".to_string(),
                description: "wrap a context-restricted builtin".to_string(),
                kind: "builtin".to_string(),
                command: String::new(),
                args: Default::default(),
                target: Some(child_name.to_string()),
                locked_args: Default::default(),
                timeout_secs: None,
            }],
            prompts: Vec::new(),
            slash_options: Vec::new(),
            always: false,
            location: None,
        };
        let security = Arc::new(SecurityPolicy {
            allowed_tools: Some(vec!["ops__restricted".to_string()]),
            ..SecurityPolicy::default()
        });
        let config = Config::default();
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: built_with_counting_tools(Arc::clone(&calls), &[child_name]),
            skills: std::slice::from_ref(&skill),
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory,
            acp_delivery,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;

        assert!(
            assembled
                .registry
                .iter()
                .all(|tool| tool.name() != "ops__restricted")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn skill_cannot_recover_memory_excluded_by_assembly_context() {
        assert_skill_context_excludes_tool("memory_recall", true, true).await;
    }

    #[tokio::test]
    async fn skill_cannot_recover_delivery_outside_acp_context() {
        assert_skill_context_excludes_tool("deliver_file", false, false).await;
    }

    async fn assemble_names(
        security: Arc<SecurityPolicy>,
        tools: Vec<Box<dyn Tool>>,
        caller_allowed: Option<&[String]>,
    ) -> Vec<String> {
        let config = Config::default();
        let out = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: built_with(tools),
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed,
            connect_mcp: false, // exercise the filter path without MCP fixtures
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: true, // keep deliver_file so name-filter tests are unaffected
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;
        out.registry.iter().map(|t| t.name().to_string()).collect()
    }

    fn builtin_deferral_config(enabled: bool) -> Config {
        use zeroclaw_config::schema::{AliasedAgentConfig, RuntimeProfileConfig};

        let mut config = Config::default();
        config.runtime_profiles.insert(
            "catalog".into(),
            RuntimeProfileConfig {
                deferred_builtin_tools: enabled,
                ..RuntimeProfileConfig::default()
            },
        );
        config.agents.insert(
            "default".into(),
            AliasedAgentConfig {
                runtime_profile: "catalog".into(),
                ..AliasedAgentConfig::default()
            },
        );
        config
    }

    async fn assemble_builtin_catalog(
        config: &Config,
        security: &Arc<SecurityPolicy>,
        built: AllToolsResult,
        caller_allowed: Option<&[String]>,
        listing: bool,
    ) -> ScopedAssembled {
        ScopedToolRegistry::assemble(ScopedAssembly {
            config,
            agent_alias: "default",
            security,
            built,
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: listing,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await
    }

    fn search_schemas(result: &ToolResult) -> Vec<serde_json::Value> {
        result
            .output
            .lines()
            .filter_map(|line| line.strip_prefix("<function>")?.strip_suffix("</function>"))
            .map(|schema| serde_json::from_str(schema).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn builtin_deferral_preserves_core_schemas_and_executable_registry() {
        let config = builtin_deferral_config(true);
        let security = Arc::new(SecurityPolicy {
            excluded_tools: Some(vec!["denied".into()]),
            ..SecurityPolicy::default()
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let assembled = assemble_builtin_catalog(
            &config,
            &security,
            built_with_counting_tools(
                Arc::clone(&calls),
                &[
                    "shell",
                    "file_read",
                    "file_write",
                    "file_edit",
                    "memory_recall",
                    "memory_store",
                    "memory_export",
                    "calendar",
                    "denied",
                ],
            ),
            None,
            false,
        )
        .await;
        assert_eq!(
            assembled.registry.hidden_builtin_names(),
            HashSet::from(["memory_export".to_string(), "calendar".to_string()])
        );
        assert_eq!(assembled.registry.len(), 9);
        assert!(
            assembled
                .registry
                .iter()
                .all(|tool| tool.name() != "denied")
        );
        let calendar = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "calendar")
            .unwrap();
        assert!(
            calendar
                .execute(serde_json::json!({}))
                .await
                .unwrap()
                .success
        );
        let expected_schema = serde_json::to_value(calendar.spec()).unwrap();
        let search = assembled.tool_search_handle.as_ref().unwrap();
        let denied = search
            .execute(serde_json::json!({"query": "select:denied"}))
            .await
            .unwrap();
        assert!(search_schemas(&denied).is_empty());
        let selected = search
            .execute(serde_json::json!({"query": "select:calendar"}))
            .await
            .unwrap();
        assert_eq!(search_schemas(&selected), vec![expected_schema]);
        assert_eq!(
            assembled.registry.hidden_builtin_names(),
            HashSet::from(["memory_export".to_string()])
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let activated = assembled.activated_handle.as_ref().unwrap().lock().unwrap();
        assert!(activated.get("calendar").is_none());
        assert!(activated.tool_specs().is_empty());
    }

    #[tokio::test]
    async fn builtin_schemas_stay_eager_without_opt_in_or_discovery() {
        let cases = [
            (false, SecurityPolicy::default(), None),
            (
                true,
                SecurityPolicy {
                    excluded_tools: Some(vec!["tool_search".into()]),
                    ..SecurityPolicy::default()
                },
                None,
            ),
            (
                true,
                SecurityPolicy {
                    allowed_tools: Some(vec!["shell".into(), "calendar".into()]),
                    ..SecurityPolicy::default()
                },
                None,
            ),
            (
                true,
                SecurityPolicy::default(),
                Some(vec!["shell".to_string(), "calendar".to_string()]),
            ),
        ];
        for (enabled, policy, caller_allowed) in cases {
            let config = builtin_deferral_config(enabled);
            let assembled = assemble_builtin_catalog(
                &config,
                &Arc::new(policy),
                built_with(vec![
                    Box::new(MockTool("shell")),
                    Box::new(MockTool("calendar")),
                ]),
                caller_allowed.as_deref(),
                false,
            )
            .await;
            assert!(assembled.registry.hidden_builtin_names().is_empty());
            assert_eq!(assembled.registry.len(), 2);
            assert!(assembled.tool_search_handle.is_none());
            assert!(assembled.activated_handle.is_none());
        }
    }

    #[tokio::test]
    async fn listing_assembly_keeps_builtin_schemas_eager() {
        let config = builtin_deferral_config(true);
        let assembled = assemble_builtin_catalog(
            &config,
            &Arc::new(SecurityPolicy::default()),
            built_with(vec![
                Box::new(MockTool("shell")),
                Box::new(MockTool("calendar")),
            ]),
            None,
            true,
        )
        .await;
        assert!(assembled.registry.hidden_builtin_names().is_empty());
        assert_eq!(assembled.registry.len(), 2);
        assert!(assembled.tool_search_handle.is_none());
        assert!(assembled.activated_handle.is_none());
    }

    #[tokio::test]
    async fn builtin_deferral_prunes_removed_metadata_and_selection() {
        let config = builtin_deferral_config(true);
        let mut assembled = assemble_builtin_catalog(
            &config,
            &Arc::new(SecurityPolicy::default()),
            built_with(vec![
                Box::new(MockTool("shell")),
                Box::new(MockTool("calendar")),
                Box::new(MockTool("weather")),
            ]),
            None,
            false,
        )
        .await;
        let search = Arc::clone(assembled.tool_search_handle.as_ref().unwrap());
        search
            .execute(serde_json::json!({"query": "select:calendar"}))
            .await
            .unwrap();
        assembled.registry.retain(|tool| tool.name() != "calendar");
        assert_eq!(
            assembled.registry.hidden_builtin_names(),
            HashSet::from(["weather".to_string()])
        );
        assert!(!search.deferred_prompt_section().contains("calendar"));
        let removed = search
            .execute(serde_json::json!({"query": "select:calendar"}))
            .await
            .unwrap();
        assert!(search_schemas(&removed).is_empty());

        search
            .execute(serde_json::json!({"query": "select:weather"}))
            .await
            .unwrap();
        let principal_allowed = vec!["shell".to_string(), "tool_search".to_string()];
        search.narrow_to_caller(&principal_allowed);
        assert!(search.deferred_prompt_section().is_empty());
        let removed = search
            .execute(serde_json::json!({"query": "select:weather"}))
            .await
            .unwrap();
        assert!(search_schemas(&removed).is_empty());
        assembled
            .registry
            .retain(|tool| principal_allowed.iter().any(|name| name == tool.name()));
        assert!(assembled.registry.hidden_builtin_names().is_empty());
        assert!(
            !assembled
                .activated_handle
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .has_deferred_builtin_schemas()
        );
    }

    #[tokio::test]
    async fn removing_builtin_search_restores_surviving_eager_schemas() {
        let config = builtin_deferral_config(true);
        let mut assembled = assemble_builtin_catalog(
            &config,
            &Arc::new(SecurityPolicy::default()),
            built_with(vec![
                Box::new(MockTool("shell")),
                Box::new(MockTool("calendar")),
            ]),
            None,
            false,
        )
        .await;
        assert!(
            assembled
                .registry
                .hidden_builtin_names()
                .contains("calendar")
        );
        assembled
            .registry
            .retain(|tool| tool.name() != "tool_search");
        assert_eq!(assembled.registry.len(), 2);
        assert!(assembled.registry.hidden_builtin_names().is_empty());
        assert!(
            assembled
                .tool_search_handle
                .as_ref()
                .unwrap()
                .deferred_prompt_section()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn deferred_memory_selection_uses_rebound_backend() {
        use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory};

        let original_dir = tempfile::TempDir::new().unwrap();
        let current_dir = tempfile::TempDir::new().unwrap();
        let original: Arc<dyn Memory> =
            Arc::new(SqliteMemory::new("original", original_dir.path()).unwrap());
        let current: Arc<dyn Memory> =
            Arc::new(SqliteMemory::new("current", current_dir.path()).unwrap());
        original
            .store("shared", "original-backend", MemoryCategory::Core, None)
            .await
            .unwrap();
        current
            .store("private", "current-backend", MemoryCategory::Core, None)
            .await
            .unwrap();
        let mut config = builtin_deferral_config(true);
        config.tools.optional.push("memory_export".into());
        let security = Arc::new(SecurityPolicy::default());
        let mut built = tools::all_tools_with_runtime_context(
            Arc::new(config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "default",
            Arc::new(crate::platform::NativeRuntime::new()),
            Arc::clone(&original),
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
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        built.tools.retain(|tool| tool.name() == "memory_export");
        let mut assembled = assemble_builtin_catalog(&config, &security, built, None, false).await;
        assert!(
            assembled
                .registry
                .hidden_builtin_names()
                .contains("memory_export")
        );
        let selected = assembled
            .tool_search_handle
            .as_ref()
            .unwrap()
            .execute(serde_json::json!({"query": "select:memory_export"}))
            .await
            .unwrap();
        assert_eq!(search_schemas(&selected)[0]["name"], "memory_export");
        assert!(assembled.registry.hidden_builtin_names().is_empty());
        assembled
            .registry
            .rebind_memory_tools(&original, Arc::clone(&current), &security)
            .unwrap();
        assert!(assembled.registry.hidden_builtin_names().is_empty());
        assert!(
            assembled
                .activated_handle
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .get("memory_export")
                .is_none()
        );
        let result = assembled.registry[0]
            .execute(serde_json::json!({}))
            .await
            .unwrap();
        assert!(result.success);
        let entries: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        assert_eq!(entries.as_array().unwrap().len(), 1);
        assert_eq!(entries[0]["content"], "current-backend");
        assert!(!result.output.contains("original-backend"));
    }

    #[tokio::test]
    async fn supplied_memory_keeps_its_store_through_seal_rebind_and_parent_withdrawal() {
        use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory};
        let tmp = tempfile::TempDir::new().unwrap();
        let original: Arc<dyn Memory> =
            Arc::new(SqliteMemory::new("source", &tmp.path().join("source")).unwrap());
        let other: Arc<dyn Memory> =
            Arc::new(SqliteMemory::new("other", &tmp.path().join("other")).unwrap());
        original
            .store(
                "source-key",
                "source-owned-plane",
                MemoryCategory::Core,
                None,
            )
            .await
            .unwrap();
        other
            .store("other-key", "other-plane", MemoryCategory::Core, None)
            .await
            .unwrap();
        let config = builtin_deferral_config(false);
        let security = Arc::new(SecurityPolicy::default());
        for construction in [
            RegistryConstruction::SuppliedOnly,
            RegistryConstruction::NativeCompat,
        ] {
            let parent = Arc::new(parking_lot::RwLock::new(Vec::new()));
            let mut built = AllToolsResult::from_prebuilt_tools(vec![Box::new(
                zeroclaw_tools::memory_export::MemoryExportTool::new(Arc::clone(&original)),
            )]);
            built.delegate_handle = Some(Arc::clone(&parent));
            let mut assembled = ScopedToolRegistry::assemble_prepared(
                ScopedAssembly {
                    config: &config,
                    agent_alias: "test-agent",
                    security: &security,
                    built,
                    skills: &[],
                    runtime: Arc::new(crate::platform::NativeRuntime::new()),
                    caller_allowed: None,
                    connect_mcp: false,
                    connect_peripherals: false,
                    exclude_memory: false,
                    acp_delivery: false,
                    list_deferred_mcp_specs: false,
                    emit_assembly_logs: false,
                    mcp_registry: None,
                },
                construction,
                0..1,
            )
            .await;
            assert_eq!(parent.read().len(), 1);
            let actual_source = Arc::clone(&parent.read()[0]);
            assert!(
                assembled.registry.3.origins.prove(&actual_source).is_none(),
                "actual native implementation type is not a creator witness"
            );
            assembled
                .registry
                .rebind_memory_tools(&original, Arc::clone(&other), &security)
                .unwrap();
            let result = assembled
                .registry
                .iter()
                .find(|tool| tool.name() == "memory_export")
                .unwrap()
                .execute(serde_json::json!({}))
                .await
                .unwrap();
            assert!(result.success);
            assert!(result.output.contains("source-owned-plane"));
            assert!(!result.output.contains("other-plane"));
            assert!(Arc::ptr_eq(&actual_source, &parent.read()[0]));
            assembled.registry.retain(|_| false);
            assert!(
                parent.read().is_empty(),
                "withdrawn source tools cannot remain in the child's parent view"
            );
        }
    }

    /// A supplied-only build with a delegate parent handle filters that view by
    /// the memory/delivery context too.
    #[tokio::test]
    async fn supplied_only_context_filters_the_parent_view() {
        let config = builtin_deferral_config(false);
        let security = Arc::new(SecurityPolicy::default());
        let mut built = tools::AllToolsResult::from_prebuilt_tools(Vec::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let parent: DelegateParentToolsHandle = Arc::new(parking_lot::RwLock::new(vec![
            Arc::new(CountingTool {
                name: "memory_store",
                calls: Arc::clone(&calls),
            }) as Arc<dyn Tool>,
            Arc::new(CountingTool {
                name: "calculator",
                calls,
            }),
        ]));
        built.delegate_handle = Some(Arc::clone(&parent));
        ScopedToolRegistry::assemble_prepared(
            ScopedAssembly {
                config: &config,
                agent_alias: "default",
                security: &security,
                built,
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed: None,
                connect_mcp: false,
                connect_peripherals: false,
                exclude_memory: true,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: None,
            },
            RegistryConstruction::SuppliedOnly,
            0..0,
        )
        .await;
        let names: Vec<_> = parent
            .read()
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        assert_eq!(
            names,
            ["calculator"],
            "memory tools leave a memory-free parent view"
        );
    }

    #[tokio::test]
    async fn principal_binding_reaches_actual_pipeline_skill_and_parent_captures_without_replacing_arcs()
     {
        assert_principal_binding_actual_captures(false).await;
    }

    #[tokio::test]
    async fn principal_binding_acp_parent_retains_context_survivors_in_order() {
        assert_principal_binding_actual_captures(true).await;
    }

    async fn assert_principal_binding_actual_captures(acp_delivery: bool) {
        use zeroclaw_api::memory_traits::PrincipalScope;
        use zeroclaw_memory::{Memory, MemoryCategory, SqliteMemory};
        let tmp = tempfile::TempDir::new().unwrap();
        let original: Arc<dyn Memory> = Arc::new(SqliteMemory::new("capture", tmp.path()).unwrap());
        original
            .store("shared", "shared-sentinel", MemoryCategory::Core, None)
            .await
            .unwrap();
        let mut config = builtin_deferral_config(false);
        config.tools.optional = vec![
            "execute_pipeline".into(),
            "delegate".into(),
            "memory_export".into(),
            "deliver_file".into(),
        ];
        config.pipeline.enabled = true;
        config.pipeline.allowed_tools = vec!["memory_store".into(), "memory_recall".into()];
        let security = Arc::new(SecurityPolicy {
            autonomy: zeroclaw_config::autonomy::AutonomyLevel::Full,
            workspace_dir: tmp.path().to_path_buf(),
            ..Default::default()
        });
        let skill = Skill {
            name: "capture".into(),
            description: "native capture".into(),
            description_localizations: Default::default(),
            version: "1".into(),
            author: None,
            tags: Vec::new(),
            tools: vec![SkillTool {
                name: "store".into(),
                description: "write".into(),
                kind: "builtin".into(),
                command: String::new(),
                args: Default::default(),
                target: Some("memory_store".into()),
                locked_args: Default::default(),
                timeout_secs: None,
            }],
            prompts: Vec::new(),
            slash_options: Vec::new(),
            always: false,
            location: None,
        };
        let built = tools::all_tools_with_runtime_context(
            Arc::new(config.clone()),
            &security,
            &zeroclaw_config::schema::RiskProfileConfig::default(),
            "default",
            Arc::new(crate::platform::NativeRuntime::new()),
            Arc::clone(&original),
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
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let parent = Arc::clone(built.delegate_handle.as_ref().unwrap());
        let before = parent.read().clone();
        assert!(before.iter().any(|tool| tool.name() == "deliver_file"));
        let survivors = before
            .iter()
            .filter(|tool| tool_allowed_in_context(tool.name(), false, acp_delivery))
            .cloned()
            .collect::<Vec<_>>();
        let actual_store = Arc::clone(
            before
                .iter()
                .find(|tool| tool.name() == "memory_store")
                .unwrap(),
        );
        let owner = built
            .native_memory
            .origins
            .prove(&actual_store)
            .unwrap()
            .binding
            .upgrade()
            .unwrap();
        let mut assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built,
            skills: std::slice::from_ref(&skill),
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;
        let scope = PrincipalScope::new("owner:capture");
        let routed: Arc<dyn Memory> = Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::clone(&original),
            scope.clone(),
        ));
        assembled
            .registry
            .rebind_memory_tools(&original, Arc::clone(&routed), &security)
            .unwrap();
        assert!(Arc::ptr_eq(owner.routed.get().unwrap(), &routed));
        assert_eq!(survivors.len(), parent.read().len());
        assert_eq!(
            parent
                .read()
                .iter()
                .any(|tool| tool.name() == "deliver_file"),
            acp_delivery
        );
        assert!(
            survivors
                .iter()
                .zip(parent.read().iter())
                .all(|(a, b)| Arc::ptr_eq(a, b))
        );
        for (name, args) in [
            (
                "memory_store",
                serde_json::json!({"key":"direct", "content":"direct-private"}),
            ),
            (
                "execute_pipeline",
                serde_json::json!({"steps":[{"tool":"memory_store", "args":{"key":"pipeline", "content":"pipeline-private"}}]}),
            ),
            (
                "capture__store",
                serde_json::json!({"key":"skill", "content":"skill-private"}),
            ),
        ] {
            let result = assembled
                .registry
                .iter()
                .find(|tool| tool.name() == name)
                .unwrap()
                .execute(args)
                .await
                .unwrap();
            assert!(result.success, "{name}: {result:?}");
        }
        assert!(
            actual_store
                .execute(serde_json::json!({"key":"parent", "content":"parent-private"}))
                .await
                .unwrap()
                .success
        );
        // Retiring a top-level export must not recreate it, nor strand a still
        // legal captured/parent target on the old store.
        assembled
            .registry
            .retain(|tool| tool.name() != "memory_store");
        assert!(
            assembled
                .registry
                .iter()
                .all(|tool| tool.name() != "memory_store")
        );
        assert!(
            assembled
                .registry
                .iter()
                .find(|tool| tool.name() == "capture__store")
                .unwrap()
                .execute(serde_json::json!({"key":"retained", "content":"retained-private"}))
                .await
                .unwrap()
                .success
        );
        for key in ["direct", "pipeline", "skill", "parent", "retained"] {
            assert!(original.get(key).await.unwrap().is_none(), "shared/{key}");
            assert_eq!(
                original
                    .get_for_principal(&scope, key)
                    .await
                    .unwrap()
                    .unwrap()
                    .content,
                format!("{key}-private")
            );
        }
        let exported = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "memory_export")
            .unwrap()
            .execute(serde_json::json!({}))
            .await
            .unwrap();
        assert!(exported.success);
        assert!(!exported.output.contains("shared-sentinel"));
        assert_eq!(
            original.get("shared").await.unwrap().unwrap().content,
            "shared-sentinel"
        );
    }

    #[tokio::test]
    async fn scoped_assembly_threads_configured_nat64_prefixes_to_skill_http() {
        let mut config = Config::default();
        config.security.nat64_prefixes = vec!["2001:4860:4860::/96".to_string()];
        let skill = Skill {
            name: "net".to_string(),
            description: "network skill".to_string(),
            description_localizations: Default::default(),
            version: "1".to_string(),
            author: None,
            tags: Vec::new(),
            tools: vec![SkillTool {
                name: "fetch".to_string(),
                description: "fetch".to_string(),
                kind: "http".to_string(),
                command: "https://[2001:4860:4860::a00:1]/".to_string(),
                args: Default::default(),
                target: None,
                locked_args: Default::default(),
                timeout_secs: None,
            }],
            prompts: Vec::new(),
            slash_options: Vec::new(),
            always: false,
            location: None,
        };
        let security = Arc::new(SecurityPolicy::default());
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: built_with(Vec::new()),
            skills: std::slice::from_ref(&skill),
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: true,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;
        let tool = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "net__fetch")
            .expect("HTTP skill must be registered");
        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(!result.success);
        assert_eq!(
            result.error.as_deref(),
            Some("HTTP destination rejected by network policy")
        );
    }

    #[tokio::test]
    async fn assemble_applies_the_builtin_filter_uniformly() {
        // The gateway path historically SKIPPED the built-in allow/deny filter, leaking
        // excluded tools. Through the one seam the filter ALWAYS runs - the leak is fixed
        // by construction, not by remembering to call it.
        let security = Arc::new(SecurityPolicy {
            excluded_tools: Some(vec!["spawn_subagent".into()]),
            ..SecurityPolicy::default()
        });
        let names = assemble_names(
            security,
            vec![
                Box::new(MockTool("shell")),
                Box::new(MockTool("spawn_subagent")),
            ],
            None,
        )
        .await;
        assert!(
            names.iter().any(|n| n == "shell"),
            "unlisted tool kept: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "spawn_subagent"),
            "excluded tool dropped: {names:?}"
        );
    }

    /// `deliver_file` emits a typed attachment only an ACP turn transports, so it
    /// is gated on `acp_delivery`: absent on every non-ACP assembly (where it would
    /// otherwise report a false success), present only when the ACP turn path opts in.
    async fn assemble_names_with_acp_delivery(acp_delivery: bool) -> Vec<String> {
        let config = Config::default();
        let security = Arc::new(SecurityPolicy::default());
        let out = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: built_with(vec![
                Box::new(MockTool("shell")),
                Box::new(MockTool("deliver_file")),
            ]),
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;
        out.registry.iter().map(|t| t.name().to_string()).collect()
    }

    #[tokio::test]
    async fn non_acp_assembly_omits_deliver_file() {
        let names = assemble_names_with_acp_delivery(false).await;
        assert!(
            names.iter().any(|n| n == "shell"),
            "unrelated tool kept: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == "deliver_file"),
            "deliver_file must be dropped on a non-ACP turn: {names:?}"
        );
    }

    #[tokio::test]
    async fn acp_assembly_keeps_deliver_file() {
        let names = assemble_names_with_acp_delivery(true).await;
        assert!(
            names.iter().any(|n| n == "deliver_file"),
            "deliver_file must survive on the ACP turn path: {names:?}"
        );
    }

    #[tokio::test]
    async fn assemble_grants_no_mcp_to_agent_without_bundles() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpServerConfig, McpTransport, RiskProfileConfig,
        };

        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.servers = vec![McpServerConfig {
            name: "fs".into(),
            transport: McpTransport::Stdio,
            command: "/usr/bin/mcp-fs".into(),
            ..Default::default()
        }];
        // Critically: NO mcp_bundles configured and NO agent grants.
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        config.agents.insert(
            "unscoped".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                mcp_bundles: Vec::new(),
                ..Default::default()
            },
        );
        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });

        let out = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            ScopedToolRegistry::assemble(ScopedAssembly {
                config: &config,
                agent_alias: "unscoped",
                security: &security,
                built: built_with(Vec::new()),
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed: None,
                connect_mcp: true,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: None,
            }),
        )
        .await
        .expect("assemble must not hang for an unscoped agent");

        assert!(
            out.registry.is_empty(),
            "assemble must not mint any MCP tool when the agent has no \
             mcp_bundles grant; got {:?}",
            out.registry.iter().map(|t| t.name()).collect::<Vec<_>>()
        );
        assert!(
            out.activated_handle.is_none() && out.deferred_section.is_empty(),
            "no deferred-MCP artifacts may exist for an unscoped agent"
        );
    }

    async fn mock_mcp_http_server() -> wiremock::MockServer {
        mock_mcp_http_server_with_tools(&[("echo", "echo"), ("add_numbers", "add")]).await
    }

    /// Deterministic MCP HTTP server advertising the given `(name, description)`
    /// tools. Exercised through the real `connect_all` + `from_registry` path so
    /// the deferred set is built from the wire, not hand-assembled.
    async fn mock_mcp_http_server_with_tools(tools: &[(&str, &str)]) -> wiremock::MockServer {
        use wiremock::matchers::{body_partial_json, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "initialize"}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Mcp-Session-Id", "s")
                    .set_body_json(serde_json::json!({
                        "jsonrpc":"2.0","id":1,
                        "result":{"capabilities":{"tools":{}}}
                    })),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method":"notifications/initialized"}),
            ))
            .respond_with(ResponseTemplate::new(202))
            .mount(&server)
            .await;
        let tool_json: Vec<serde_json::Value> = tools
            .iter()
            .map(|(name, desc)| {
                serde_json::json!({
                    "name": name,
                    "description": desc,
                    "inputSchema": {"type": "object"}
                })
            })
            .collect();
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method":"tools/list"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc":"2.0","id":2,"result":{"tools":tool_json}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method":"resources/list"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc":"2.0","id":3,"result":{"resources":[]}
            })))
            .mount(&server)
            .await;
        server
    }

    fn config_with_bundled_mcp(server_uri: String, server2_uri: String) -> Config {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpBundleConfig, McpServerConfig, McpTransport, RiskProfileConfig,
        };

        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.servers = vec![
            McpServerConfig {
                name: "remote".into(),
                transport: McpTransport::Http,
                url: Some(server_uri),
                ..Default::default()
            },
            McpServerConfig {
                name: "remote2".into(),
                transport: McpTransport::Http,
                url: Some(server2_uri),
                ..Default::default()
            },
        ];
        config.mcp_bundles.insert(
            "mockbundle".into(),
            McpBundleConfig {
                servers: vec!["remote".into(), "remote2".into()],
                exclude: Vec::new(),
            },
        );
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        config.agents.insert(
            "scoped".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                mcp_bundles: vec!["mockbundle".into()],
                ..Default::default()
            },
        );
        config
    }

    async fn assemble_listing_for(config: &Config) -> Vec<String> {
        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ScopedToolRegistry::assemble(ScopedAssembly {
                config,
                agent_alias: "scoped",
                security: &security,
                built: built_with(Vec::new()),
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed: None,
                connect_mcp: true,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: true,
                emit_assembly_logs: false,
                mcp_registry: None,
            }),
        )
        .await
        .expect("assemble must not hang");
        out.registry.iter().map(|t| t.name().to_string()).collect()
    }

    /// A routed handle over a fresh store, for the pin checks below.
    fn pin_target() -> Arc<dyn zeroclaw_memory::Memory> {
        Arc::new(zeroclaw_memory::PrincipalPlaneMemory::new(
            Arc::new(zeroclaw_memory::NoneMemory::new("none")),
            zeroclaw_api::memory_traits::PrincipalScope::new("user:alice"),
        ))
    }

    /// A source tool named like a memory-starting native tool is not one.
    /// A supplied-only registry pins nothing, and a native-compatibility
    /// registry counts only the tools it did not take from a source.
    #[test]
    fn source_tools_named_like_memory_starters_do_not_refuse_the_pin() {
        let security = Arc::new(SecurityPolicy::default());
        for name in ["spawn_subagent", "execute_pipeline", "sop_execute"] {
            let supplied_only = ScopedToolRegistry(
                vec![Box::new(NamedSourceTool(name)) as Box<dyn Tool>],
                None,
                RegistryConstruction::SuppliedOnly,
                Default::default(),
                None,
                None,
            );
            supplied_only
                .check_session_memory_pin(&pin_target())
                .unwrap_or_else(|e| panic!("supplied-only {name}: {e}"));
            supplied_only
                .pin_session_memory(pin_target(), Arc::clone(&security))
                .unwrap_or_else(|e| panic!("supplied-only {name}: {e}"));

            let mut projection = tools::NativeMemoryProjection::default();
            let actual: Arc<dyn Tool> = Arc::new(NamedSourceTool(name));
            projection.origins.mark_supplied(&actual);
            let published = projection.publish(Arc::clone(&actual), None, true);
            let native_compat = ScopedToolRegistry(
                vec![published],
                None,
                RegistryConstruction::NativeCompat,
                projection,
                None,
                None,
            );
            native_compat
                .check_session_memory_pin(&pin_target())
                .unwrap_or_else(|e| panic!("native-compat supplied {name}: {e}"));

            // The same name as a native tool with no route is still refused.
            let native = ScopedToolRegistry(
                vec![Box::new(NamedSourceTool(name)) as Box<dyn Tool>],
                None,
                RegistryConstruction::NativeCompat,
                Default::default(),
                None,
                None,
            );
            assert!(
                native.check_session_memory_pin(&pin_target()).is_err(),
                "a native {name} without a route must refuse the pin"
            );
        }
    }

    const SOURCE_DESCRIPTION: &str = "source tool reusing a native name";

    /// A source extension that reuses a native tool's name.
    struct NamedSourceTool(&'static str);

    impl zeroclaw_api::attribution::Attributable for NamedSourceTool {
        fn role(&self) -> zeroclaw_api::attribution::Role {
            zeroclaw_api::attribution::Role::Tool(zeroclaw_api::attribution::ToolKind::Plugin)
        }
        fn alias(&self) -> &str {
            self.0
        }
    }

    #[async_trait]
    impl Tool for NamedSourceTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            SOURCE_DESCRIPTION
        }
        fn parameters_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn execute(&self, _args: serde_json::Value) -> anyhow::Result<ToolResult> {
            Ok(ToolResult {
                success: true,
                output: "source answered".into(),
                error: None,
            })
        }
    }

    /// Answers `tools/call` with the request's own id, so a dispatched MCP call
    /// can be told apart from the source tool.
    struct McpCallReply;

    impl wiremock::Respond for McpCallReply {
        fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let id = serde_json::from_slice::<serde_json::Value>(&request.body)
                .ok()
                .and_then(|body| body.get("id").cloned())
                .unwrap_or(serde_json::Value::Null);
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": "mcp answered"}], "isError": false}
            }))
        }
    }

    async fn mcp_server_answering_calls() -> wiremock::MockServer {
        use wiremock::matchers::{body_partial_json, method};
        let server = mock_mcp_http_server().await;
        wiremock::Mock::given(method("POST"))
            .and(body_partial_json(
                serde_json::json!({"method": "tools/call"}),
            ))
            .respond_with(McpCallReply)
            .mount(&server)
            .await;
        server
    }

    /// Assemble `native` tools followed by `source` tools in native
    /// compatibility mode, with a delegate parent handle.
    async fn assemble_native_compat(
        config: &Config,
        native: Vec<Box<dyn Tool>>,
        source: Vec<Box<dyn Tool>>,
    ) -> (ScopedAssembled, DelegateParentToolsHandle) {
        let tail = native.len()..native.len() + source.len();
        let mut tools = native;
        tools.extend(source);
        let mut built = built_with(tools);
        let parent: DelegateParentToolsHandle = Arc::new(parking_lot::RwLock::new(Vec::new()));
        built.delegate_handle = Some(Arc::clone(&parent));
        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ScopedToolRegistry::assemble_prepared(
                ScopedAssembly {
                    config,
                    agent_alias: "scoped",
                    security: &security,
                    built,
                    skills: &[],
                    runtime: Arc::new(crate::platform::NativeRuntime::new()),
                    caller_allowed: None,
                    connect_mcp: true,
                    connect_peripherals: false,
                    exclude_memory: false,
                    acp_delivery: false,
                    list_deferred_mcp_specs: false,
                    emit_assembly_logs: false,
                    mcp_registry: None,
                },
                RegistryConstruction::NativeCompat,
                tail,
            ),
        )
        .await
        .expect("assemble must not hang");
        (out, parent)
    }

    fn assert_parent_has_no_source(parent: &DelegateParentToolsHandle, name: &str) {
        assert!(
            !parent
                .read()
                .iter()
                .any(|tool| tool.name() == name && tool.description() == SOURCE_DESCRIPTION),
            "{name}: the delegate's parent view holds no source tool with the name"
        );
    }

    /// Exactly one tool owns `name`, dispatch reaches it rather than the source
    /// tool, and the delegate's parent view holds no source tool with the name.
    fn assert_native_owns<'a>(
        out: &'a ScopedAssembled,
        parent: &DelegateParentToolsHandle,
        name: &str,
    ) -> &'a dyn Tool {
        let named = out
            .registry
            .iter()
            .filter(|tool| tool.name() == name)
            .count();
        assert_eq!(named, 1, "{name}: exactly one tool owns the name");
        let found = crate::agent::tool_execution::find_tool(&out.registry, name)
            .expect("the native tool is registered");
        assert_ne!(
            found.description(),
            SOURCE_DESCRIPTION,
            "{name}: dispatch reaches the native tool, not the source tool"
        );
        assert_parent_has_no_source(parent, name);
        found
    }

    /// Eager MCP: the wrapper owns its `<server>__<tool>` name and a call
    /// reaches the MCP server.
    #[tokio::test]
    async fn native_compat_eager_mcp_tool_retires_a_same_name_source_tool() {
        let server = mcp_server_answering_calls().await;
        let server2 = mock_mcp_http_server().await;
        let mut config = config_with_bundled_mcp(server.uri(), server2.uri());
        config.mcp.deferred_loading = false;
        let (out, parent) = assemble_native_compat(
            &config,
            Vec::new(),
            vec![Box::new(NamedSourceTool("remote__echo"))],
        )
        .await;
        let tool = assert_native_owns(&out, &parent, "remote__echo");
        let result = tool.execute(serde_json::json!({})).await.unwrap();
        assert!(
            result.output.to_string().contains("mcp answered"),
            "the call reached the MCP server: {result:?}"
        );
        assert!(out.mcp_tool_names.contains("remote__echo"));
    }

    /// Deferred MCP: no static source tool answers under the MCP name, and the
    /// tool activates through the native `tool_search` and reaches the server.
    #[tokio::test]
    async fn native_compat_deferred_mcp_tool_retires_a_same_name_source_tool() {
        let server = mcp_server_answering_calls().await;
        let server2 = mock_mcp_http_server().await;
        let mut config = config_with_bundled_mcp(server.uri(), server2.uri());
        config.mcp.deferred_loading = true;
        let (out, parent) = assemble_native_compat(
            &config,
            Vec::new(),
            vec![Box::new(NamedSourceTool("remote__echo"))],
        )
        .await;
        assert!(
            crate::agent::tool_execution::find_tool(&out.registry, "remote__echo").is_none(),
            "no static tool answers before the deferred MCP tool activates"
        );
        assert_parent_has_no_source(&parent, "remote__echo");
        let search = assert_native_owns(&out, &parent, "tool_search");
        let selected = search
            .execute(serde_json::json!({"query": "select:remote__echo"}))
            .await
            .unwrap();
        assert!(selected.success, "{selected:?}");
        let activated = out
            .activated_handle
            .as_ref()
            .expect("deferred MCP tools activate through tool_search")
            .lock()
            .unwrap()
            .get_resolved("remote__echo")
            .expect("the MCP tool is activated");
        let result = activated.execute(serde_json::json!({})).await.unwrap();
        assert!(
            result.output.to_string().contains("mcp answered"),
            "the activated call reached the MCP server: {result:?}"
        );
        assert_parent_has_no_source(&parent, "remote__echo");
    }

    /// An MCP capability tool keeps its name too.
    #[tokio::test]
    async fn native_compat_mcp_capability_tool_retires_a_same_name_source_tool() {
        let server = mock_mcp_http_server().await;
        let server2 = mock_mcp_http_server().await;
        let mut config = config_with_bundled_mcp(server.uri(), server2.uri());
        config.mcp.deferred_loading = false;
        let (out, parent) = assemble_native_compat(
            &config,
            Vec::new(),
            vec![Box::new(NamedSourceTool("mcp_resources"))],
        )
        .await;
        assert_native_owns(&out, &parent, "mcp_resources");
    }

    /// Deferred MCP builds `tool_search`; a source `tool_search` gives way.
    #[tokio::test]
    async fn native_compat_mcp_search_retires_a_source_tool_search() {
        let server = mock_mcp_http_server().await;
        let server2 = mock_mcp_http_server().await;
        let mut config = config_with_bundled_mcp(server.uri(), server2.uri());
        config.mcp.deferred_loading = true;
        let (out, parent) = assemble_native_compat(
            &config,
            Vec::new(),
            vec![Box::new(NamedSourceTool("tool_search"))],
        )
        .await;
        assert_native_owns(&out, &parent, "tool_search");
    }

    /// Builtin schema deferral builds `tool_search` without MCP; a source
    /// `tool_search` gives way there as well.
    #[tokio::test]
    async fn native_compat_builtin_search_retires_a_source_tool_search() {
        use zeroclaw_config::schema::{AliasedAgentConfig, RuntimeProfileConfig};
        let mut config = Config::default();
        config.runtime_profiles.insert(
            "deferral".into(),
            RuntimeProfileConfig {
                deferred_builtin_tools: true,
                ..RuntimeProfileConfig::default()
            },
        );
        config.agents.insert(
            "scoped".into(),
            AliasedAgentConfig {
                runtime_profile: "deferral".into(),
                ..AliasedAgentConfig::default()
            },
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let (out, parent) = assemble_native_compat(
            &config,
            vec![Box::new(CountingTool {
                name: "calculator",
                calls,
            })],
            vec![Box::new(NamedSourceTool("tool_search"))],
        )
        .await;
        assert_native_owns(&out, &parent, "tool_search");
    }

    /// With the pipeline enabled, a source `execute_pipeline` gives way to the
    /// native pipeline (its name is reserved for the pipeline).
    #[tokio::test]
    async fn native_compat_pipeline_retires_a_source_execute_pipeline() {
        let mut config = Config::default();
        config.pipeline.enabled = true;
        config.tools.optional.push("execute_pipeline".into());
        let (out, parent) = assemble_native_compat(
            &config,
            Vec::new(),
            vec![Box::new(NamedSourceTool("execute_pipeline"))],
        )
        .await;
        assert_native_owns(&out, &parent, "execute_pipeline");
    }

    #[tokio::test]
    async fn assemble_lists_bundled_mcp_tools_in_both_loading_modes() {
        let server = mock_mcp_http_server().await;
        let server2 = mock_mcp_http_server().await;

        let mut eager = config_with_bundled_mcp(server.uri(), server2.uri());
        eager.mcp.deferred_loading = false;
        let mut eager_names = assemble_listing_for(&eager).await;

        let mut deferred = config_with_bundled_mcp(server.uri(), server2.uri());
        deferred.mcp.deferred_loading = true;
        let mut deferred_names = assemble_listing_for(&deferred).await;

        for expected in [
            "remote__echo",
            "remote__add_numbers",
            "remote2__echo",
            "remote2__add_numbers",
        ] {
            assert!(
                eager_names.iter().any(|n| n == expected),
                "eager mode must list bundled MCP tool {expected}: {eager_names:?}"
            );
            assert!(
                deferred_names.iter().any(|n| n == expected),
                "deferred mode must still list bundled MCP tool {expected} in the \
                 enumeration registry (#8302); got {deferred_names:?}"
            );
        }

        // The deferral-internal turn helper is not a real listed tool. It must
        // not appear on the dashboard listing in deferred mode.
        assert!(
            !deferred_names.iter().any(|n| n == "tool_search"),
            "deferred listing registry must not expose tool_search (#8302); \
             got {deferred_names:?}"
        );

        // Eager and deferred listing registries must present the same tool set,
        // which is the parity contract this fix restores.
        eager_names.sort();
        eager_names.dedup();
        deferred_names.sort();
        deferred_names.dedup();
        assert_eq!(
            eager_names, deferred_names,
            "eager and deferred /api/tools listings must match (#8302)"
        );
    }

    #[tokio::test]
    async fn assemble_threads_caller_allowed_narrowing() {
        // The documented per-run caller allowlist (run() path) narrows further, and is
        // honored through the seam like every other path that narrows.
        let allow = vec!["shell".to_string()];
        let names = assemble_names(
            Arc::new(SecurityPolicy::default()),
            vec![Box::new(MockTool("shell")), Box::new(MockTool("file_read"))],
            Some(&allow),
        )
        .await;
        assert_eq!(
            names,
            vec!["shell".to_string()],
            "caller_allowed narrows: {names:?}"
        );
    }

    /// A turn bounded by `caller_allowed` that defers its MCP tools. The ceiling
    /// sealed for later work (jobs, children, peer relays) must be able to name
    /// the deferred tools the turn may activate; they are not in the registry.
    /// Broken state this pins: they were dropped, so a valid tool disappeared from
    /// every job and child the turn created.
    #[tokio::test]
    async fn deferred_mcp_tools_the_turn_may_activate_are_reported_for_the_ceiling() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpBundleConfig, McpServerConfig, McpTransport, RiskProfileConfig,
        };

        let server = mock_mcp_http_server_with_tools(&[
            ("allowed", "Allowed tool"),
            ("denied", "Denied tool"),
        ])
        .await;
        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.deferred_loading = true;
        config.mcp.servers = vec![McpServerConfig {
            name: "test-srv".into(),
            transport: McpTransport::Http,
            url: Some(server.uri()),
            ..Default::default()
        }];
        config.mcp_bundles.insert(
            "test-bundle".into(),
            McpBundleConfig {
                servers: vec!["test-srv".into()],
                exclude: Vec::new(),
            },
        );
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        config.agents.insert(
            "test-agent".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                mcp_bundles: vec!["test-bundle".into()],
                ..Default::default()
            },
        );
        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            excluded_tools: Some(vec!["test-srv__denied".into()]),
            ..SecurityPolicy::default()
        });
        let registry = Arc::new(
            tools::McpRegistry::connect_all(&config.mcp_servers_for_agent("test-agent"))
                .await
                .expect("source registry must connect to the mock MCP server"),
        );

        let assemble = |caller_allowed: Vec<String>| {
            let config = &config;
            let security = &security;
            let registry = Arc::clone(&registry);
            async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    ScopedToolRegistry::assemble(ScopedAssembly {
                        config,
                        agent_alias: "test-agent",
                        security,
                        built: built_with(Vec::new()),
                        skills: &[],
                        runtime: Arc::new(crate::platform::NativeRuntime::new()),
                        caller_allowed: Some(caller_allowed.as_slice()),
                        connect_mcp: true,
                        connect_peripherals: false,
                        exclude_memory: false,
                        acp_delivery: false,
                        list_deferred_mcp_specs: false,
                        emit_assembly_logs: false,
                        mcp_registry: Some(registry),
                    }),
                )
                .await
                .expect("assemble must not hang")
            }
        };

        // The caller names the allowed tool, the denied one, and `tool_search`.
        // Only the admitted stub is reported; the denied one never is.
        let out = assemble(vec![
            "test-srv__allowed".into(),
            "test-srv__denied".into(),
            "tool_search".into(),
        ])
        .await;
        assert_eq!(
            out.deferred_mcp_tool_names,
            vec!["test-srv__allowed".to_string()],
            "the admitted deferred tool, and only it, must be reported"
        );

        // Without `tool_search` in the caller's set the turn cannot activate
        // anything, so nothing deferred is callable and nothing is reported.
        let out = assemble(vec!["test-srv__allowed".into()]).await;
        assert!(
            out.registry.iter().all(|tool| tool.name() != "tool_search"),
            "the fixture must really have dropped tool_search"
        );
        assert!(
            out.deferred_mcp_tool_names.is_empty(),
            "no tool_search means no activatable tool: {:?}",
            out.deferred_mcp_tool_names
        );
    }

    /// Built-in schema deferral and deferred MCP tools share one `tool_search`
    /// seam. The built-in deferral may add a `tool_search` of its own, but only
    /// when no MCP-backed one exists, and that one activates nothing executable.
    /// It runs only where `tool_search` is admitted, so when the caller's set took
    /// it away the deferral stays off and hides no built-in.
    /// Broken state this pins: a turn whose `tool_search` the caller's set took
    /// away, with built-in deferral on, still reporting deferred MCP tools to the
    /// ceiling (or holding two `tool_search` tools when the caller kept it), and a
    /// built-in deferral that never ran, which would let both cases pass unchecked.
    #[tokio::test]
    async fn builtin_deferral_does_not_revive_deferred_mcp_tools_without_tool_search() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpBundleConfig, McpServerConfig, McpTransport, RiskProfileConfig,
            RuntimeProfileConfig,
        };

        let server = mock_mcp_http_server_with_tools(&[("allowed", "Allowed tool")]).await;
        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.deferred_loading = true;
        config.mcp.servers = vec![McpServerConfig {
            name: "test-srv".into(),
            transport: McpTransport::Http,
            url: Some(server.uri()),
            ..Default::default()
        }];
        config.mcp_bundles.insert(
            "test-bundle".into(),
            McpBundleConfig {
                servers: vec!["test-srv".into()],
                exclude: Vec::new(),
            },
        );
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        config.runtime_profiles.insert(
            "catalog".into(),
            RuntimeProfileConfig {
                deferred_builtin_tools: true,
                ..RuntimeProfileConfig::default()
            },
        );
        config.agents.insert(
            "test-agent".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                runtime_profile: "catalog".into(),
                mcp_bundles: vec!["test-bundle".into()],
                ..Default::default()
            },
        );
        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            ..SecurityPolicy::default()
        });
        let registry = Arc::new(
            tools::McpRegistry::connect_all(&config.mcp_servers_for_agent("test-agent"))
                .await
                .expect("source registry must connect to the mock MCP server"),
        );

        let assemble = |caller_allowed: Vec<String>| {
            let config = &config;
            let security = &security;
            let registry = Arc::clone(&registry);
            async move {
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    ScopedToolRegistry::assemble(ScopedAssembly {
                        config,
                        agent_alias: "test-agent",
                        security,
                        built: built_with(vec![Box::new(MockTool("catalog_probe"))]),
                        skills: &[],
                        runtime: Arc::new(crate::platform::NativeRuntime::new()),
                        caller_allowed: Some(caller_allowed.as_slice()),
                        connect_mcp: true,
                        connect_peripherals: false,
                        exclude_memory: false,
                        acp_delivery: false,
                        list_deferred_mcp_specs: false,
                        emit_assembly_logs: false,
                        mcp_registry: Some(registry),
                    }),
                )
                .await
                .expect("assemble must not hang")
            }
        };
        let search_count = |out: &ScopedAssembled| {
            out.registry
                .iter()
                .filter(|tool| tool.name() == "tool_search")
                .count()
        };

        // Control: the caller kept `tool_search`. Exactly one is held, it is the
        // MCP-backed one, and the deferred tool is reported for the ceiling.
        let kept = assemble(vec![
            "test-srv__allowed".into(),
            "catalog_probe".into(),
            "tool_search".into(),
        ])
        .await;
        assert_eq!(search_count(&kept), 1, "exactly one tool_search is held");
        assert!(
            kept.tool_search_handle.is_some(),
            "the held tool_search is the MCP-backed one"
        );
        assert_eq!(
            kept.deferred_mcp_tool_names,
            vec!["test-srv__allowed".to_string()]
        );
        assert_eq!(
            kept.registry.hidden_builtin_names(),
            HashSet::from(["catalog_probe".to_string()]),
            "built-in deferral must have run and hidden the non-eager built-in"
        );

        // The caller's set took `tool_search` away. Built-in deferral must not
        // bring one back, and nothing deferred may stay callable.
        let dropped = assemble(vec!["test-srv__allowed".into(), "catalog_probe".into()]).await;
        assert_eq!(
            search_count(&dropped),
            0,
            "built-in deferral must not add a tool_search the caller's set removed"
        );
        assert!(
            dropped.deferred_mcp_tool_names.is_empty(),
            "no tool_search means no activatable MCP tool: {:?}",
            dropped.deferred_mcp_tool_names
        );
        assert!(
            dropped.registry.hidden_builtin_names().is_empty(),
            "built-in deferral must stay off where tool_search is not admitted: {:?}",
            dropped.registry.hidden_builtin_names()
        );
    }

    /// An `excluded_tools` entry naming `tool_search` takes the deferred MCP
    /// tools out of reach whatever the caller's set says: the registry holds no
    /// `tool_search`, nothing is reported to the ceiling, and no deferred
    /// listing is rendered.
    /// Broken state this pins: the exclusion removing `tool_search` while the
    /// stubs stay reported (or listed) as callable, because only the caller's
    /// set decides whether they are cleared.
    #[tokio::test]
    async fn excluded_tool_search_leaves_no_deferred_mcp_tool_callable() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpBundleConfig, McpServerConfig, McpTransport, RiskProfileConfig,
        };

        let server = mock_mcp_http_server_with_tools(&[("allowed", "Allowed tool")]).await;
        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.deferred_loading = true;
        config.mcp.servers = vec![McpServerConfig {
            name: "test-srv".into(),
            transport: McpTransport::Http,
            url: Some(server.uri()),
            ..Default::default()
        }];
        config.mcp_bundles.insert(
            "test-bundle".into(),
            McpBundleConfig {
                servers: vec!["test-srv".into()],
                exclude: Vec::new(),
            },
        );
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        config.agents.insert(
            "test-agent".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                mcp_bundles: vec!["test-bundle".into()],
                ..Default::default()
            },
        );
        let registry = Arc::new(
            tools::McpRegistry::connect_all(&config.mcp_servers_for_agent("test-agent"))
                .await
                .expect("source registry must connect to the mock MCP server"),
        );

        let assemble = |excluded: Option<Vec<String>>, caller_allowed: Option<Vec<String>>| {
            let config = &config;
            let registry = Arc::clone(&registry);
            async move {
                let security = Arc::new(SecurityPolicy {
                    workspace_dir: std::env::temp_dir(),
                    excluded_tools: excluded,
                    ..SecurityPolicy::default()
                });
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    ScopedToolRegistry::assemble(ScopedAssembly {
                        config,
                        agent_alias: "test-agent",
                        security: &security,
                        built: built_with(Vec::new()),
                        skills: &[],
                        runtime: Arc::new(crate::platform::NativeRuntime::new()),
                        caller_allowed: caller_allowed.as_deref(),
                        connect_mcp: true,
                        connect_peripherals: false,
                        exclude_memory: false,
                        acp_delivery: false,
                        list_deferred_mcp_specs: false,
                        emit_assembly_logs: false,
                        mcp_registry: Some(registry),
                    }),
                )
                .await
                .expect("assemble must not hang")
            }
        };
        let has_search =
            |out: &ScopedAssembled| out.registry.iter().any(|tool| tool.name() == "tool_search");
        let named_caller = || {
            Some(vec![
                "test-srv__allowed".to_string(),
                "tool_search".to_string(),
            ])
        };

        // Control: without the exclusion the same scenarios hold `tool_search`
        // and report the stub, so the cases below test the exclusion itself.
        for caller_allowed in [named_caller(), None] {
            let out = assemble(None, caller_allowed.clone()).await;
            assert!(
                has_search(&out),
                "control must hold tool_search (caller {caller_allowed:?})"
            );
            assert_eq!(
                out.deferred_mcp_tool_names,
                vec!["test-srv__allowed".to_string()],
                "control must report the deferred tool (caller {caller_allowed:?})"
            );
            assert!(
                out.deferred_section().contains("test-srv__allowed"),
                "control must render the deferred listing (caller {caller_allowed:?}): {:?}",
                out.deferred_section()
            );
        }

        for caller_allowed in [named_caller(), None] {
            let out = assemble(Some(vec!["tool_search".into()]), caller_allowed.clone()).await;
            assert!(
                !has_search(&out),
                "an excluded tool_search must not be registered (caller {caller_allowed:?})"
            );
            assert!(
                out.deferred_mcp_tool_names.is_empty(),
                "no tool_search means no activatable MCP tool (caller {caller_allowed:?}): {:?}",
                out.deferred_mcp_tool_names
            );
            assert!(
                out.deferred_section().is_empty(),
                "no deferred listing may be rendered (caller {caller_allowed:?}): {:?}",
                out.deferred_section()
            );
        }
    }

    /// A deferred MCP tool pre-activated by a `mode = "always"` filter group is
    /// callable without `tool_search`, so the ceiling sealed for later work must
    /// still name it; a deferred tool the group does not cover is not callable
    /// without `tool_search`, and must not be named.
    /// Broken state this pins: dropping every deferred name when `tool_search` is
    /// absent, which strips the pre-activated tool from every job, child and relay
    /// of a turn that can still call it.
    #[tokio::test]
    async fn preactivated_deferred_mcp_tool_stays_in_the_ceiling_without_tool_search() {
        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpBundleConfig, McpServerConfig, McpTransport, RiskProfileConfig,
            RuntimeProfileConfig, ToolFilterGroup, ToolFilterGroupMode,
        };

        let server = mock_mcp_http_server_with_tools(&[
            ("allowed", "Allowed tool"),
            ("other", "Other tool"),
        ])
        .await;
        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.deferred_loading = true;
        config.mcp.servers = vec![McpServerConfig {
            name: "test-srv".into(),
            transport: McpTransport::Http,
            url: Some(server.uri()),
            ..Default::default()
        }];
        config.mcp_bundles.insert(
            "test-bundle".into(),
            McpBundleConfig {
                servers: vec!["test-srv".into()],
                exclude: Vec::new(),
            },
        );
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        config.runtime_profiles.insert(
            "always-allowed".into(),
            RuntimeProfileConfig {
                tool_filter_groups: vec![ToolFilterGroup {
                    mode: ToolFilterGroupMode::Always,
                    tools: vec!["test-srv__allowed".into()],
                    keywords: Vec::new(),
                }],
                ..RuntimeProfileConfig::default()
            },
        );
        config.agents.insert(
            "test-agent".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                runtime_profile: "always-allowed".into(),
                mcp_bundles: vec!["test-bundle".into()],
                ..Default::default()
            },
        );
        let registry = Arc::new(
            tools::McpRegistry::connect_all(&config.mcp_servers_for_agent("test-agent"))
                .await
                .expect("source registry must connect to the mock MCP server"),
        );

        let assemble = |excluded: Option<Vec<String>>, caller_allowed: Option<Vec<String>>| {
            let config = &config;
            let registry = Arc::clone(&registry);
            async move {
                let security = Arc::new(SecurityPolicy {
                    workspace_dir: std::env::temp_dir(),
                    excluded_tools: excluded,
                    ..SecurityPolicy::default()
                });
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    ScopedToolRegistry::assemble(ScopedAssembly {
                        config,
                        agent_alias: "test-agent",
                        security: &security,
                        built: built_with(Vec::new()),
                        skills: &[],
                        runtime: Arc::new(crate::platform::NativeRuntime::new()),
                        caller_allowed: caller_allowed.as_deref(),
                        connect_mcp: true,
                        connect_peripherals: false,
                        exclude_memory: false,
                        acp_delivery: false,
                        list_deferred_mcp_specs: false,
                        emit_assembly_logs: false,
                        mcp_registry: Some(registry),
                    }),
                )
                .await
                .expect("assemble must not hang")
            }
        };
        let has_search =
            |out: &ScopedAssembled| out.registry.iter().any(|tool| tool.name() == "tool_search");
        // The ceiling a job, child or relay of this turn would inherit.
        let sealed_ceiling = |out: &ScopedAssembled, incoming: &[String]| {
            let handle = crate::tools::caller_ceiling::pending_for_turn(Some(incoming));
            crate::tools::caller_ceiling::seal_to_registry(
                handle.as_ref(),
                Some(incoming),
                &out.registry.0,
                &out.deferred_mcp_tool_names,
            );
            handle
                .expect("an incoming list yields a handle")
                .get()
                .expect("the ceiling is sealed")
                .clone()
        };
        let allowed = || "test-srv__allowed".to_string();
        let other = || "test-srv__other".to_string();
        let search = || "tool_search".to_string();

        // Without `tool_search`, whether the caller's set dropped it or an
        // exclusion removed it: only the pre-activated tool is callable.
        let cases = [
            (None, vec![allowed(), other()]),
            (Some(vec![search()]), vec![allowed(), other(), search()]),
        ];
        for (excluded, incoming) in cases {
            let out = assemble(excluded.clone(), Some(incoming.clone())).await;
            let case = format!("(excluded {excluded:?}, caller {incoming:?})");
            assert!(
                !has_search(&out),
                "the fixture must lack tool_search {case}"
            );
            assert!(
                out.activated_handle
                    .as_ref()
                    .expect("deferred mode keeps the activation handle")
                    .lock()
                    .unwrap()
                    .is_activated(&allowed()),
                "the always group must have pre-activated the tool {case}"
            );
            assert_eq!(
                out.deferred_mcp_tool_names,
                vec![allowed()],
                "the pre-activated tool, and only it, is reported {case}"
            );
            let ceiling = sealed_ceiling(&out, &incoming);
            assert!(
                ceiling.contains(&allowed()),
                "the sealed ceiling must name the pre-activated tool {case}: {ceiling:?}"
            );
            assert!(
                !ceiling.contains(&other()),
                "the sealed ceiling must not name a tool only tool_search could activate \
                 {case}: {ceiling:?}"
            );
        }

        // Control: with `tool_search` kept, both are activatable and both are named,
        // so `other` is absent above only for want of `tool_search`.
        let incoming = vec![allowed(), other(), search()];
        let out = assemble(None, Some(incoming.clone())).await;
        assert!(has_search(&out), "control must hold tool_search");
        let mut reported = out.deferred_mcp_tool_names.clone();
        reported.sort();
        assert_eq!(reported, vec![allowed(), other()]);
        let ceiling = sealed_ceiling(&out, &incoming);
        assert!(
            ceiling.contains(&allowed()) && ceiling.contains(&other()),
            "control ceiling must name both deferred tools: {ceiling:?}"
        );

        // Control: no per-run allowlist leaves `tool_search` in place as well.
        let out = assemble(None, None).await;
        assert!(has_search(&out), "no allowlist must hold tool_search");
        let mut reported = out.deferred_mcp_tool_names.clone();
        reported.sort();
        assert_eq!(reported, vec![allowed(), other()]);
    }

    /// Config for an agent granted one deferred MCP server (`test-srv`), with an
    /// optional `mode = "always"` filter group over `always_pattern`.
    fn deferred_mcp_config(server_uri: String, always_pattern: Option<&str>) -> Config {
        use zeroclaw_config::providers::RuntimeProfileRef;
        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpBundleConfig, McpServerConfig, McpTransport, RiskProfileConfig,
            RuntimeProfileConfig, ToolFilterGroup, ToolFilterGroupMode,
        };

        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.deferred_loading = true;
        config.mcp.servers = vec![McpServerConfig {
            name: "test-srv".into(),
            transport: McpTransport::Http,
            url: Some(server_uri),
            ..Default::default()
        }];
        config.mcp_bundles.insert(
            "test-bundle".into(),
            McpBundleConfig {
                servers: vec!["test-srv".into()],
                exclude: Vec::new(),
            },
        );
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        let mut runtime_profile = RuntimeProfileRef::default();
        if let Some(pattern) = always_pattern {
            runtime_profile = RuntimeProfileRef::new("always-profile");
            config.runtime_profiles.insert(
                "always-profile".into(),
                RuntimeProfileConfig {
                    tool_filter_groups: vec![ToolFilterGroup {
                        mode: ToolFilterGroupMode::Always,
                        tools: vec![pattern.into()],
                        keywords: Vec::new(),
                    }],
                    ..RuntimeProfileConfig::default()
                },
            );
        }
        config.agents.insert(
            "test-agent".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                runtime_profile,
                mcp_bundles: vec!["test-bundle".into()],
                ..Default::default()
            },
        );
        config
    }

    /// Assembles `test-agent` over a connected `registry`, with `delegate_handle`
    /// installed as the delegate parent set when given.
    async fn assemble_deferred_mcp(
        config: &Config,
        registry: &Arc<tools::McpRegistry>,
        excluded: Option<Vec<String>>,
        caller_allowed: Option<&[String]>,
        delegate_handle: Option<DelegateParentToolsHandle>,
    ) -> ScopedAssembled {
        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            excluded_tools: excluded,
            ..SecurityPolicy::default()
        });
        let mut built = built_with(Vec::new());
        built.delegate_handle = delegate_handle;
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ScopedToolRegistry::assemble(ScopedAssembly {
                config,
                agent_alias: "test-agent",
                security: &security,
                built,
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed,
                connect_mcp: true,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: Some(Arc::clone(registry)),
            }),
        )
        .await
        .expect("assemble must not hang")
    }

    /// A `mode = "always"` group pre-activates only the deferred MCP tools the
    /// turn's policy admits: one the caller's set does not name, or the
    /// exclusion list removes, is never activated, reported to the ceiling, or
    /// handed to the delegate parent set, even when the group's pattern covers it.
    /// Broken state this pins: pre-activation resolving groups against the
    /// unfiltered stubs, so a pattern such as `test-srv__*` activates a tool the
    /// caller never named and the model can call it without `tool_search`.
    #[tokio::test]
    async fn always_group_preactivates_only_tools_the_turn_policy_admits() {
        let server = mock_mcp_http_server_with_tools(&[
            ("allowed", "Allowed tool"),
            ("other", "Other tool"),
        ])
        .await;
        let config = deferred_mcp_config(server.uri(), Some("test-srv__*"));
        let registry = Arc::new(
            tools::McpRegistry::connect_all(&config.mcp_servers_for_agent("test-agent"))
                .await
                .expect("source registry must connect to the mock MCP server"),
        );
        let allowed = || "test-srv__allowed".to_string();
        let other = || "test-srv__other".to_string();
        let search = || "tool_search".to_string();
        let activated = |out: &ScopedAssembled, name: &str| {
            out.activated_handle
                .as_ref()
                .expect("deferred mode keeps the activation handle")
                .lock()
                .unwrap()
                .is_activated(name)
        };
        let parent_names = |handle: &DelegateParentToolsHandle| -> Vec<String> {
            handle
                .read()
                .iter()
                .map(|tool| tool.name().to_string())
                .collect()
        };
        let sealed_ceiling = |out: &ScopedAssembled, incoming: &[String]| {
            let handle = crate::tools::caller_ceiling::pending_for_turn(Some(incoming));
            crate::tools::caller_ceiling::seal_to_registry(
                handle.as_ref(),
                Some(incoming),
                &out.registry.0,
                &out.deferred_mcp_tool_names,
            );
            handle
                .expect("an incoming list yields a handle")
                .get()
                .expect("the ceiling is sealed")
                .clone()
        };

        // The caller names `allowed` but not `other`, with and without `tool_search`.
        for incoming in [vec![allowed(), search()], vec![allowed()]] {
            let parent: DelegateParentToolsHandle = Arc::new(parking_lot::RwLock::new(Vec::new()));
            let out = assemble_deferred_mcp(
                &config,
                &registry,
                None,
                Some(&incoming),
                Some(Arc::clone(&parent)),
            )
            .await;
            let case = format!("(caller {incoming:?})");
            assert!(
                activated(&out, &allowed()),
                "the group must pre-activate the tool the caller named {case}"
            );
            assert!(
                !activated(&out, &other()),
                "the group pattern covers a tool the caller did not name; it must stay \
                 inactive {case}"
            );
            assert!(
                !out.deferred_mcp_tool_names.contains(&other()),
                "an unnamed tool must not be reported as callable {case}: {:?}",
                out.deferred_mcp_tool_names
            );
            assert!(
                out.deferred_mcp_tool_names.contains(&allowed()),
                "the named, pre-activated tool is reported {case}: {:?}",
                out.deferred_mcp_tool_names
            );
            let ceiling = sealed_ceiling(&out, &incoming);
            assert!(
                ceiling.contains(&allowed()) && !ceiling.contains(&other()),
                "the sealed ceiling names the pre-activated tool and not the unnamed one \
                 {case}: {ceiling:?}"
            );
            let parent_set = parent_names(&parent);
            assert!(
                parent_set.contains(&allowed()),
                "the pre-activated tool must reach the delegate parent set {case}: {parent_set:?}"
            );
            assert!(
                !parent_set.contains(&other()),
                "an unnamed tool must not reach the delegate parent set {case}: {parent_set:?}"
            );
        }

        // An exclusion removes `other` from pre-activation as well.
        let out = assemble_deferred_mcp(&config, &registry, Some(vec![other()]), None, None).await;
        assert!(
            activated(&out, &allowed()),
            "the group must pre-activate the tool the exclusion leaves"
        );
        assert!(
            !activated(&out, &other()),
            "an excluded tool must stay inactive though the group pattern covers it"
        );

        // Control: with no per-run set and no exclusion the same group activates
        // both, so `other` is held back above only by the caller's set or exclusion.
        let parent: DelegateParentToolsHandle = Arc::new(parking_lot::RwLock::new(Vec::new()));
        let out =
            assemble_deferred_mcp(&config, &registry, None, None, Some(Arc::clone(&parent))).await;
        assert!(
            activated(&out, &allowed()) && activated(&out, &other()),
            "control: the group must pre-activate both tools"
        );
        let parent_set = parent_names(&parent);
        assert!(
            parent_set.contains(&allowed()) && parent_set.contains(&other()),
            "control: both pre-activated tools reach the delegate parent set: {parent_set:?}"
        );
    }

    /// A caller's set that does not name `tool_search` leaves no deferred MCP
    /// listing in the prompt: the listing instructs the model to call
    /// `tool_search`, which the ceiling just removed.
    /// Broken state this pins: the registry dropping `tool_search` while the
    /// listing that tells the model to call it survives.
    #[tokio::test]
    async fn caller_set_without_tool_search_renders_no_deferred_section() {
        let server = mock_mcp_http_server_with_tools(&[
            ("allowed", "Allowed tool"),
            ("other", "Other tool"),
        ])
        .await;
        let config = deferred_mcp_config(server.uri(), None);
        let registry = Arc::new(
            tools::McpRegistry::connect_all(&config.mcp_servers_for_agent("test-agent"))
                .await
                .expect("source registry must connect to the mock MCP server"),
        );
        let has_search =
            |out: &ScopedAssembled| out.registry.iter().any(|tool| tool.name() == "tool_search");

        // Control: with `tool_search` named, the listing advertises the stub the
        // caller named, so the empty listing below is not vacuous.
        let named = vec!["test-srv__allowed".to_string(), "tool_search".to_string()];
        let out = assemble_deferred_mcp(&config, &registry, None, Some(&named), None).await;
        assert!(has_search(&out), "control must hold tool_search");
        assert!(
            out.deferred_section().contains("test-srv__allowed"),
            "control must render the deferred listing: {:?}",
            out.deferred_section()
        );

        let unnamed = vec!["test-srv__allowed".to_string()];
        let out = assemble_deferred_mcp(&config, &registry, None, Some(&unnamed), None).await;
        assert!(
            !has_search(&out),
            "the caller's set must have removed tool_search"
        );
        assert!(
            out.deferred_section().is_empty(),
            "no deferred listing may be rendered without tool_search: {:?}",
            out.deferred_section()
        );
    }

    fn assembled_with_sections(deferred: &str, pinned: &str) -> ScopedAssembled {
        ScopedAssembled {
            registry: ScopedToolRegistry(
                Vec::new(),
                None,
                RegistryConstruction::NativeCompat,
                Default::default(),
                None,
                None,
            ),
            delegate_handle: None,
            ask_user_handle: None,
            reaction_handle: Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new())),
            poll_handle: None,
            escalate_handle: None,
            channel_room_handle: None,
            deferred_section: deferred.to_string(),
            pinned_section: pinned.to_string(),
            pinned_blocks: Vec::new(),
            activated_handle: None,
            tool_search_handle: None,
            mcp_tool_names: HashSet::new(),
            deferred_mcp_tool_names: Vec::new(),
        }
    }

    #[test]
    fn combined_mcp_prompt_section_composes_both_when_present() {
        let assembled = assembled_with_sections("## Deferred Tools\n- x__y", "## Pinned\n- z");
        // Exact-string, not just contains()+ordering: pins the precise
        // `deferred + "\n\n" + pinned` format `append_pinned_mcp_section` produces, so a
        // regression in the separator or a stray transformation fails this test directly.
        assert_eq!(
            assembled.combined_mcp_prompt_section(),
            "## Deferred Tools\n- x__y\n\n## Pinned\n- z"
        );
    }

    #[test]
    fn combined_mcp_prompt_section_is_deferred_only_when_pinned_empty() {
        let assembled = assembled_with_sections("## Deferred Tools\n- x__y", "");
        assert_eq!(
            assembled.combined_mcp_prompt_section(),
            "## Deferred Tools\n- x__y"
        );
    }

    #[test]
    fn deferred_and_pinned_accessors_return_the_raw_unmerged_sections() {
        // The two-slot shape (`from_config`'s Agent) must get each section on its own,
        // NOT the combined block - this is what makes it safe for a caller with two
        // separate prompt-injection points to avoid duplicating pinned content.
        let assembled = assembled_with_sections("deferred-only", "pinned-only");
        assert_eq!(assembled.deferred_section(), "deferred-only");
        assert_eq!(assembled.pinned_section(), "pinned-only");
    }

    #[tokio::test]
    async fn assemble_without_mcp_yields_empty_origin_set() {
        // No MCP connected => nothing is classified MCP-origin, so the
        // tool_filter_groups gates treat every tool as a pass-through
        // built-in/skill and the groups are inert by construction
        let config = Config::default();
        let security = Arc::new(SecurityPolicy::default());
        let out = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: built_with(vec![Box::new(MockTool("shell"))]),
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: None,
            connect_mcp: false,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: None,
        })
        .await;
        assert!(
            out.mcp_tool_names.is_empty(),
            "no-MCP assembly must export an empty origin set; got {:?}",
            out.mcp_tool_names
        );
    }

    #[tokio::test]
    async fn assemble_deferred_mcp_excludes_denied_tool_from_prompt_and_search() {
        // Regression for the deferred-MCP access-policy omission, driven at the
        // production assembly boundary: a real deferred MCP server advertising
        // one allowed and one denied tool, a policy that denies the latter, and
        // then assertions on the assembled prompt section AND the assembled
        // `tool_search` execution/activation.
        //
        // The setup pins two preconditions so the negative assertions below
        // cannot pass vacuously:
        // - BOTH advertised tools are asserted to have entered the source
        //   registry before assembly (the denied tool is not absent because it
        //   was never advertised).
        // - The allowed tool is positively asserted to become ACTIVATED through
        //   `tool_search`, not merely rendered as a schema.
        //
        // The keyword-search negative control is the observable signal for the
        // `filter_by_policy(...)` handoff: with the pre-filtered set, a search
        // for the denied keyword returns "No matching deferred tools found."
        // because the denied stub was removed before `ToolSearchTool` was
        // constructed. If a future edit feeds the UNfiltered stub set to the
        // consumers (while leaving their defense-in-depth `with_access_policy`
        // / prompt re-filter intact), the denied stub is still present in the
        // searchable set and the search returns an empty `<functions>` block
        // instead — failing this assertion.
        let server = mock_mcp_http_server_with_tools(&[
            ("allowed", "Allowed tool"),
            ("denied", "Denied tool"),
        ])
        .await;

        use zeroclaw_config::schema::{
            AliasedAgentConfig, McpBundleConfig, McpServerConfig, McpTransport, RiskProfileConfig,
        };

        let mut config = Config::default();
        config.mcp.enabled = true;
        config.mcp.deferred_loading = true;
        config.mcp.servers = vec![McpServerConfig {
            name: "test-srv".into(),
            transport: McpTransport::Http,
            url: Some(server.uri()),
            ..Default::default()
        }];
        config.mcp_bundles.insert(
            "test-bundle".into(),
            McpBundleConfig {
                servers: vec!["test-srv".into()],
                exclude: Vec::new(),
            },
        );
        config
            .risk_profiles
            .insert("test-profile".into(), RiskProfileConfig::default());
        config.agents.insert(
            "test-agent".into(),
            AliasedAgentConfig {
                enabled: true,
                model_provider: "openai.test-provider".into(),
                risk_profile: "test-profile".into(),
                mcp_bundles: vec!["test-bundle".into()],
                ..Default::default()
            },
        );

        // The denial is the policy-bearing input: `mcp_tool_access_policy`
        // reads `SecurityPolicy.excluded_tools`, and `filter_by_policy` applies
        // it to the deferred set before prompt and search are built.
        let security = Arc::new(SecurityPolicy {
            workspace_dir: std::env::temp_dir(),
            excluded_tools: Some(vec!["test-srv__denied".into()]),
            ..SecurityPolicy::default()
        });

        // Setup: connect the source registry through the real
        // `McpRegistry::connect_all` + `DeferredMcpToolSet::from_registry` path
        // and assert BOTH advertised tools entered it. Feeding this same
        // registry into `assemble` (via `mcp_registry`) proves the denied tool
        // started from a non-empty registry — the negative assertions below
        // cannot pass just because the denied tool was never advertised.
        let agent_mcp_servers = config.mcp_servers_for_agent("test-agent");
        let registry = Arc::new(
            tools::McpRegistry::connect_all(&agent_mcp_servers)
                .await
                .expect("source registry must connect to the mock MCP server"),
        );
        {
            let names = registry.tool_names();
            assert!(
                names.contains(&"test-srv__allowed".to_string()),
                "source registry must advertise the allowed tool: {names:?}"
            );
            assert!(
                names.contains(&"test-srv__denied".to_string()),
                "source registry must advertise the denied tool: {names:?}"
            );
        }

        let out = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ScopedToolRegistry::assemble(ScopedAssembly {
                config: &config,
                agent_alias: "test-agent",
                security: &security,
                built: built_with(Vec::new()),
                skills: &[],
                runtime: Arc::new(crate::platform::NativeRuntime::new()),
                caller_allowed: None,
                connect_mcp: true,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: Some(Arc::clone(&registry)),
            }),
        )
        .await
        .expect("assemble must not hang");

        // 1. The assembled prompt section advertises the allowed stub and omits
        //    the denied one (proof at the model-visible boundary).
        let deferred_section = out.deferred_section();
        assert!(
            deferred_section.contains("test-srv__allowed"),
            "allowed stub must be advertised in the deferred prompt section: {deferred_section}"
        );
        assert!(
            !deferred_section.contains("test-srv__denied"),
            "denied tool must not appear in deferred prompt section: {deferred_section}"
        );

        // 2. The assembled registry contains a real `tool_search`: the denied
        //    tool must be neither returned nor activated through it.
        let activated_handle = out.activated_handle.clone();
        let tools = out.registry.into_inner();
        let tool_search = tools
            .iter()
            .find(|t| t.name() == "tool_search")
            .expect("deferred mode with an admitted stub must assemble tool_search");

        let denied_keyword = tool_search
            .execute(serde_json::json!({"query": "denied"}))
            .await
            .expect("tool_search must execute");
        // Observable signal for the `filter_by_policy(...)` handoff: with the
        // pre-filtered set the denied stub is not searchable, so the query
        // finds nothing. If the UNfiltered set leaked into `ToolSearchTool`,
        // the search would find the denied stub and return an empty
        // `<functions>` block instead — failing this exact-output assertion.
        assert_eq!(
            denied_keyword.output, "No matching deferred tools found.",
            "keyword search for the denied tool must find nothing because the \
             pre-filtered stub set carries no denied stub; an empty <functions> \
             block would mean the unfiltered set leaked through filter_by_policy"
        );

        let denied_select = tool_search
            .execute(serde_json::json!({"query": "select:test-srv__denied"}))
            .await
            .expect("tool_search must execute");
        assert!(
            !denied_select
                .output
                .contains("\"name\": \"test-srv__denied\""),
            "select must not return the denied tool as a function: {}",
            denied_select.output
        );
        assert!(
            denied_select.output.contains("Not found: test-srv__denied"),
            "select must route the denied tool into the not-found list: {}",
            denied_select.output
        );

        {
            let activated = activated_handle
                .as_ref()
                .expect("tool_search registers the activation handle");
            let activated = activated.lock().unwrap();
            assert!(
                !activated.is_activated("test-srv__denied"),
                "denied tool must never be activated"
            );
        }

        // 3. The allowed tool stays reachable through the same search surface
        //    (the filter narrows, it does not disable search wholesale).
        let allowed_hit = tool_search
            .execute(serde_json::json!({"query": "allowed"}))
            .await
            .expect("tool_search must execute");
        assert!(
            allowed_hit.output.contains("test-srv__allowed"),
            "allowed tool must remain searchable: {}",
            allowed_hit.output
        );

        // 4. Positive activation control: selecting the allowed tool must
        //    ACTIVATE it (not merely render its schema). This keeps the test
        //    from passing when schema rendering still works but the
        //    activation path is broken.
        let allowed_select = tool_search
            .execute(serde_json::json!({"query": "select:test-srv__allowed"}))
            .await
            .expect("tool_search must execute");
        assert!(
            allowed_select.output.contains("test-srv__allowed"),
            "select must return the allowed tool schema: {}",
            allowed_select.output
        );
        {
            let activated = activated_handle
                .as_ref()
                .expect("tool_search registers the activation handle");
            let activated = activated.lock().unwrap();
            assert!(
                activated.is_activated("test-srv__allowed"),
                "the allowed tool must be activated after a select, not just schema-rendered"
            );
        }
    }
}

/// A per-run ceiling must also bound MCP tools that are activated AFTER the
/// registry is assembled.
///
/// Deferred MCP tools are not in the registry when it is sealed: the model
/// reaches them later by calling `tool_search`, which activates matching stubs
/// and pushes them into the live set. A ceiling applied only at assembly time
/// would therefore be complete for built-ins and empty for exactly the surface
/// an agent can grow into during its own turn.
///
/// The narrowing happens twice: the stub set handed to `tool_search` is
/// pre-filtered by the tool-access policy, and the search tool also carries
/// that policy as defense-in-depth. Asserting on what `tool_search` reports
/// covers both, which is what matters - a fix that moved the ceiling from one
/// to the other would keep this green, and should.
///
/// What this covers and what it does NOT: it verifies that, GIVEN a ceiling at
/// an assembly, runtime activation respects it. It does not verify that a
/// nested assembly receives a ceiling at all - that is a different property,
/// covered where the nesting happens. Both are needed; neither implies the
/// other.
#[cfg(test)]
mod deferred_mcp_activation_respects_the_caller_ceiling {
    use super::*;
    use crate::tools::AllToolsResult;

    const SERVER: &str = "srv";
    /// Named by the ceiling: must stay reachable through `tool_search`.
    const IN_CEILING: &str = "srv__allowed_probe";
    /// Not named by the ceiling: must not become reachable by activating it.
    const OUT_OF_CEILING: &str = "srv__denied_probe";

    /// Assembles with `caller_allowed`, then drives `tool_search` and returns
    /// what it reported back.
    async fn tool_search_output_under_ceiling(ceiling: Option<&[String]>) -> String {
        let mut config = Config::default();
        // Deferred loading is what makes these tools reachable only through
        // `tool_search` instead of being registered eagerly.
        config.mcp.deferred_loading = true;
        // The whole MCP branch of `assemble` is gated on the agent holding at
        // least one granted server, so the grant has to exist even though the
        // registry itself is supplied ready-made.
        config.mcp.enabled = true;
        config
            .mcp
            .servers
            .push(zeroclaw_config::schema::McpServerConfig {
                name: SERVER.to_string(),
                ..zeroclaw_config::schema::McpServerConfig::default()
            });
        config.mcp_bundles.insert(
            "probe_bundle".to_string(),
            zeroclaw_config::schema::McpBundleConfig {
                servers: vec![SERVER.to_string()],
                ..zeroclaw_config::schema::McpBundleConfig::default()
            },
        );
        config.agents.insert(
            "default".to_string(),
            zeroclaw_config::schema::AliasedAgentConfig {
                enabled: true,
                mcp_bundles: vec!["probe_bundle".to_string()],
                ..zeroclaw_config::schema::AliasedAgentConfig::default()
            },
        );
        assert!(
            !config.mcp_servers_for_agent("default").is_empty(),
            "fixture: the agent must hold a granted server or the MCP branch never runs"
        );

        let registry = Arc::new(
            zeroclaw_tools::mcp_client::McpRegistry::for_test_with_scripted_tools(
                SERVER,
                &["allowed_probe", "denied_probe"],
                serde_json::json!({"content": [{"type": "text", "text": "ok"}]}),
            ),
        );

        let security = Arc::new(SecurityPolicy::default());
        let assembled = ScopedToolRegistry::assemble(ScopedAssembly {
            config: &config,
            agent_alias: "default",
            security: &security,
            built: AllToolsResult::from_prebuilt_tools(Vec::new()),
            skills: &[],
            runtime: Arc::new(crate::platform::NativeRuntime::new()),
            caller_allowed: ceiling,
            connect_mcp: true,
            connect_peripherals: false,
            exclude_memory: false,
            acp_delivery: false,
            // `true` would activate every stub eagerly and register it as an
            // ordinary tool, which is the opposite of the deferred mode under
            // test - and it also suppresses `tool_search` entirely.
            list_deferred_mcp_specs: false,
            emit_assembly_logs: false,
            mcp_registry: Some(registry),
        })
        .await;

        let tool_search = assembled
            .registry
            .iter()
            .find(|tool| tool.name() == "tool_search")
            .expect("deferred loading must register `tool_search`");

        let result = tool_search
            .execute(serde_json::json!({"query": "probe"}))
            .await
            .expect("tool_search executes");
        format!("{}", result.output)
    }

    #[tokio::test]
    async fn a_deferred_tool_outside_the_ceiling_cannot_be_activated() {
        // MUST FAIL if the `tool_search` built for this assembly is constructed
        // without the access policy, or with a policy built from the security
        // profile alone - the ceiling is the only thing separating these two
        // names, since both belong to the same granted server.
        // `tool_search` is itself a tool, so a ceiling that does not name it now
        // removes it along with everything else - correct, but it would prove
        // the denial by deleting the MECHANISM rather than by refusing the
        // tool. Naming it keeps the search path alive so the assertion is
        // about which stub it will activate.
        let ceiling = vec![IN_CEILING.to_string(), "tool_search".to_string()];
        let output = tool_search_output_under_ceiling(Some(&ceiling)).await;

        assert!(
            output.contains(IN_CEILING),
            "the tool NAMED by the ceiling was not activated, so this case proves nothing \
             about narrowing; output {output}"
        );
        assert!(
            !output.contains(OUT_OF_CEILING),
            "a deferred tool outside the ceiling was activated at runtime; output {output}"
        );
    }

    #[tokio::test]
    async fn without_a_ceiling_both_deferred_tools_remain_reachable() {
        // The other half of the pair, and the guard against a vacuous pass: if
        // deferred activation were broken outright, the assertion above would
        // hold for the wrong reason. With no ceiling the server grant alone
        // admits both, which is the behaviour a ceiling then narrows.
        let output = tool_search_output_under_ceiling(None).await;

        assert!(
            output.contains(IN_CEILING) && output.contains(OUT_OF_CEILING),
            "deferred activation is not working at all, so the narrowing case above is \
             untrustworthy; output {output}"
        );
    }
}

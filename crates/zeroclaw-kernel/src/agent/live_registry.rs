//! Rebuild the native tool surface for a published knowledge setting.
//!
//! The session keeps its history, policy (including action budgets), memory,
//! workspace and approvals. A rebuild starts again from the settings the
//! session opened with and changes only the knowledge switch, so every other
//! edit waits for the reload. Store the construction inputs that no other owned
//! field can supply. Only the ordinary unowned RPC recipe is replayable.
//! Dynamic sources need their own resource handover and stay on reload.
use super::{Agent, AgentChannelHandles};
use crate::composition::{
    NativeRecipeInputs, RegistryConstruction, RuntimeCapabilities, ToolRequest,
};
use crate::live_config_authority::AgentExecutionCapability;
use crate::platform::RuntimeAdapter;
use crate::tools::SessionToolResources;
use crate::tools::scoped::{ScopedAssembled, ScopedAssembly, ScopedToolRegistry};
use crate::tools::{AcpSessionReadView, DelegateTool};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use zeroclaw_config::live::{ConfigRevision, LiveConfigHandle};
use zeroclaw_config::schema::Config;
use zeroclaw_memory::Memory;

/// Fingerprint every setting that could decide whether this session may gain
/// the tool. What is not removed here counts, so a new setting is covered.
fn recipe_key(config: &Config) -> Option<[u8; 32]> {
    let mut value = serde_json::to_value(config).ok()?;
    let sections = value.as_object_mut()?;
    sections
        .get_mut("knowledge")?
        .as_object_mut()?
        .remove("enabled");
    // These are read by independent consumers. They grant no tools.
    for name in ["pacing", "cost", "observability", "scheduler", "heartbeat"] {
        sections.remove(name);
    }
    if let Some(agents) = sections
        .get_mut("agents")
        .and_then(serde_json::Value::as_object_mut)
    {
        for agent in agents.values_mut() {
            agent.as_object_mut()?.remove("model_provider");
        }
    }
    // Model generation limits and name changes are already independent
    // refreshes. Keep endpoint and credential ownership in the witness.
    if let Some(families) = sections
        .get_mut("providers")
        .and_then(|v| v.get_mut("models"))
        .and_then(serde_json::Value::as_object_mut)
    {
        for family in families.values_mut() {
            for entry in family.as_object_mut()?.values_mut() {
                let fields = entry.as_object_mut()?;
                for key in ["model", "max_tokens", "temperature", "timeout_secs"] {
                    fields.remove(key);
                }
            }
        }
    }
    value.sort_all_objects();
    Some(Sha256::digest(serde_json::to_vec(&value).ok()?).into())
}

#[derive(Clone)]
pub(super) struct RegistryRecipe {
    // The settings the session's tools were built from.
    opened: Arc<Config>,
    owner: [u8; 32],
    runtime: Arc<dyn RuntimeAdapter>,
    capabilities: RuntimeCapabilities,
    execution: AgentExecutionCapability,
    acp_sessions: Option<AcpSessionReadView>,
    // A different tool list must not replace a session's sandbox or browser.
    pub(super) session_tools: Arc<SessionToolResources>,
}

impl RegistryRecipe {
    pub(super) fn capture(
        request: &ToolRequest<'_>,
        capabilities: &RuntimeCapabilities,
        execution: Option<&AgentExecutionCapability>,
        acp_sessions: Option<&AcpSessionReadView>,
    ) -> Option<Self> {
        let config = request.config;
        let alias = request.agent_alias;
        if config.plugins.enabled
            || !config.mcp_servers_for_agent(alias).is_empty()
            || config
                .runtime_profile_for_agent(alias)
                .is_some_and(|r| r.deferred_builtin_tools)
        {
            return None;
        }
        Some(Self {
            opened: config.clone(),
            owner: recipe_key(config)?,
            runtime: request.runtime.clone(),
            capabilities: capabilities.clone(),
            execution: execution?.clone(),
            acp_sessions: acp_sessions.cloned(),
            session_tools: Arc::new(SessionToolResources::new(crate::tools::agent_sandbox(
                request.security,
                config.risk_profile_for_agent(alias)?,
                config,
            ))),
        })
    }

    /// A session may always give the tool up. It may gain the tool only while
    /// nothing else has changed since it opened: any other edit could be the
    /// one that denies it, moves its database or asks for an approval first.
    fn may_take_up(&self, config: &Config) -> bool {
        !config.knowledge.enabled || recipe_key(config) == Some(self.owner)
    }
}

#[doc(hidden)]
pub struct PreparedRegistry {
    pub revision: ConfigRevision,
    replacement: Option<Box<Replacement>>,
}

struct Replacement {
    assembled: ScopedAssembled,
    delegate: Option<Arc<DelegateTool>>,
}

impl Agent {
    /// A permanent incompatibility must not repeatedly open resources at
    /// every prompt. Only session reconstruction can re-establish this recipe.
    #[doc(hidden)]
    pub fn defer_registry_refresh(&mut self) {
        self.registry_recipe = None;
    }

    /// A supplied tool happens to be free to use this name. Only the
    /// configuration-backed native registry owns the V4 knowledge switch.
    #[doc(hidden)]
    pub fn has_disabled_native_knowledge(&self, config: &Config) -> bool {
        !config.knowledge.enabled
            && self.supplied_capabilities.is_none()
            && self
                .provider_switch_config
                .as_ref()
                .is_some_and(|s| s.live.is_some())
            && self.tools.iter().any(|tool| {
                tool.name() == "knowledge" || tool.wrapped_tool_name() == Some("knowledge")
            })
    }

    /// `None` when the switch has to wait for the reload in this session.
    #[doc(hidden)]
    pub fn registry_matches(&self, config: &Config) -> Option<bool> {
        let source = self.registry_recipe.as_ref()?;
        if self.tools.iter().any(|t| t.name() == "knowledge") == config.knowledge.enabled {
            return Some(true);
        }
        source.may_take_up(config).then_some(false)
    }

    #[doc(hidden)]
    pub async fn prepare_registry_refresh(
        &self,
        config: Arc<Config>,
        revision: ConfigRevision,
    ) -> Option<PreparedRegistry> {
        let source = self.registry_recipe.as_ref()?;
        let live = self.provider_switch_config.as_ref()?.live.as_ref()?;
        let replacement = match self
            .reassemble_native(source, live, config, self.memory.clone())
            .await
        {
            Ok(replacement) => Some(Box::new(replacement)),
            Err(_) => {
                // The error can contain private paths or configuration.
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "knowledge registry rebuild unavailable; reload required"
                );
                None
            }
        };
        Some(PreparedRegistry {
            revision,
            replacement,
        })
    }

    async fn reassemble_native(
        &self,
        source: &RegistryRecipe,
        live: &LiveConfigHandle,
        config: Arc<Config>,
        memory: Arc<dyn Memory>,
    ) -> Result<Replacement> {
        ensure!(source.may_take_up(&config), "tool assembly inputs changed");
        ensure!(
            self.memory_principal.is_none() && self.inject_memory,
            "unsupported memory scope"
        );
        let enabled = config.knowledge.enabled;
        let mut config = source.opened.clone();
        Arc::make_mut(&mut config).knowledge.enabled = enabled;
        let request = ToolRequest {
            config: &config,
            agent_alias: &self.agent_alias,
            security: &self.security,
            runtime: &source.runtime,
            memory: &memory,
        };
        let recipe = source
            .capabilities
            .tools
            .native_recipe(&request)?
            .context("native recipe unavailable")?;
        let built = recipe(NativeRecipeInputs {
            request: &request,
            workspace_dir: &self.security.workspace_dir,
            canvas_store: None,
            is_subagent_caller: false,
            forwarded_environment: self.forwarded_environment.clone(),
            sop_engine: None,
            sop_audit: None,
            live_config: Some(live.clone()),
            execution_capability: Some(source.execution.clone()),
            acp_sessions: source.acp_sessions.clone(),
            session_tools: Some(source.session_tools.clone()),
        })?;
        let prepared = source.capabilities.prepare_registry(
            built,
            RegistryConstruction::NativeCompat,
            &request,
            None,
        )?;
        ensure!(prepared.supplied_tail.is_empty(), "mixed tool source");
        let delegate = prepared.built.delegate_tool.clone();
        let assembled = ScopedToolRegistry::assemble_prepared(
            ScopedAssembly {
                config: &config,
                agent_alias: &self.agent_alias,
                security: &self.security,
                built: prepared.built,
                skills: &self.skills,
                runtime: source.runtime.clone(),
                caller_allowed: None,
                connect_mcp: false,
                interactive: false,
                connect_peripherals: false,
                exclude_memory: false,
                acp_delivery: false,
                list_deferred_mcp_specs: false,
                emit_assembly_logs: false,
                mcp_registry: None,
            },
            prepared.construction,
            prepared.supplied_tail,
        )
        .await;
        ensure!(
            assembled.tool_search_handle.is_none() && assembled.activated_handle.is_none(),
            "replacement introduces a deferred registry"
        );
        ensure!(
            assembled.registry.iter().any(|t| t.name() == "knowledge") == config.knowledge.enabled,
            "knowledge is unavailable under the installed policy"
        );
        // Catch incidental registry changes, including newly discovered
        // capabilities or accidental restoration of a previously narrowed tool.
        ensure!(
            assembled
                .registry
                .iter()
                .map(|t| t.name())
                .filter(|n| *n != "knowledge")
                .eq(self
                    .tools
                    .iter()
                    .map(|t| t.name())
                    .filter(|n| *n != "knowledge")),
            "other tools changed"
        );
        Ok(Replacement {
            assembled,
            delegate,
        })
    }

    /// Called under the session's exclusive turn guard after authority and
    /// revision revalidation. No async boundary splits the swap and rendering.
    #[doc(hidden)]
    pub fn install_registry_refresh(
        &mut self,
        prepared: PreparedRegistry,
        revision: ConfigRevision,
    ) -> bool {
        if revision != prepared.revision || self.registry_recipe.is_none() {
            return false;
        }
        let Some(replacement) = prepared.replacement else {
            return false;
        };
        let Replacement {
            assembled,
            delegate,
        } = *replacement;
        let channels = AgentChannelHandles {
            ask_user: assembled.ask_user_handle,
            channel_room: assembled.channel_room_handle,
            reaction: assembled.reaction_handle,
            poll: assembled.poll_handle,
            escalate: assembled.escalate_handle,
        };
        for (old, new) in self
            .channel_handles
            .populated_handles()
            .into_iter()
            .zip(channels.populated_handles())
        {
            match (old, new) {
                (Some(old), Some(new)) => {
                    let registered = old.read().clone();
                    *new.write() = registered;
                }
                (None, None) => {}
                _ => return false,
            }
        }
        let old_channels = std::mem::replace(&mut self.channel_handles, channels);
        let old_delegate = std::mem::replace(&mut self.delegate_tool, delegate);
        let old_search = std::mem::replace(&mut self.tool_search, assembled.tool_search_handle);
        let old_activated =
            std::mem::replace(&mut self.activated_tools, assembled.activated_handle);
        let old = std::mem::replace(&mut self.tools, assembled.registry);
        if let Some(zeroclaw_providers::ConversationMessage::Chat(first)) = self.history.first()
            && first.role == "system"
        {
            let Ok(prompt) = self.build_system_prompt() else {
                self.tools = old;
                self.channel_handles = old_channels;
                self.delegate_tool = old_delegate;
                self.tool_search = old_search;
                self.activated_tools = old_activated;
                return false;
            };
            self.history[0] = zeroclaw_providers::ConversationMessage::Chat(
                zeroclaw_providers::ChatMessage::system(prompt),
            );
        }
        true
    }
}

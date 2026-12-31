//! Rebuild the native tool surface for a knowledge toggle or local store change.
//!
//! The session keeps its history, policy (including action budgets),
//! workspace and approvals. A rebuild starts again from the settings the
//! session opened with and changes only these two switches, so every other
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

pub(super) fn local_backend(config: &Config, alias: &str) -> bool {
    cfg!(unix)
        && matches!(config.memory.backend.as_str(), "none" | "sqlite")
        && !config.memory.audit_enabled
        && !config.memory.response_cache_enabled
        && config.memory.embedding_provider == "none"
        && config.embedding_routes.is_empty()
        && !config.memory.types.enabled
        && !config.memory.consolidation_extract_facts
        && config.agent(alias).is_some_and(|a| {
            a.memory.backend == zeroclaw_config::multi_agent::MemoryBackendKind::Sqlite
        })
}

/// A live pause can only resume the file already owned by the session.
/// Never re-open a different file at an old path or create an empty database.
#[cfg(unix)]
fn store_identity(config: &Config) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(config.data_dir.join("memory/brain.db")).ok()?;
    meta.is_file().then(|| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn store_identity(_: &Config) -> Option<(u64, u64)> {
    None
}

/// Fingerprint every setting that could decide whether this session may gain
/// something. What is not removed here counts, so a new setting is covered.
fn recipe_key(config: &Config) -> Option<[u8; 32]> {
    let mut value = serde_json::to_value(config).ok()?;
    let sections = value.as_object_mut()?;
    sections
        .get_mut("memory")?
        .as_object_mut()?
        .remove("backend");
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
    // Only the store already authorized and opened by the native constructor
    // can be resumed. No opening, importing, or minting an agent ID during
    // speculative preparation. Drop this handle when the recipe is revoked.
    original_store: Option<InstalledStore>,
    runtime: Arc<dyn RuntimeAdapter>,
    capabilities: RuntimeCapabilities,
    execution: AgentExecutionCapability,
    acp_sessions: Option<AcpSessionReadView>,
    // A different tool list must not replace a session's sandbox or browser.
    pub(super) session_tools: Arc<SessionToolResources>,
}

#[derive(Clone)]
struct InstalledStore {
    memory: Arc<dyn Memory>,
    // Keep an unavailable initial identity distinct from an ineligible
    // backend. A later file at this path cannot establish what we opened.
    identity: Option<(u64, u64)>,
    // Witness of the most recent successful identity check for this session.
    // A full round trip through "none" can leave the backend name unchanged.
    verified: Option<ConfigRevision>,
}

impl InstalledStore {
    fn matches_file(&self, config: &Config) -> bool {
        self.identity
            .is_some_and(|id| store_identity(config) == Some(id))
    }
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
        let memory = request.memory;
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
            original_store: (local_backend(config, alias)
                && config.memory.backend == "sqlite"
                && memory.principal_scope().is_none()
                && memory.name() == "sqlite")
                .then(|| InstalledStore {
                    memory: memory.clone(),
                    identity: store_identity(config),
                    verified: None,
                }),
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

    /// Whether the session may gain what a switch now offers. Only while
    /// nothing else has changed since it opened: any other edit could be the
    /// one that denies it, moves its database or asks for an approval first.
    /// Giving something up needs no such check.
    fn may_gain(&self, config: &Config) -> bool {
        recipe_key(config) == Some(self.owner)
    }
}

/// The two things a rebuild can take from a session or give back to it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Holding {
    knowledge: bool,
    store: bool,
}

#[doc(hidden)]
pub struct PreparedRegistry {
    pub revision: ConfigRevision,
    replacement: Option<Box<Replacement>>,
}

struct Replacement {
    memory: Arc<dyn Memory>,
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

    #[cfg(all(any(test, feature = "test-util"), unix))]
    #[doc(hidden)]
    pub fn retained_store_for_test(&self) -> Arc<dyn Memory> {
        self.memory.clone()
    }

    #[cfg(all(any(test, feature = "test-util"), unix))]
    #[doc(hidden)]
    pub async fn store_through_tool_for_test(&self, key: &str) {
        let tool = self
            .tools
            .iter()
            .find(|tool| tool.name() == "memory_store")
            .unwrap();
        let result = tool
            .execute(
                serde_json::json!({"key": key, "content":"from retained tool", "category":"core"}),
            )
            .await
            .unwrap();
        assert!(result.success, "{:?}", result.error);
    }

    fn holding(&self) -> Holding {
        Holding {
            knowledge: self.tools.iter().any(|tool| tool.name() == "knowledge"),
            store: self.memory.name() != "none",
        }
    }

    /// What the session should hold under `config` until the reload. It gives
    /// up whatever was turned off, and gains only what [`RegistryRecipe::may_gain`]
    /// lets it.
    fn target(&self, source: &RegistryRecipe, config: &Config) -> Holding {
        let held = self.holding();
        let offered =
            config.tools.is_enabled("knowledge") && self.security.is_tool_allowed("knowledge");
        let knowledge =
            config.knowledge.enabled && (held.knowledge || (offered && source.may_gain(config)));
        let backend = zeroclaw_memory::configured_memory_backend(config, Some(&self.agent_alias));
        let store = match (&source.original_store, backend.as_str()) {
            (Some(_), "none") if config.memory.backend == "none" => false,
            (Some(_), "sqlite") => held.store || source.may_gain(config),
            _ => held.store,
        };
        Holding { knowledge, store }
    }

    /// `None` when the knowledge switch has to wait for the reload.
    #[doc(hidden)]
    pub fn registry_matches(&self, config: &Config) -> Option<bool> {
        let source = self.registry_recipe.as_ref()?;
        if self.target(source, config) != self.holding() {
            return Some(false);
        }
        self.knowledge_matches(config).then_some(true)
    }

    #[doc(hidden)]
    pub fn knowledge_matches(&self, config: &Config) -> bool {
        self.registry_recipe
            .as_ref()
            .is_some_and(|source| source.opened.tools.is_enabled("knowledge"))
            && self.security.is_tool_allowed("knowledge")
            && self.holding().knowledge == config.knowledge.enabled
    }

    #[doc(hidden)]
    pub fn local_store_stale(&self, config: &Config) -> bool {
        // Once an operator paused persistence, an unsupported session must
        // not fall back to writing the old database. Nor may a session go on
        // with a store the settings no longer name, or without the one they
        // name. Supplied and explicitly memory-free sessions retain their
        // caller's own contract.
        if self.supplied_capabilities.is_some()
            || !self.inject_memory
            || self
                .provider_switch_config
                .as_ref()
                .is_none_or(|s| s.live.is_none())
        {
            return false;
        }
        let installed = self.memory.backend_name();
        (config.memory.backend == "none" || matches!(installed, "none" | "sqlite"))
            && installed
                != zeroclaw_memory::configured_memory_backend(config, Some(&self.agent_alias))
    }

    fn unchecked_sqlite(&self, config: &zeroclaw_config::live::LiveConfigReadGuard<'_>) -> bool {
        config.memory.backend == "sqlite"
            && self.memory.name() == "sqlite"
            && self
                .registry_recipe
                .as_ref()
                .and_then(|r| r.original_store.as_ref())
                .is_some_and(|s| s.verified != Some(config.revision()))
    }

    /// Steady-state turns perform neither a path lookup nor an SQLite query.
    /// Probe the retained connection outside the final-effect lease.
    #[doc(hidden)]
    pub async fn probe_local_store(
        &self,
        live: &LiveConfigHandle,
    ) -> Option<(ConfigRevision, bool)> {
        let revision = {
            let config = live.read();
            self.unchecked_sqlite(&config).then(|| config.revision())?
        };
        Some((revision, self.memory.health_check().await))
    }

    /// A different revision must retry admission. If the pathname is gone
    /// or was rebound, keep refusing this store until the operator repairs
    /// the binding or pauses it. In-place file contents are not verified.
    #[doc(hidden)]
    pub fn verify_active_store(
        &mut self,
        config: &zeroclaw_config::live::LiveConfigReadGuard<'_>,
        probe: Option<(ConfigRevision, bool)>,
    ) -> Option<bool> {
        if !self.unchecked_sqlite(config) {
            return Some(true);
        }
        let (_, healthy) = probe.filter(|(revision, _)| *revision == config.revision())?;
        let original = self.registry_recipe.as_mut()?.original_store.as_mut()?;
        let matched =
            healthy && Arc::ptr_eq(&self.memory, &original.memory) && original.matches_file(config);
        if matched {
            original.verified = Some(config.revision());
        }
        Some(matched)
    }

    #[doc(hidden)]
    pub fn local_store_matches(&self, config: &Config) -> bool {
        // A failed resume revokes its recipe but leaves the paused binding
        // in place. A later selection of that same mode is already effective.
        let own = if config.memory.backend == "none" {
            self.inject_memory
                && self.memory_principal.is_none()
                && self.supplied_capabilities.is_none()
        } else {
            self.registry_recipe
                .as_ref()
                .is_some_and(|r| r.original_store.is_some())
        };
        own && self.memory.name()
            == zeroclaw_memory::configured_memory_backend(config, Some(&self.agent_alias))
    }

    #[doc(hidden)]
    pub async fn prepare_registry_refresh(
        &self,
        config: Arc<Config>,
        revision: ConfigRevision,
    ) -> Option<PreparedRegistry> {
        let source = self.registry_recipe.as_ref()?;
        let live = self.provider_switch_config.as_ref()?.live.as_ref()?;
        let replacement = match self.reassemble_native(source, live, config).await {
            Ok(replacement) => Some(Box::new(replacement)),
            Err(_) => {
                // The error can contain private paths or configuration.
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure),
                    "native registry rebuild unavailable; reload required"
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
    ) -> Result<Replacement> {
        ensure!(
            self.memory_principal.is_none() && self.inject_memory,
            "unsupported memory scope"
        );
        let (held, target) = (self.holding(), self.target(source, &config));
        ensure!(target != held, "nothing this session may change");
        let memory = match (held.store, target.store) {
            (true, false) => Arc::new(zeroclaw_memory::NoneMemory::new("none")) as Arc<dyn Memory>,
            (false, true) => {
                let original = source
                    .original_store
                    .clone()
                    .context("no installed SQLite store")?;
                ensure!(
                    original.matches_file(&config) && original.memory.health_check().await,
                    "original store unavailable"
                );
                original.memory
            }
            _ => self.memory.clone(),
        };
        // A tool the session keeps opens its database again. Leave it out once
        // the settings name another file: the old one may be gone by now.
        let same_graph = config.knowledge.db_path == source.opened.knowledge.db_path;
        let mut config = source.opened.clone();
        let inputs = Arc::make_mut(&mut config);
        inputs.knowledge.enabled = target.knowledge && same_graph;
        if source.original_store.is_some() {
            inputs.memory.backend = memory.name().to_string();
        }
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
            memory,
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
        admitted: &zeroclaw_config::live::LiveConfigReadGuard<'_>,
    ) -> bool {
        if admitted.revision() != prepared.revision || self.registry_recipe.is_none() {
            return false;
        }
        let Some(replacement) = prepared.replacement else {
            return false;
        };
        let Replacement {
            memory,
            assembled,
            delegate,
        } = *replacement;
        // The async SQLite health check preceded the final execution lease.
        // A rename or unlink can leave that connection healthy but detached
        // from the installation. Recheck the entry at the swap boundary and
        // accept only the original Arc (SqliteMemory retains one connection).
        // Never open a second connection or file descriptor on this path.
        if self.memory.name() == "none"
            && memory.name() == "sqlite"
            && !self
                .registry_recipe
                .as_ref()
                .and_then(|r| r.original_store.as_ref())
                .is_some_and(|original| {
                    Arc::ptr_eq(&original.memory, &memory) && original.matches_file(admitted)
                })
        {
            return false;
        }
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
        let old_memory = std::mem::replace(&mut self.memory, memory);
        if let Some(zeroclaw_providers::ConversationMessage::Chat(first)) = self.history.first()
            && first.role == "system"
        {
            let Ok(prompt) = self.build_system_prompt() else {
                self.tools = old;
                self.memory = old_memory;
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
        if let Some(original) = self
            .registry_recipe
            .as_mut()
            .and_then(|r| r.original_store.as_mut())
            && Arc::ptr_eq(&self.memory, &original.memory)
        {
            original.verified = Some(admitted.revision());
        }
        true
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_unverified_store_cannot_adopt_a_later_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = Config {
            data_dir: tmp.path().to_owned(),
            ..Default::default()
        };
        let memory = zeroclaw_memory::sqlite::SqliteMemory::new("fixture", tmp.path()).unwrap();
        let path = tmp.path().join("memory/brain.db");
        let original = tmp.path().join("memory/old.db");
        std::fs::rename(&path, &original).unwrap();
        let retained = InstalledStore {
            memory: Arc::new(memory),
            identity: store_identity(&config),
            verified: None,
        };
        assert!(!retained.matches_file(&config));
        std::fs::rename(original, path).unwrap();
        assert!(store_identity(&config).is_some());
        assert!(!retained.matches_file(&config));
    }
}

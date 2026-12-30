pub mod active_scope;
pub mod approval;
pub mod audit;
pub mod binding;
pub mod capability;
pub mod condition;
pub mod decision;
pub mod dispatch;
pub mod engine;
pub mod executor;
pub mod external_content;
pub mod graph;
pub mod metrics;
mod port;
pub mod procedural_memory;
pub mod route;
pub mod rundata;
pub mod schema;
pub mod scope;
pub mod step_contract;
pub mod store;
pub mod tools;
pub mod trigger_registry;
pub mod trigger_source;
pub mod types;
pub mod wire;

#[cfg(test)]
mod agent_integration_tests;

#[cfg(test)]
mod goal_model_call_tests;
#[cfg(test)]
mod loop_integration_tests;
#[cfg(test)]
mod session_prompt_turn_tests;
#[cfg(test)]
mod turn_reassembly_tests;

pub(crate) use port::default_sop_runtime_port;
pub use tools::{sop_advance, sop_approve, sop_execute, sop_list, sop_status, sop_workshop};

pub use approval::ApprovalDecision;
pub use audit::SopAuditLogger;
pub use binding::{
    BindingContext, BindingRef, BindingScope, ExtractedBinding, extract_bindings, remap_step_refs,
    resolve_args,
};
pub use capability::{
    CapabilityContext, CapabilityInfo, CapabilityResult, SopCapability, SopCapabilityRegistry,
};
pub use decision::{SopDecision, SopDecisionSpec};
pub use engine::{
    CancelOutcome, MaintenanceSummary, OrphanedRunSettlement, SopEngine,
    err_is_cancellation_persistence_retained, err_is_resume_at_capacity,
    err_is_terminal_persistence_retained,
};
pub use executor::{
    RegisteredSopDriver, SopDriverHandles, SopDriverRegistry, SopDriverSink, admit_sop_driver,
    admit_sop_driver_for_run, drive_resumed_broker_action,
    drive_resumed_broker_action_with_capability, spawn_and_register_sop_driver,
    spawn_and_register_sop_driver_with_capability, spawn_headless_run_driver,
    spawn_headless_run_driver_with_capability,
};
pub use graph::{
    FlowRole, GraphDiagnostic, GraphLayout, GraphLegend, GraphNode, GraphPin, GraphSeverity,
    GraphWire, LayoutGeometry, LegendEntry, NodeKind, NodePosition, NodeRunOverlay, NodeRunState,
    PinClass, RunOverlay, SopGraph, SopGraphExt, TRIGGER_NODE_BASE, TextGraphFormat, ToolSpecs,
    render_graph_text,
};
pub use metrics::SopMetricsCollector;
pub use scope::StepToolScope;
pub use step_contract::{StepFailure, StepRouting, SwitchRule};
pub use store::{
    ClaimToken, PersistedRun, ProposalKind, ProposalRecord, ProposalStatus, SopEventRecord,
    SopRunStore, SqliteRunStore, StoreError, build_run_store,
};
pub use trigger_registry::{
    BoundTriggerSource, ChannelAlias, ChannelTriggerKind, ConditionField, ConditionValueType,
    ConfiguredChannel, PayloadContract, TriggerField, TriggerFieldKind, TriggerSourceRegistry,
    build_registry, registry_from_config,
};
pub use types::{
    DeterministicRunState, DeterministicSavings, FilesystemEventKind, PlannedToolCall, Sop,
    SopEvent, SopExecutionMode, SopPriority, SopRun, SopRunAction, SopRunStatus, SopRunSummary,
    SopStep, SopStepKind, SopStepResult, SopStepStatus, SopTrigger, SopTriggerSource, StepSchema,
    StepToolCall,
};
pub use wire::{WireEdit, WireError, WireOp, apply_wire};
use zeroclaw_api::decision::DecisionModel;

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use types::{SopManifest, SopMeta};
use zeroclaw_config::schema::SopConfig;
use zeroclaw_memory::traits::Memory;

/// Build the tool-spec map an SOP graph projection uses to type step pins.
/// Keys are tool names; values are the tool's declared `parameters` (input
/// pins) and `output` (output pin) schema. Derived once from the agent's
/// resolved security policy so the pins mirror the exact tools the step can
/// call, not a hand-authored list.
#[must_use]
pub fn tool_specs_from_config(
    config: &zeroclaw_config::schema::Config,
    agent_alias: &str,
) -> ToolSpecs {
    let security = Arc::new(
        zeroclaw_config::policy::SecurityPolicy::for_agent(config, agent_alias).unwrap_or_default(),
    );
    crate::tools::default_tools(security)
        .iter()
        .map(|tool| {
            let spec = tool.spec();
            (spec.name.clone(), spec)
        })
        .collect()
}

/// Injected side-effect adapters for [`build_sop_engine`]. Each is optional and
/// fail-closed when absent: the route falls back to the log-only no-op adapter,
/// and the `forge.comment` / `llm.generate` capabilities report a clear failure
/// instead of acting. The daemon injects real implementations; CLI / standalone
/// callers pass `SopEngineAdapters::default()`.
#[derive(Default)]
pub struct SopEngineAdapters {
    /// Delivers approval request / escalation notices to a channel.
    pub route: Option<Arc<dyn approval::ApprovalRouteAdapter>>,
    /// Posts a SOP step's comment to a git forge (`forge.comment`).
    pub forge: Option<Arc<dyn capability::ForgeCommentAdapter>>,
    /// Runs one bounded model call as a pipeline step (`llm.generate`).
    pub llm: Option<Arc<dyn capability::LlmGenerateAdapter>>,
    /// Extra decision models by alias, added to (and overriding) the ones built
    /// from `[decision_models]`. Used by tests and embedders.
    pub decision: std::collections::HashMap<String, Arc<dyn DecisionModel>>,
}

/// Build a single shared SopEngine + SopAuditLogger pair.
/// This is the sole construction site for SOP state within a daemon.
/// Callers receive `Arc<Mutex<SopEngine>>` and `Arc<SopAuditLogger>`
/// handles — never call `SopEngine::new` or `SopAuditLogger::new`
/// directly outside this module.
///
/// The two directory arguments serve different roles and must not be conflated:
/// - `data_dir` is the daemon state dir. It anchors the durable run store, which
///   lands at `<data_dir>/sop/runs.db` unless `[sop] run_state_dir` overrides it.
/// - `install_root` is the install root (`config.install_root_dir()`, i.e.
///   `config_path`'s parent). It anchors SOP-*definition* loading, so a relative
///   `[sop] sops_dir` (documented `shared/sops`) resolves to `<install>/shared/sops`
///   — the same directory the web/RPC SOP author writes to. Passing `data_dir` for
///   both (the historical bug) made the engine load definitions from `<data_dir>/sops`,
///   which authored SOPs never populate, so every manual trigger reported "no
///   matching manual trigger".
pub fn build_sop_engine(
    config: SopConfig,
    decision_models: &std::collections::HashMap<
        String,
        zeroclaw_config::schema::SopDecisionModelConfig,
    >,
    data_dir: &Path,
    install_root: &Path,
    audit_memory: Arc<dyn Memory>,
    adapters: SopEngineAdapters,
) -> (Arc<Mutex<SopEngine>>, Arc<SopAuditLogger>) {
    build_sop_engine_with_capability(
        config,
        decision_models,
        data_dir,
        install_root,
        audit_memory,
        adapters,
        None,
    )
}

/// Build a SOP engine with the daemon-owned execution capability already
/// attached. Managed startup must use this constructor before maintenance or
/// any producer can create an action; `None` remains for unmanaged source and
/// test callers only.
pub fn build_sop_engine_with_capability(
    config: SopConfig,
    decision_models: &std::collections::HashMap<
        String,
        zeroclaw_config::schema::SopDecisionModelConfig,
    >,
    data_dir: &Path,
    install_root: &Path,
    audit_memory: Arc<dyn Memory>,
    adapters: SopEngineAdapters,
    execution_capability: Option<crate::live_config_authority::AgentExecutionCapability>,
) -> (Arc<Mutex<SopEngine>>, Arc<SopAuditLogger>) {
    let mut decision_models = decision::models_from_config(decision_models);
    let SopEngineAdapters {
        route: route_adapter,
        forge: forge_adapter,
        llm: llm_adapter,
        decision: decision_model_overrides,
    } = adapters;
    // Select the run-state backend from config (default: durable sqlite, so parked
    // HITL runs survive a restart). A backend-open failure must not crash daemon
    // startup, so fall back to in-memory with a loud log. The run store is anchored
    // at the daemon data dir, so a durable store lands at `<data_dir>/sop/runs.db`
    // unless `[sop] run_state_dir` overrides it.
    let store = store::build_run_store(&config, data_dir).unwrap_or_else(|e| {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"error": e.to_string()})),
            "SOP: run-store init failed; falling back to in-memory"
        );
        Arc::new(store::InMemoryRunStore::new())
    });
    let (run_tx, _run_rx) = tokio::sync::broadcast::channel(256);
    // The approval broker (membership + quorum) resolves policies/groups
    // from the engine's live `[sop.approval]` at use-time. The route adapter
    // delivers approval request/escalation notices to a channel; the daemon injects
    // a real channel-delivering adapter, while CLI/standalone callers pass `None`
    // and fall back to the no-op (log-only) adapter - unchanged behavior there.
    let route: Arc<dyn approval::ApprovalRouteAdapter> =
        route_adapter.unwrap_or_else(|| Arc::new(approval::NoopRouteAdapter));
    let approval_broker = Arc::new(approval::ApprovalBroker::with_route(route));
    // Deterministic capability registry: builtins + the injected-adapter
    // capabilities (`forge.comment` write-back, `llm.generate` bounded model
    // call). The daemon injects real adapters; CLI/standalone callers pass
    // `SopEngineAdapters::default()`, leaving both fail-closed exactly like
    // `shell.exec`/`notify.channel`.
    let mut capabilities = capability::SopCapabilityRegistry::with_builtins();
    capabilities.register(capability::ForgeCommentCapability::new(forge_adapter));
    capabilities.register(capability::LlmGenerateCapability::new(llm_adapter));
    let mut engine = SopEngine::new(config)
        .with_store(store)
        .with_metrics(SopMetricsCollector::shared())
        .with_run_notifier(run_tx)
        .with_approval_broker(approval_broker)
        .with_capabilities(Arc::new(capabilities))
        .with_decision_models({
            decision_models.extend(decision_model_overrides);
            decision_models
        });
    if let Some(execution_capability) = execution_capability {
        engine = engine.with_execution_capability(execution_capability);
    }
    engine.reload(install_root);
    engine.restore_runs();
    let engine = Arc::new(Mutex::new(engine));
    let audit = Arc::new(SopAuditLogger::new(audit_memory));
    (engine, audit)
}

/// Parse an execution mode string into `SopExecutionMode`, falling back to
/// `Supervised` for unknown values.
pub fn parse_execution_mode(s: &str) -> SopExecutionMode {
    match s.trim().to_lowercase().as_str() {
        "auto" => SopExecutionMode::Auto,
        "step_by_step" => SopExecutionMode::StepByStep,
        "priority_based" => SopExecutionMode::PriorityBased,
        "deterministic" => SopExecutionMode::Deterministic,
        // "supervised" and any unknown value
        _ => SopExecutionMode::Supervised,
    }
}

// ── SOP directory helpers ───────────────────────────────────────

/// Canonical fallback SOPs directory: `<install>/shared/sops`.
fn default_sops_dir(install_root: &Path) -> PathBuf {
    install_root.join("shared").join("sops")
}

/// Resolve the SOPs directory from config, falling back to the canonical
/// shared default.
///
/// A relative `config_dir` resolves against `install_root` (the install root,
/// `config_path`'s parent), matching the `skill-bundles` convention: the
/// documented `shared/sops` value yields `<install>/shared/sops`, the same
/// directory the web/RPC SOP author writes to and the CLI scans. An absolute
/// or `~`-prefixed value is used as-is (`Path::join` replaces the base entirely
/// when the joined path is itself absolute). Unset, empty, or whitespace-only
/// falls back to the canonical `<install>/shared/sops` — the same disabled
/// sentinel `SopConfig::runtime_enabled()` recognizes, so the CLI/RPC scan root
/// never diverges from whether the daemon built an engine.
pub fn resolve_sops_dir(install_root: &Path, config_dir: Option<&str>) -> PathBuf {
    match config_dir {
        Some(dir) if !dir.trim().is_empty() => {
            let expanded = shellexpand::tilde(dir);
            install_root.join(expanded.as_ref())
        }
        _ => default_sops_dir(install_root),
    }
}

/// Resolve `<sops_dir>/<name>`, accepting only a single normal path
/// component so caller-controlled names cannot escape the SOP root.
pub(crate) fn resolve_sop_dir(sops_dir: &Path, name: &str) -> Result<PathBuf> {
    let mut components = Path::new(name).components();
    let single_normal = matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    );
    if single_normal && !name.contains(['/', '\\', '\0']) {
        Ok(sops_dir.join(name))
    } else {
        anyhow::bail!(
            "invalid SOP name '{name}': must be a single path component (no separators, '.', '..', or absolute paths)"
        )
    }
}

// ── SOP loading ─────────────────────────────────────────────────

/// Load all SOPs from the configured directory, resolved against `install_root`.
pub fn load_sops(
    install_root: &Path,
    config_dir: Option<&str>,
    default_execution_mode: SopExecutionMode,
) -> Vec<Sop> {
    let dir = resolve_sops_dir(install_root, config_dir);
    load_sops_from_directory(&dir, default_execution_mode)
}

/// Load a single SOP by directory name from the SOPs root. Errors if the
/// directory or its `SOP.toml` is missing or malformed.
pub fn load_sop_by_name(
    sops_dir: &Path,
    name: &str,
    default_execution_mode: SopExecutionMode,
) -> Result<Sop> {
    load_sop(&resolve_sop_dir(sops_dir, name)?, default_execution_mode)
}

/// Delete an SOP's directory (manifest, steps, everything). Errors if no
/// SOP with that name exists.
pub fn delete_sop(sops_dir: &Path, name: &str) -> Result<()> {
    let _lock = lock_sops_dir(sops_dir)?;
    delete_sop_unlocked(sops_dir, name)
}

fn delete_sop_unlocked(sops_dir: &Path, name: &str) -> Result<()> {
    let dir = resolve_sop_dir(sops_dir, name)?;
    if !dir.exists() {
        anyhow::bail!("SOP '{name}' not found");
    }
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

/// Create a new SOP on disk, refusing to overwrite an existing one. Same
/// normalization and validation as `save_sop`.
pub fn create_sop(sops_dir: &Path, sop: &Sop) -> Result<()> {
    let _lock = lock_sops_dir(sops_dir)?;
    create_sop_unlocked(sops_dir, sop)
}

fn create_sop_unlocked(sops_dir: &Path, sop: &Sop) -> Result<()> {
    if resolve_sop_dir(sops_dir, &sop.name)?.exists() {
        anyhow::bail!("SOP '{}' already exists", sop.name);
    }
    save_sop_unlocked(sops_dir, sop)
}

/// Name of the advisory lock file that serializes authoring writes under a
/// SOP root. It is a plain file, so the directory scan that loads SOPs (which
/// only descends into directories holding a `SOP.toml`) never sees it.
const AUTHORING_LOCK_FILE: &str = ".sop-authoring.lock";

/// How long an authoring call waits for the SOP root before giving up. The
/// operations under the lock are a handful of filesystem calls, so real
/// contention clears in milliseconds; the bound exists so a stuck or killed
/// holder cannot wedge a request thread indefinitely.
const AUTHORING_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Held for the duration of one authoring mutation. The kernel releases the
/// advisory lock when the file handle drops, including on process death, so a
/// crashed writer cannot leave the root permanently locked.
#[derive(Debug)]
struct AuthoringLock {
    _file: std::fs::File,
}

/// Serialize creation, saves, deletions, renames, and proposal application in a SOP root.
///
/// Each of those is a multi-step read-modify-write over a SOP directory, and
/// the daemon runs them concurrently. Independent RPC connections each get
/// their own dispatcher, the gateway serves its authoring routes on the async
/// runtime, and the CLI is a separate process against the same root. Without a
/// shared boundary a create can claim a name between rename's collision check
/// and its move, a save can land between rename's snapshot and its commit and
/// then be overwritten by that stale snapshot, and a failed rename's rollback
/// can revert a save that succeeded in the meantime.
///
/// `File::lock` is advisory and scoped to the open file description, so a
/// fresh handle per acquisition serializes threads within one process and
/// processes against each other, on both Unix and Windows.
///
/// Readers are deliberately not covered. Every write under this lock lands
/// through an atomic file or directory rename, so a concurrent reader sees one
/// whole revision or the other, never a torn one.
fn lock_sops_dir(sops_dir: &Path) -> Result<AuthoringLock> {
    use anyhow::Context as _;

    std::fs::create_dir_all(sops_dir)
        .with_context(|| format!("creating SOP root {} before locking it", sops_dir.display()))?;
    let lock_path = sops_dir.join(AUTHORING_LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("opening SOP authoring lock {}", lock_path.display()))?;

    let deadline = std::time::Instant::now() + AUTHORING_LOCK_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(AuthoringLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "another SOP authoring operation is holding {}; try again",
                        lock_path.display()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(anyhow::Error::new(e).context(format!(
                    "locking SOP authoring root {}",
                    lock_path.display()
                )));
            }
        }
    }
}

/// Resolve `<sops_dir>/<name>` for a SOP that must already exist, refusing
/// anything that is not a real directory sitting directly in the root.
///
/// `resolve_sop_dir` is lexical: it proves the caller passed one path
/// component, not that the component is what it appears to be. A symlink
/// planted in the root passes that check and then silently redirects every
/// subsequent read and write at its target, so an operation that believes it
/// is editing an in-root SOP would rewrite a manifest outside the root
/// entirely. Both checks below are no-follow, and the canonical path is
/// confirmed to stay under the canonical root.
fn resolve_existing_sop_dir(
    sops_dir: &Path,
    name: &str,
) -> std::result::Result<PathBuf, SopAuthorError> {
    let dir = resolve_sop_dir(sops_dir, name).map_err(SopAuthorError::Other)?;
    let Ok(meta) = std::fs::symlink_metadata(&dir) else {
        return Err(SopAuthorError::NotFound(name.to_string()));
    };
    if !meta.is_dir() {
        return Err(SopAuthorError::Other(anyhow::Error::msg(format!(
            "SOP '{name}' is not a directory in the SOP root (a symlink or file cannot be \
             authored through)"
        ))));
    }
    let manifest = dir.join("SOP.toml");
    match std::fs::symlink_metadata(&manifest) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(SopAuthorError::Other(anyhow::Error::msg(format!(
                "SOP '{name}' has a SOP.toml that is not a regular file"
            ))));
        }
        Err(e) => return Err(SopAuthorError::Io(e.into())),
    }
    let (Ok(canonical_dir), Ok(canonical_root)) =
        (std::fs::canonicalize(&dir), std::fs::canonicalize(sops_dir))
    else {
        return Err(SopAuthorError::Other(anyhow::Error::msg(format!(
            "SOP '{name}' could not be resolved inside the SOP root"
        ))));
    };
    if !canonical_dir.starts_with(&canonical_root) {
        return Err(SopAuthorError::Other(anyhow::Error::msg(format!(
            "SOP '{name}' resolves outside the SOP root"
        ))));
    }
    Ok(dir)
}

/// Typed classification of an authoring failure so transports map it to the
/// right status/RPC code without matching on stringified message substrings.
#[derive(Debug)]
pub enum SopAuthorError {
    AlreadyExists(String),
    NotFound(String),
    /// The request was fine; the filesystem was not. Transports map this to a
    /// server error, never to a client input error.
    Io(anyhow::Error),
    Other(anyhow::Error),
}

impl std::fmt::Display for SopAuthorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SopAuthorError::AlreadyExists(name) => write!(f, "SOP '{name}' already exists"),
            SopAuthorError::NotFound(name) => write!(f, "SOP '{name}' not found"),
            SopAuthorError::Io(e) | SopAuthorError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SopAuthorError {}

pub fn create_sop_typed(sops_dir: &Path, sop: &Sop) -> std::result::Result<(), SopAuthorError> {
    let dir = resolve_sop_dir(sops_dir, &sop.name).map_err(SopAuthorError::Other)?;
    let _lock = lock_sops_dir(sops_dir).map_err(SopAuthorError::Io)?;
    // Re-checked under the lock: the bare check above is only a fast reject,
    // and the answer is not trustworthy until nothing else can be writing.
    // `path_occupied`, not `exists`: `exists` follows links, so a dangling
    // symlink would read as free and the save would write through it.
    if path_occupied(&dir) {
        return Err(SopAuthorError::AlreadyExists(sop.name.clone()));
    }
    save_sop_unlocked(sops_dir, sop).map_err(SopAuthorError::Other)
}

pub fn delete_sop_typed(sops_dir: &Path, name: &str) -> std::result::Result<(), SopAuthorError> {
    let dir = resolve_sop_dir(sops_dir, name).map_err(SopAuthorError::Other)?;
    let _lock = lock_sops_dir(sops_dir).map_err(SopAuthorError::Io)?;
    if !dir.exists() {
        return Err(SopAuthorError::NotFound(name.to_string()));
    }
    std::fs::remove_dir_all(&dir).map_err(|e| SopAuthorError::Io(e.into()))
}

/// Rename an existing SOP: move `<sops_dir>/<from>/` to `<sops_dir>/<to>/`
/// and update the manifest's `[sop] name` so the directory and the name the
/// runtime loads stay in agreement.
///
/// Rename is a pure identity change. Only the `[sop] name` value in
/// `SOP.toml` is rewritten, keeping that line's own comment and spacing;
/// steps, triggers, key order, and every other manifest key are left alone,
/// and `SOP.md` is never touched. That keeps a rename from quietly
/// materializing defaults (an execution mode the manifest deliberately left
/// unset, say) the way a load/save round trip would. The one cosmetic change
/// is quote style: a single-quoted name comes back double-quoted.
///
/// One writer at a time. A concurrent `save_sop`, `create_sop_typed`, or
/// second rename against the same SOP can interleave with the steps below;
/// the authoring surfaces are a single daemon, and nothing here adds
/// cross-process locking.
///
/// Ordering is what makes this safe against an interrupted rename. The
/// directory move is a single `rename(2)`, and it goes last:
///
/// 1. collision-check `to` and strict-validate the renamed SOP, before
///    anything on disk moves;
/// 2. rewrite `[sop] name` in place, via a temp file renamed over the
///    manifest, so `SOP.toml` is never half-written;
/// 3. move the directory - the commit point.
///
/// The SOP therefore lives in exactly one directory at every instant: there
/// is no window with two copies (a fork) or zero copies (a loss). An
/// interruption between steps 2 and 3 leaves one directory whose name lags
/// its manifest; re-running the same rename finishes the job. If step 3 fails
/// outright the manifest is rolled back, leaving the SOP exactly as it was
/// found.
///
/// Each step commits through a rename, so a reader and a process killed
/// mid-rename both see one whole revision. The directory holding each renamed
/// entry is flushed afterwards, so on Unix the two steps are durable across a
/// machine crash in the same order they were applied: an interrupted rename
/// leaves the SOP either wholly moved or wholly not, never both places or
/// neither. macOS honors the flush for ordering without draining the device
/// cache, and Windows has no directory-sync primitive, so on those platforms
/// that last step is the filesystem's to keep.
///
/// Errors: `NotFound` if `from` is not an SOP directory, `AlreadyExists` if
/// anything already occupies `to`, and `Other` for an invalid name (the same
/// single-path-component check every other authoring helper applies), a SOP
/// that strict validation rejects, or an I/O failure.
pub fn rename_sop_typed(
    sops_dir: &Path,
    from: &str,
    to: &str,
    default_execution_mode: SopExecutionMode,
) -> std::result::Result<(), SopAuthorError> {
    let to_dir = resolve_sop_dir(sops_dir, to).map_err(SopAuthorError::Other)?;
    if from == to {
        return Err(SopAuthorError::Other(anyhow::Error::msg(format!(
            "SOP '{from}' is already named '{to}'"
        ))));
    }
    // Everything from here to the move is one transaction. Without the lock a
    // create could claim `to` after the collision check, or a save could land
    // between the snapshot and the commit and then be reverted by it.
    let _lock = lock_sops_dir(sops_dir).map_err(SopAuthorError::Io)?;
    let from_dir = resolve_existing_sop_dir(sops_dir, from)?;
    // Collision check under the lock, so the answer still holds at the move.
    // `same_path` keeps a case-only rename ('Deploy' -> 'deploy') working on
    // case-insensitive filesystems, where the target reports as occupied by
    // the source itself.
    if path_occupied(&to_dir) && !same_path(&from_dir, &to_dir) {
        return Err(SopAuthorError::AlreadyExists(to.to_string()));
    }

    // Strict-save validation still applies: a rename cannot put a SOP back on
    // disk that `save_sop` would have refused to write in the first place.
    let mut renamed = load_sop(&from_dir, default_execution_mode).map_err(classify_author_error)?;
    renamed.name = to.to_string();
    let validation = validate_sop_strict(&renamed);
    if !validation.is_ok() {
        return Err(SopAuthorError::Other(anyhow::Error::msg(format!(
            "SOP rejected: {}",
            validation.blocking.join("; ")
        ))));
    }

    let manifest_path = from_dir.join("SOP.toml");
    let original =
        std::fs::read_to_string(&manifest_path).map_err(|e| SopAuthorError::Io(e.into()))?;
    let updated = manifest_with_name(&original, to).map_err(SopAuthorError::Other)?;

    match write_file_atomic_detailed(&manifest_path, &updated) {
        Ok(()) => {}
        Err(AtomicWriteError::NotPublished(e)) => return Err(SopAuthorError::Io(e)),
        // The manifest already names `to`. Stopping here would leave the SOP
        // under its old directory with a manifest that disagrees with it, and
        // the rollback below never runs for an early return. Finish the move
        // so directory and manifest agree again; the only thing lost is the
        // power-loss guarantee for this one entry, the same trade the flush
        // after the move already makes.
        Err(AtomicWriteError::PublishedNotFlushed(e)) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "error": format!("{e}"),
                        "from": from,
                        "to": to,
                    })),
                "SOP rename published the new manifest but could not flush its directory; \
                 completing the move so the directory and manifest agree"
            );
        }
    }
    if let Err(e) = std::fs::rename(&from_dir, &to_dir) {
        // The move is the commit point; it did not happen, so put the old
        // name back rather than leaving a directory that disagrees with its
        // manifest. If even that fails the SOP is left in the mismatched
        // state, so the caller has to hear about it.
        let mut msg = format!("failed to move SOP '{from}' to '{to}': {e}");
        if let Err(rollback) = write_file_atomic(&manifest_path, &original) {
            msg.push_str(&format!(
                "; the manifest could not be rolled back and still names '{to}' \
                 (re-run the rename to finish it): {rollback}"
            ));
        }
        return Err(SopAuthorError::Io(anyhow::Error::msg(msg)));
    }
    // The move already happened and is visible, so a failure to flush the SOP
    // root cannot be reported as a failed rename: the caller would retry an
    // operation that has in fact completed. Record it instead, because the
    // only thing lost is the power-loss guarantee.
    if let Err(e) = sync_dir(sops_dir) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "error": format!("{e}"),
                    "from": from,
                    "to": to,
                })),
            "SOP rename committed but the SOP root could not be synchronized"
        );
    }
    Ok(())
}

/// Split a failure into "the filesystem broke" and "the SOP is wrong", so a
/// transport can answer a caller with a server error rather than telling them
/// to fix input that was never the problem. A malformed manifest is the
/// caller's; an unreadable one is ours.
fn classify_author_error(e: anyhow::Error) -> SopAuthorError {
    if e.chain().any(|cause| cause.is::<std::io::Error>()) {
        SopAuthorError::Io(e)
    } else {
        SopAuthorError::Other(e)
    }
}

/// Whether anything already occupies `path`, a broken symlink included -
/// `Path::exists` follows links and reports those as absent, which would let
/// a rename land on top of one.
fn path_occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Whether both paths resolve to the same directory on disk. Used to tell a
/// case-only rename on a case-insensitive filesystem apart from a genuine
/// collision with a different SOP; anything that fails to canonicalize is
/// treated as a collision.
fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Rewrite only `[sop] name` in a SOP manifest, preserving every other key,
/// comment, and ordering decision in the document.
fn manifest_with_name(manifest_src: &str, new_name: &str) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = manifest_src
        .parse()
        .map_err(|e| anyhow::Error::msg(format!("SOP.toml is not valid TOML: {e}")))?;
    let table = doc
        .get_mut("sop")
        .and_then(toml_edit::Item::as_table_like_mut)
        .ok_or_else(|| anyhow::Error::msg("SOP.toml has no [sop] table"))?;
    match table
        .get_mut("name")
        .and_then(toml_edit::Item::as_value_mut)
    {
        // Swap the string in place and put the original decor back, so a
        // trailing comment on the name line (`name = "x" # note`) and the
        // surrounding whitespace survive the edit.
        Some(existing) => {
            let decor = existing.decor().clone();
            *existing = toml_edit::Value::from(new_name);
            *existing.decor_mut() = decor;
        }
        None => {
            table.insert("name", toml_edit::value(new_name));
        }
    }
    Ok(doc.to_string())
}

/// Replace a file's contents atomically: stage a sibling temp file, flush it
/// to disk, then rename it over the target. Readers see either the old
/// contents or the new ones, never a half-written file, and a reader holding
/// the target open does not stop the replace on any platform.
///
/// The staging file is created fresh and exclusively under a name nothing can
/// predict. A fixed name like `.SOP.toml.tmp` would be wrong twice over: two
/// concurrent writers would share one staging path and could commit each
/// other's bytes, and a symlink planted at that name would be followed and its
/// target truncated. The target's permissions carry over, so replacing the
/// inode cannot widen a deliberately tight manifest mode.
fn write_file_atomic(path: &Path, contents: &str) -> Result<()> {
    write_file_atomic_detailed(path, contents).map_err(AtomicWriteError::into_inner)
}

/// How an atomic replace failed, which decides what a caller may assume
/// about the file on disk.
#[derive(Debug)]
enum AtomicWriteError {
    /// The new contents never became visible: the target still holds exactly
    /// what it held before.
    NotPublished(anyhow::Error),
    /// The new contents replaced the target and are what every reader now
    /// sees; only flushing the directory entry failed. A retry would rewrite
    /// identical bytes, and treating this as "nothing changed" would be false.
    PublishedNotFlushed(anyhow::Error),
}

impl AtomicWriteError {
    fn into_inner(self) -> anyhow::Error {
        match self {
            Self::NotPublished(e) | Self::PublishedNotFlushed(e) => e,
        }
    }
}

/// [`write_file_atomic`], telling a failure before the replace apart from a
/// failure after it.
fn write_file_atomic_detailed(path: &Path, contents: &str) -> Result<(), AtomicWriteError> {
    use std::io::Write as _;

    let Some(dir) = path.parent() else {
        return Err(AtomicWriteError::NotPublished(anyhow::Error::msg(format!(
            "cannot write '{}': no parent directory",
            path.display()
        ))));
    };

    let stage = || -> Result<tempfile::NamedTempFile> {
        let mut tmp = tempfile::Builder::new().make_in(dir, create_staging_file)?;
        tmp.write_all(contents.as_bytes())?;
        tmp.as_file().sync_all()?;
        if let Ok(existing) = std::fs::metadata(path) {
            tmp.as_file().set_permissions(existing.permissions())?;
        }
        Ok(tmp)
    };
    let mut staged = stage()
        .map_err(AtomicWriteError::NotPublished)?
        .into_temp_path();
    // `std::fs::rename`, not `persist`: on Windows `persist` is a bare
    // `MoveFileExW`, which cannot replace a file that any reader holds open.
    // `rename` retries that refusal with POSIX semantics, which swap the name
    // while open readers keep the old contents, as long as they opened it with
    // delete sharing (std's own opens do). On Unix both are rename(2).
    std::fs::rename(&staged, path)
        .map_err(|e| AtomicWriteError::NotPublished(anyhow::Error::new(e)))?;
    // The staging name no longer exists, so there is nothing left to clean up.
    staged.disable_cleanup(true);
    // Flushing the file is only half of it: until the directory entry that
    // names it is on disk too, a power loss can take the rename back. But the
    // rename has already happened and is visible, so a failure here must not
    // be reported as though the file were unchanged.
    sync_dir(dir).map_err(AtomicWriteError::PublishedNotFlushed)
}

/// Create a staging file the way `NamedTempFile::new_in` does (exclusively,
/// owner-only on Unix) but without the Windows temporary attribute: `persist`
/// would clear that attribute, and the plain rename that publishes the file
/// would carry it onto the target.
fn create_staging_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

#[cfg(test)]
thread_local! {
    // Number of upcoming `sync_dir` calls on this thread that fail, so a test
    // can land a failure after an atomic replace has already published.
    static FAIL_NEXT_SYNC_DIR: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn injected_sync_dir_failure() -> Option<anyhow::Error> {
    FAIL_NEXT_SYNC_DIR.with(|remaining| {
        let n = remaining.get();
        (n > 0).then(|| {
            remaining.set(n - 1);
            anyhow::Error::msg("injected directory sync failure")
        })
    })
}

/// Flush a directory's entries so a rename into or out of it survives a
/// machine crash, not just a process crash.
///
/// Unix exposes this as `fsync` on a handle to the directory itself. macOS
/// honors it for ordering but does not force the device cache to drain the way
/// `F_FULLFSYNC` would, so the guarantee there is the filesystem's rather than
/// the hardware's. Windows has no equivalent: a directory handle needs backup
/// semantics even to open, and `FlushFileBuffers` defines no durability
/// contract for one, so ordering stays the filesystem's to keep.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<()> {
    use anyhow::Context as _;

    #[cfg(test)]
    if let Some(e) = injected_sync_dir_failure() {
        return Err(e);
    }
    std::fs::File::open(dir)
        .and_then(|handle| handle.sync_all())
        .with_context(|| format!("synchronizing directory {}", dir.display()))
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<()> {
    #[cfg(test)]
    if let Some(e) = injected_sync_dir_failure() {
        return Err(e);
    }
    Ok(())
}

/// Project the live run state for `run_id` onto `sop`'s graph. Errors if
/// the run is unknown or the engine lock is poisoned.
pub fn run_overlay_for(
    sop: &Sop,
    engine: &Arc<Mutex<SopEngine>>,
    run_id: &str,
) -> Result<RunOverlay> {
    let guard = engine
        .lock()
        .map_err(|_| anyhow::Error::msg("SOP engine lock poisoned"))?;
    let run = guard
        .get_run(run_id)
        .ok_or_else(|| anyhow::Error::msg(format!("run '{run_id}' not found")))?;
    let graph = SopGraph::from_sop(sop);
    Ok(RunOverlay::project(&graph, run))
}

/// Full detail for one run — the step results, tool calls, timings, and
/// failure output that [`SopRunSummary`] deliberately omits, plus whether the
/// run is still live. `SopEngine::get_run` is the single lookup owner: it
/// already searches active runs and the retained terminal window.
pub fn run_detail_for(
    engine: &Arc<Mutex<SopEngine>>,
    run_id: &str,
) -> Result<(crate::sop::types::SopRun, bool)> {
    let guard = engine
        .lock()
        .map_err(|_| anyhow::Error::msg("SOP engine lock poisoned"))?;
    let active = guard.active_runs().contains_key(run_id);
    guard
        .get_run(run_id)
        .cloned()
        .map(|run| (run, active))
        .ok_or_else(|| anyhow::Error::msg(format!("run '{run_id}' not found")))
}

/// Enumerate every run the engine holds (active + retained terminal),
/// newest first, optionally scoped to one SOP. Errors only if the engine
/// lock is poisoned. This is the Runs surface's data source.
pub fn run_summaries_for(
    engine: &Arc<Mutex<SopEngine>>,
    sop_name: Option<&str>,
) -> Result<Vec<SopRunSummary>> {
    let guard = engine
        .lock()
        .map_err(|_| anyhow::Error::msg("SOP engine lock poisoned"))?;
    Ok(guard.run_summaries(sop_name))
}

/// Renumber steps to a contiguous 1..=N sequence (positional order wins)
/// and remap every internal reference: `routing.next`, `depends_on`,
/// switch `goto` targets, and `on_failure: goto`. References to steps that
/// no longer exist are dropped (`goto` falls back to `Fail`). No-op when
/// step numbers are ambiguous (duplicates), since a remap would guess.
/// Runs automatically inside `save_sop`.
pub fn normalize_step_numbers(sop: &mut Sop) {
    let mut seen = std::collections::HashSet::new();
    if !sop.steps.iter().all(|s| seen.insert(s.number)) {
        return;
    }
    let remap: std::collections::HashMap<u32, u32> = sop
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            (
                s.number,
                u32::try_from(i).unwrap_or(u32::MAX).saturating_add(1),
            )
        })
        .collect();
    for (i, step) in sop.steps.iter_mut().enumerate() {
        step.number = u32::try_from(i).unwrap_or(u32::MAX).saturating_add(1);
        step.routing.next = step.routing.next.and_then(|n| remap.get(&n).copied());
        step.routing.depends_on = step
            .routing
            .depends_on
            .iter()
            .filter_map(|d| remap.get(d).copied())
            .collect();
        for rule in &mut step.routing.switch {
            rule.goto = rule.goto.and_then(|g| remap.get(&g).copied());
        }
        if let StepFailure::Goto { step: target } = step.on_failure {
            step.on_failure = remap
                .get(&target)
                .map(|s| StepFailure::Goto { step: *s })
                .unwrap_or(StepFailure::Fail);
        }
        for call in &mut step.calls {
            binding::remap_step_refs(&mut call.args, &remap);
        }
    }
}

/// Whether `path` is a SOP definition directory: a directory holding a
/// `SOP.toml`. The loader and the disabled-runtime notice share this test, so
/// the notice counts exactly what the loader would try to load.
fn is_sop_definition_dir(path: &Path) -> bool {
    path.is_dir() && path.join("SOP.toml").exists()
}

/// Number of SOP definition directories directly under `sops_dir`. Read-only:
/// it never creates the directory, and an absent or unreadable one counts as 0.
fn count_sop_definitions(sops_dir: &Path) -> usize {
    std::fs::read_dir(sops_dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| is_sop_definition_dir(&entry.path()))
                .count()
        })
        .unwrap_or(0)
}

/// The SOP definitions that sit unused because the SOP runtime is off.
///
/// Returns the directory and the number of definitions in it when
/// `SopConfig::runtime_enabled()` is false and the directory the CLI and RPC
/// surfaces would scan (`resolve_sops_dir`) holds at least one. `None` when the
/// runtime is enabled, or the directory is absent or has no definitions.
fn disabled_sop_definitions(config: &SopConfig, install_root: &Path) -> Option<(PathBuf, usize)> {
    if config.runtime_enabled() {
        return None;
    }
    let dir = resolve_sops_dir(install_root, config.sops_dir.as_deref());
    match count_sop_definitions(&dir) {
        0 => None,
        count => Some((dir, count)),
    }
}

/// Log one operator-facing notice when SOP definitions exist but the runtime is
/// off, so a missing `sop.sops_dir` is not mistaken for broken SOPs. Changes no
/// state: activation stays with `SopConfig::runtime_enabled()`.
pub fn warn_if_sop_definitions_disabled(config: &SopConfig, install_root: &Path) {
    let Some((dir, count)) = disabled_sop_definitions(config, install_root) else {
        return;
    };
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
            // Operator-facing notice. Without a category from an enclosing
            // span an event can store as `internal`, which the dashboard Logs
            // view hides by default.
            .with_category(::zeroclaw_log::EventCategory::System)
            .with_attrs(::serde_json::json!({
                "sops_dir": dir.display().to_string(),
                "definitions": count,
            })),
        "SOP definitions are present in the default SOP directory, but the SOP runtime is \
         disabled because `sop.sops_dir` is unset or empty, so they are not loaded or run; \
         set `sop.sops_dir` to `shared/sops` to enable it"
    );
}

/// Load SOPs from a specific directory. Each subdirectory may contain
/// `SOP.toml` (metadata + triggers) and `SOP.md` (procedure steps).
pub fn load_sops_from_directory(
    sops_dir: &Path,
    default_execution_mode: SopExecutionMode,
) -> Vec<Sop> {
    load_sops_from_directory_report(sops_dir, default_execution_mode).0
}

/// Load all SOPs from the configured directory and also return the ones that
/// failed to load, as `(directory name, error)`, for `zeroclaw sop validate`.
pub fn load_sops_report(
    install_root: &Path,
    config_dir: Option<&str>,
    default_execution_mode: SopExecutionMode,
) -> (Vec<Sop>, Vec<(String, String)>) {
    let dir = resolve_sops_dir(install_root, config_dir);
    load_sops_from_directory_report(&dir, default_execution_mode)
}

fn load_sops_from_directory_report(
    sops_dir: &Path,
    default_execution_mode: SopExecutionMode,
) -> (Vec<Sop>, Vec<(String, String)>) {
    let mut sops = Vec::new();
    let mut failures = Vec::new();

    let Ok(entries) = std::fs::read_dir(sops_dir) else {
        return (sops, failures);
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !is_sop_definition_dir(&path) {
            continue;
        }

        match load_sop(&path, default_execution_mode) {
            Ok(sop) => sops.push(sop),
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    &format!("Failed to load SOP from {}", path.display().to_string())
                );
                let name = entry.file_name().to_string_lossy().into_owned();
                failures.push((name, format!("{e:#}")));
            }
        }
    }

    sops.sort_by(|a, b| a.name.cmp(&b.name));
    failures.sort();
    (sops, failures)
}

/// Load a single SOP from a directory containing SOP.toml and optionally SOP.md.
fn load_sop(sop_dir: &Path, default_execution_mode: SopExecutionMode) -> Result<Sop> {
    let toml_path = sop_dir.join("SOP.toml");
    let toml_content = std::fs::read_to_string(&toml_path)?;
    let manifest: SopManifest = toml::from_str(&toml_content)?;

    let md_path = sop_dir.join("SOP.md");
    let mut steps = if md_path.exists() {
        let md_content = std::fs::read_to_string(&md_path)?;
        parse_steps(&md_content)
    } else if !manifest.steps.is_empty() {
        normalize_manifest_steps(manifest.steps)
    } else {
        Vec::new()
    };

    for pos in &manifest.positions {
        if let Some(step) = steps.iter_mut().find(|s| s.number == pos.step) {
            step.pos = Some(types::StepPos { x: pos.x, y: pos.y });
        }
    }
    let SopMeta {
        name,
        description,
        version,
        priority,
        execution_mode,
        cooldown_secs,
        max_concurrent,
        deterministic,
        admission_policy,
        max_pending_approvals,
        agent,
    } = manifest.sop;

    // When deterministic=true, override execution_mode to Deterministic
    let effective_mode = if deterministic {
        SopExecutionMode::Deterministic
    } else {
        execution_mode.unwrap_or(default_execution_mode)
    };

    let sop = Sop {
        name,
        description,
        version,
        priority,
        execution_mode: effective_mode,
        triggers: manifest.triggers,
        steps,
        cooldown_secs,
        max_concurrent,
        location: Some(sop_dir.to_path_buf()),
        deterministic,
        admission_policy,
        max_pending_approvals,
        agent,
        decision: manifest.decision,
    };
    if let Some(spec) = &sop.decision {
        spec.validate(
            &sop.name,
            sop.deterministic,
            !decision::part_steps(&sop).is_empty(),
        )?;
    }
    decision::validate_parts(&sop)?;
    capability::SopCapabilityRegistry::with_builtins().validate_sop(&sop)?;
    Ok(sop)
}

fn normalize_manifest_steps(mut steps: Vec<SopStep>) -> Vec<SopStep> {
    for (idx, step) in steps.iter_mut().enumerate() {
        if step.number == 0 {
            step.number = u32::try_from(idx).unwrap_or(u32::MAX).saturating_add(1);
        }
        if step.title.is_empty() {
            step.title = step
                .capability
                .clone()
                .unwrap_or_else(|| step.kind.to_string());
        }
    }
    steps
}

// ── Markdown step parser ────────────────────────────────────────

/// A parser behavior or `SOP.md` bullet understood by [`parse_steps`].
///
/// The catalog is the source for the generated syntax reference. Bullet
/// prefixes are also consumed by the parser below, so adding a supported
/// bullet requires updating one source-side entry rather than a separate
/// hand-maintained documentation list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SopStepSyntaxKey {
    StepsSection,
    NumberedItem,
    BoldTitle,
    Tools,
    AllowTools,
    DenyTools,
    RequiresConfirmation,
    Kind,
    Capability,
    With,
    Input,
    Output,
    When,
    Next,
    Terminal,
    DependsOn,
    Switch,
    OnFailure,
    Mode,
    Agent,
    Call,
    Prompt,
    Policy,
    Edit,
    Decide,
    UnlessDecided,
    ContinuationBody,
}

impl SopStepSyntaxKey {
    fn bullet_prefixes(self) -> &'static [&'static str] {
        match self {
            Self::Tools => &["tools:"],
            Self::AllowTools => &["allow-tools:", "allow_tools:"],
            Self::DenyTools => &["deny-tools:", "deny_tools:"],
            Self::RequiresConfirmation => &["requires_confirmation:"],
            Self::Kind => &["kind:"],
            Self::Capability => &["capability:"],
            Self::With => &["with:"],
            Self::Input => &["input:"],
            Self::Output => &["output:"],
            Self::When => &["when:"],
            Self::Next => &["next:"],
            Self::Terminal => &["terminal:"],
            Self::DependsOn => &["depends_on:", "depends-on:"],
            Self::Switch => &["switch:"],
            Self::OnFailure => &["on_failure:", "on-failure:"],
            Self::Mode => &["mode:"],
            Self::Agent => &["agent:"],
            Self::Call => &["call:"],
            Self::Prompt => &["prompt:"],
            Self::Policy => &["policy:"],
            Self::Edit => &["edit:"],
            Self::Decide => &["decide:"],
            Self::UnlessDecided => &["unless_decided:", "unless-decided:"],
            Self::StepsSection | Self::NumberedItem | Self::BoldTitle | Self::ContinuationBody => {
                &[]
            }
        }
    }
}

/// One source-owned entry in the generated SOP syntax reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SopStepSyntaxSpec {
    /// The parser behavior or bullet this entry documents.
    pub key: SopStepSyntaxKey,
    /// Human-readable explanation rendered into `docs/book/src/sop/syntax.md`.
    pub description: &'static str,
}

/// Parser behavior and bullet catalog used by the SOP syntax reference.
pub const SOP_STEP_SYNTAX_CATALOG: &[SopStepSyntaxSpec] = &[
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::StepsSection,
        description: "The `## Steps` section is parsed until the next level-two heading.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::NumberedItem,
        description: "Numbered items (`1.`, `2.`, ...) define step order.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::BoldTitle,
        description: "Leading bold text (`**Title**`) becomes the step title; the remaining text becomes its body.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Tools,
        description: "`- tools:` maps to `suggested_tools` and provides advisory tool names for the step.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::AllowTools,
        description: "`- allow-tools:` (or `- allow_tools:`) defines an explicit per-step tool allow-list.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::DenyTools,
        description: "`- deny-tools:` (or `- deny_tools:`) defines an explicit per-step tool deny-list.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::RequiresConfirmation,
        description: "`- requires_confirmation: true` enforces approval for that step.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Kind,
        description: "`- kind:` accepts `execute` (default), `checkpoint`/`approval`, or `capability`; a checkpoint pauses deterministic execution, while `requires_confirmation: true` requires approval in any execution mode.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Capability,
        description: "`- capability:` names the deterministic capability used by a `kind: capability` step.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::With,
        description: "`- with:` supplies the structured input for a capability step.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Input,
        description: "`- input:` attaches a JSON Schema-like input contract to the step boundary.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Output,
        description: "`- output:` attaches a JSON Schema-like output contract to the step boundary.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::When,
        description: "`- when:` is evaluated against accumulated completed-step outputs after the current step finishes. A false guard bypasses `switch` and explicit `next`, taking the linear successor or completing when the step is terminal or has no successor. With a true or absent guard, a non-empty `switch` takes precedence over `next`; without a switch, an explicit `next` is used before terminal or linear routing.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Next,
        description: "`- next:` routes to an explicit successor only when the top-level `when` allows routing and no `switch` ports are declared; ineligible routed steps are marked `skipped` and leave the run `pending` instead of dispatching.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Terminal,
        description: "`- terminal: true` completes the run instead of advancing to another step; the final step also completes when it has no linear successor.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::DependsOn,
        description: "`- depends_on:` (or `- depends-on:`) lists prerequisite steps for a non-linear run.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Switch,
        description: "`- switch:` defines ordered `name>condition>step` ports for multi-branch routing. With a true or absent top-level `when`, the first matching port wins; an unmatched switch completes the run, and `next` plus the linear successor are ignored. A false top-level `when` bypasses switch evaluation.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::OnFailure,
        description: "`- on_failure:` (or `- on-failure:`) accepts `fail`, `retry:<count>`, or `goto:<step>` and is enforced for reported step failures and output-schema failures.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Mode,
        description: "`- mode:` overrides the SOP execution mode for that step.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Agent,
        description: "`- agent:` overrides the parent agent alias for that step.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Call,
        description: "`- call:` adds a JSON planned tool call to the step when the value parses as a planned call.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Prompt,
        description: "`- prompt:` sets the approval-gate notice template.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Policy,
        description: "`- policy:` names an approval-broker policy in `[sop.approval].policies`; the policy gates approval through required-group membership and quorum. An absent policy fails closed rather than clearing on a single approval, while omission leaves the gate unpoliced.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Edit,
        description: "`- edit:` opts a checkpoint into editing the named field before resume.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::Decide,
        description: "`- decide:` makes the step a conditional part: a yes/no question the SOP's `[decision]` model answers about the triggering event when the run starts. The step runs only on yes; on no it is recorded as skipped and the run continues. If the model cannot answer, or its gate or mode answer is unusable, the step runs.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::UnlessDecided,
        description: "`- unless_decided: N` skips the step when step N's `decide` question was answered yes, so one decision can switch between alternative sets of steps.",
    },
    SopStepSyntaxSpec {
        key: SopStepSyntaxKey::ContinuationBody,
        description: "Unrecognized sub-bullets and other non-empty continuation lines are appended to the step body.",
    },
];

fn parse_step_bullet(bullet: &str) -> Option<(SopStepSyntaxKey, &str)> {
    SOP_STEP_SYNTAX_CATALOG.iter().find_map(|spec| {
        spec.key
            .bullet_prefixes()
            .iter()
            .find_map(|prefix| bullet.strip_prefix(prefix).map(|value| (spec.key, value)))
    })
}

/// Parse procedure steps from SOP.md content.
/// Expects a `## Steps` heading followed by numbered items (`1.`, `2.`, …).
/// Each item's first bold text (`**...**`) is the step title; the rest is body.
/// Sub-bullets parse execution hints and dark per-step contract metadata.
pub fn parse_steps(md: &str) -> Vec<SopStep> {
    let mut steps = Vec::new();
    let mut in_steps_section = false;
    let mut current = StepParseState::default();

    for line in md.lines() {
        let trimmed = line.trim();

        // Detect ## Steps heading
        if trimmed.starts_with("## ") {
            if trimmed.eq_ignore_ascii_case("## steps") || trimmed.eq_ignore_ascii_case("## Steps")
            {
                in_steps_section = true;
                continue;
            }
            // Any other ## heading ends the steps section
            if in_steps_section {
                // Flush pending step
                current.flush_into(&mut steps);
                in_steps_section = false;
            }
            continue;
        }

        if !in_steps_section {
            continue;
        }

        // Check for numbered item: `1.`, `2.`, etc.
        if let Some(rest) = parse_numbered_item(trimmed) {
            // Flush previous step
            current.flush_into(&mut steps);

            let step_num = u32::try_from(steps.len())
                .unwrap_or(u32::MAX)
                .saturating_add(1);
            current.reset_for_step(step_num);

            // Extract title from bold text: **title** — body
            if let Some((title, body)) = extract_bold_title(rest) {
                current.title = title;
                current.body = body;
            } else {
                current.title = rest.to_string();
            }
            continue;
        }

        // Sub-bullet parsing (only when inside a step)
        if current.number.is_some() && trimmed.starts_with("- ") {
            let bullet = trimmed.trim_start_matches("- ").trim();
            if let Some((key, val)) = parse_step_bullet(bullet) {
                match key {
                    SopStepSyntaxKey::Tools => {
                        current.tools = parse_csv_list(val);
                    }
                    SopStepSyntaxKey::AllowTools => {
                        ensure_scope(&mut current.scope).allow = Some(parse_csv_list(val));
                    }
                    SopStepSyntaxKey::DenyTools => {
                        ensure_scope(&mut current.scope).deny = parse_csv_list(val);
                    }
                    SopStepSyntaxKey::RequiresConfirmation => {
                        current.requires_confirmation = val.trim().eq_ignore_ascii_case("true");
                    }
                    SopStepSyntaxKey::Kind => {
                        current.kind = parse_step_kind(val);
                    }
                    SopStepSyntaxKey::Capability => {
                        current.capability = Some(val.trim().to_string());
                    }
                    SopStepSyntaxKey::With => {
                        current.capability_input = Some(parse_value_fragment(val.trim()));
                    }
                    SopStepSyntaxKey::Input => {
                        ensure_schema(&mut current.schema).input =
                            Some(parse_value_fragment(val.trim()));
                    }
                    SopStepSyntaxKey::Output => {
                        ensure_schema(&mut current.schema).output =
                            Some(parse_value_fragment(val.trim()));
                    }
                    SopStepSyntaxKey::When => {
                        let val = val.trim();
                        if !val.is_empty() {
                            current.routing.when = Some(val.to_string());
                        }
                    }
                    SopStepSyntaxKey::Next => {
                        current.routing.next = val.trim().parse::<u32>().ok();
                    }
                    SopStepSyntaxKey::Terminal => {
                        current.routing.terminal = val.trim().eq_ignore_ascii_case("true");
                    }
                    SopStepSyntaxKey::DependsOn => {
                        current.routing.depends_on = parse_u32_list(val);
                    }
                    SopStepSyntaxKey::Switch => {
                        current.routing.switch = parse_switch_rules(val);
                    }
                    SopStepSyntaxKey::OnFailure => {
                        current.on_failure = parse_step_failure(val);
                    }
                    SopStepSyntaxKey::Mode => {
                        current.mode = Some(parse_execution_mode(val));
                    }
                    SopStepSyntaxKey::Agent => {
                        let trimmed_val = val.trim();
                        current.agent = (!trimmed_val.is_empty()).then(|| trimmed_val.to_string());
                    }
                    SopStepSyntaxKey::Call => {
                        if let Ok(call) = serde_json::from_str::<PlannedToolCall>(val.trim()) {
                            current.calls.push(call);
                        }
                    }
                    SopStepSyntaxKey::Prompt => {
                        let val = val.trim();
                        if !val.is_empty() {
                            current.gate_prompt = Some(val.to_string());
                        }
                    }
                    SopStepSyntaxKey::Decide => {
                        let val = val.trim();
                        if !val.is_empty() {
                            current.decide = Some(val.to_string());
                        }
                    }
                    SopStepSyntaxKey::UnlessDecided => {
                        current.unless_decided = val.trim().parse::<u32>().ok();
                    }
                    SopStepSyntaxKey::Policy => {
                        let val = val.trim();
                        current.policy = if val.is_empty() {
                            None
                        } else {
                            Some(val.to_string())
                        };
                    }
                    SopStepSyntaxKey::Edit => {
                        // Editable-field opt-in for a checkpoint gate: the named field of
                        // the piped value an approver may amend before the run resumes.
                        let val = val.trim();
                        current.edit = if val.is_empty() {
                            None
                        } else {
                            Some(val.to_string())
                        };
                    }
                    SopStepSyntaxKey::StepsSection
                    | SopStepSyntaxKey::NumberedItem
                    | SopStepSyntaxKey::BoldTitle
                    | SopStepSyntaxKey::ContinuationBody => {
                        unreachable!("non-bullet SOP syntax key returned by parse_step_bullet")
                    }
                }
            } else {
                // Continuation body line
                if !current.body.is_empty() {
                    current.body.push('\n');
                }
                current.body.push_str(trimmed);
            }
            continue;
        }

        // Continuation line for step body
        if current.number.is_some() && !trimmed.is_empty() {
            if !current.body.is_empty() {
                current.body.push('\n');
            }
            current.body.push_str(trimmed);
        }
    }

    // Flush final step
    current.flush_into(&mut steps);

    steps
}

#[derive(Default)]
struct StepParseState {
    number: Option<u32>,
    title: String,
    body: String,
    tools: Vec<String>,
    requires_confirmation: bool,
    kind: SopStepKind,
    capability: Option<String>,
    capability_input: Option<serde_json::Value>,
    schema: Option<StepSchema>,
    scope: Option<StepToolScope>,
    routing: StepRouting,
    on_failure: StepFailure,
    mode: Option<SopExecutionMode>,
    calls: Vec<PlannedToolCall>,
    agent: Option<String>,
    policy: Option<String>,
    gate_prompt: Option<String>,
    edit: Option<String>,
    decide: Option<String>,
    unless_decided: Option<u32>,
}

impl StepParseState {
    fn reset_for_step(&mut self, number: u32) {
        *self = Self {
            number: Some(number),
            ..Self::default()
        };
    }

    fn flush_into(&mut self, steps: &mut Vec<SopStep>) {
        let Some(n) = self.number.take() else {
            return;
        };
        steps.push(SopStep {
            number: n,
            title: std::mem::take(&mut self.title),
            body: self.body.trim().to_string(),
            suggested_tools: std::mem::take(&mut self.tools),
            requires_confirmation: self.requires_confirmation,
            kind: self.kind,
            capability: self.capability.take(),
            capability_input: self.capability_input.take(),
            schema: self.schema.take(),
            scope: self.scope.take(),
            routing: std::mem::take(&mut self.routing),
            on_failure: std::mem::take(&mut self.on_failure),
            mode: self.mode.take(),
            calls: std::mem::take(&mut self.calls),
            pos: None,
            agent: self.agent.take(),
            policy: self.policy.take(),
            gate_prompt: self.gate_prompt.take(),
            edit: self.edit.take(),
            decide: self.decide.take(),
            unless_decided: self.unless_decided.take(),
        });
        *self = Self::default();
    }
}

fn parse_csv_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

fn parse_u32_list(value: &str) -> Vec<u32> {
    value
        .split(',')
        .filter_map(|item| item.trim().parse::<u32>().ok())
        .collect()
}

fn parse_switch_rules(value: &str) -> Vec<SwitchRule> {
    value
        .split(';')
        .filter_map(|seg| {
            let mut parts = seg.splitn(3, '>');
            let name = parts.next().unwrap_or("").trim().to_string();
            if name.is_empty() {
                return None;
            }
            let when = parts.next().unwrap_or("").trim();
            let goto = parts.next().unwrap_or("").trim();
            Some(SwitchRule {
                name,
                when: (!when.is_empty()).then(|| when.to_string()),
                goto: goto.parse::<u32>().ok(),
            })
        })
        .collect()
}

fn parse_step_kind(value: &str) -> SopStepKind {
    match value.trim().to_ascii_lowercase().as_str() {
        "checkpoint" | "approval" => SopStepKind::Checkpoint,
        "capability" => SopStepKind::Capability,
        _ => SopStepKind::Execute,
    }
}

fn parse_value_fragment(value: &str) -> serde_json::Value {
    if let Ok(json) = serde_json::from_str(value) {
        return json;
    }
    let wrapped = format!("value = {value}");
    if let Ok(toml_value) = toml::from_str::<toml::Value>(&wrapped)
        && let Some(value) = toml_value.get("value")
        && let Ok(json) = serde_json::to_value(value)
    {
        return json;
    }
    serde_json::Value::String(value.into())
}

fn parse_step_failure(value: &str) -> StepFailure {
    let value = value.trim();
    if value.eq_ignore_ascii_case("fail") {
        return StepFailure::Fail;
    }
    if let Some(max) = value
        .strip_prefix("retry:")
        .or_else(|| value.strip_prefix("retry "))
        .and_then(|raw| raw.trim().parse::<u32>().ok())
    {
        return StepFailure::Retry { max };
    }
    if let Some(step) = value
        .strip_prefix("goto:")
        .or_else(|| value.strip_prefix("goto "))
        .and_then(|raw| raw.trim().parse::<u32>().ok())
    {
        return StepFailure::Goto { step };
    }
    StepFailure::Fail
}

fn ensure_schema(schema: &mut Option<StepSchema>) -> &mut StepSchema {
    schema.get_or_insert(StepSchema {
        input: None,
        output: None,
    })
}

fn ensure_scope(scope: &mut Option<StepToolScope>) -> &mut StepToolScope {
    scope.get_or_insert_with(StepToolScope::default)
}

/// Try to parse `N. rest` from a line, returning `rest` if successful.
fn parse_numbered_item(line: &str) -> Option<&str> {
    let (prefix, item) = line.split_once(". ")?;
    if prefix.chars().all(|c| c.is_ascii_digit()) && !prefix.is_empty() {
        Some(item.trim())
    } else {
        None
    }
}

/// Extract `**title**` from the beginning of text, returning (title, rest).
pub fn extract_bold_title(text: &str) -> Option<(String, String)> {
    let (_, after_start) = text.split_once("**")?;
    let (title, rest) = after_start.split_once("**")?;
    let title = title.to_string();

    // Rest is everything after the closing ** and any separator (— or -)
    let rest = rest.trim();
    let rest = rest
        .strip_prefix("—")
        .or_else(|| rest.strip_prefix("–"))
        .or_else(|| rest.strip_prefix("-"))
        .unwrap_or(rest)
        .trim();

    Some((title, rest.to_string()))
}

fn render_step_failure(failure: &StepFailure) -> String {
    match failure {
        StepFailure::Fail => "fail".to_string(),
        StepFailure::Retry { max } => format!("retry: {max}"),
        StepFailure::Goto { step } => format!("goto: {step}"),
    }
}

fn render_step_bullets(step: &SopStep) -> Vec<String> {
    // Destructured without `..`: a field added to `SopStep`, or to the
    // routing, schema and scope types, does not compile until it is rendered
    // here or bound to `_` as one SOP.md does not carry. A field bound by name
    // but never rendered fails the unused-variable lint.
    let SopStep {
        // Written on the numbered line by `render_steps`.
        number: _,
        title: _,
        body: _,
        // Canvas coordinates live in SOP.toml `[[positions]]`.
        pos: _,
        suggested_tools,
        requires_confirmation,
        kind,
        schema,
        scope,
        routing,
        on_failure,
        mode,
        calls,
        agent,
        capability,
        capability_input,
        policy,
        gate_prompt,
        edit,
        decide,
        unless_decided,
    } = step;
    let StepRouting {
        when,
        next,
        terminal,
        depends_on,
        switch,
    } = routing;
    let mut bullets = Vec::new();

    if !suggested_tools.is_empty() {
        bullets.push(format!("tools: {}", suggested_tools.join(", ")));
    }
    if let Some(StepToolScope { allow, deny }) = scope {
        if let Some(allow) = allow {
            bullets.push(format!("allow-tools: {}", allow.join(", ")));
        }
        if !deny.is_empty() {
            bullets.push(format!("deny-tools: {}", deny.join(", ")));
        }
    }
    if *requires_confirmation {
        bullets.push("requires_confirmation: true".to_string());
    }
    if *kind != SopStepKind::Execute {
        bullets.push(format!("kind: {kind}"));
    }
    if let Some(id) = capability {
        bullets.push(format!("capability: {id}"));
    }
    if let Some(input) = capability_input {
        // Compact JSON, which `parse_value_fragment` reads back first.
        bullets.push(format!("with: {input}"));
    }
    if let Some(StepSchema { input, output }) = schema {
        if let Some(input) = input {
            bullets.push(format!("input: {input}"));
        }
        if let Some(output) = output {
            bullets.push(format!("output: {output}"));
        }
    }
    if let Some(when) = when {
        bullets.push(format!("when: {when}"));
    }
    if let Some(next) = next {
        bullets.push(format!("next: {next}"));
    }
    if *terminal {
        bullets.push("terminal: true".to_string());
    }
    if !depends_on.is_empty() {
        let csv = depends_on
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        bullets.push(format!("depends_on: {csv}"));
    }
    if !switch.is_empty() {
        let rendered = switch
            .iter()
            .map(|SwitchRule { name, when, goto }| {
                let when = when.as_deref().unwrap_or("");
                let goto = goto.map(|g| g.to_string()).unwrap_or_default();
                format!("{name}>{when}>{goto}")
            })
            .collect::<Vec<_>>()
            .join("; ");
        bullets.push(format!("switch: {rendered}"));
    }
    if !on_failure.is_fail() {
        bullets.push(format!("on_failure: {}", render_step_failure(on_failure)));
    }
    if let Some(mode) = mode {
        bullets.push(format!("mode: {mode}"));
    }
    if let Some(agent) = agent {
        bullets.push(format!("agent: {agent}"));
    }
    if let Some(policy) = policy {
        bullets.push(format!("policy: {policy}"));
    }
    if let Some(prompt) = gate_prompt {
        bullets.push(format!("prompt: {prompt}"));
    }
    if let Some(field) = edit {
        bullets.push(format!("edit: {field}"));
    }
    if let Some(question) = decide {
        bullets.push(format!("decide: {question}"));
    }
    if let Some(n) = unless_decided {
        bullets.push(format!("unless_decided: {n}"));
    }
    for call in calls {
        if let Ok(rendered) = serde_json::to_string(call) {
            bullets.push(format!("call: {rendered}"));
        }
    }

    bullets
}

/// Render steps back to `SOP.md` markdown, the inverse of `parse_steps`.
///
/// Every field `parse_steps` reads is written: the numbered line carries the
/// title and the body, and `render_step_bullets` writes one sub-bullet per
/// set field. A step `validate_sop_strict` accepts parses back to the same
/// step in the form SOP.md holds (`md_canonical_step`: the title exactly;
/// other values and body lines trimmed, blank body lines dropped, a blank
/// optional value unset). `validate_sop_strict` parses this output back and
/// refuses steps that do not (`sop_md_problems`). Canvas positions are not
/// written; they are stored in `SOP.toml`.
pub fn render_steps(steps: &[SopStep]) -> String {
    let mut out = String::from("## Steps\n\n");
    for step in steps {
        out.push_str(&render_step(step));
    }
    out
}

/// One step as `render_steps` writes it.
///
/// The usual form, the only one written before, puts the title in bold on
/// the numbered line with the first body line after it, then the other body
/// lines, then the bullets. A step that loads back from it is written that
/// way, byte for byte as before. Otherwise two other forms `parse_steps` has
/// always read are tried, so an older build still loads the file:
/// - the usual layout for the step as SOP.md holds it (`md_canonical_step`),
///   which lifts a first body line out from under leading blank lines and
///   drops surrounding line breaks from one-line values;
/// - the title unbolded on the numbered line and every body line on a line
///   of its own, which holds a title containing `**` or ending in `*`, which
///   the parser would end early in bold.
///
/// When no form loads back the usual form is returned, and strict
/// validation refuses the save.
fn render_step(step: &SopStep) -> String {
    let usual = render_step_bold(step);
    if md_block_differences(step, &usual).is_none() {
        return usual;
    }
    let held = md_canonical_step(step);
    [render_step_bold(&held), render_step_unbolded(&held)]
        .into_iter()
        .find(|block| md_block_differences(step, block).is_none())
        .unwrap_or(usual)
}

fn render_step_bold(step: &SopStep) -> String {
    let mut out = if step.body.is_empty() {
        format!("{}. **{}**\n", step.number, step.title)
    } else {
        format!("{}. **{}** - {}\n", step.number, step.title, step.body)
    };
    push_step_bullets(&mut out, step);
    out
}

fn render_step_unbolded(step: &SopStep) -> String {
    let mut out = format!("{}. {}\n", step.number, step.title);
    for line in md_body_lines(&step.body) {
        out.push_str(line);
        out.push('\n');
    }
    push_step_bullets(&mut out, step);
    out
}

fn push_step_bullets(out: &mut String, step: &SopStep) {
    for bullet in render_step_bullets(step) {
        out.push_str(&format!("   - {bullet}\n"));
    }
}

/// The body lines SOP.md keeps: each trimmed, blank ones dropped.
fn md_body_lines(body: &str) -> Vec<&str> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

/// A step as SOP.md can hold it, which is what `parse_steps` reads back from
/// a step SOP.md does hold. The title is kept exactly: it sits between bold
/// markers or alone on its line. Every other text value loses surrounding
/// whitespace, the body keeps no blank lines, blank list entries are
/// dropped, and a blank optional value, an empty tool scope and an empty
/// schema read back as unset. The runtime already treats each of those as
/// unset. The canvas position is stored in SOP.toml and is not carried.
fn md_canonical_step(step: &SopStep) -> SopStep {
    fn optional(value: &Option<String>) -> Option<String> {
        value
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    }
    fn list(values: &[String]) -> Vec<String> {
        values
            .iter()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
            .collect()
    }
    // Destructured without `..`, like `render_step_bullets`: a new field does
    // not compile until this says what SOP.md keeps of it.
    let SopStep {
        number,
        title,
        body,
        suggested_tools,
        requires_confirmation,
        kind,
        schema,
        scope,
        routing,
        on_failure,
        mode,
        calls,
        pos: _,
        agent,
        capability,
        capability_input,
        policy,
        gate_prompt,
        edit,
        decide,
        unless_decided,
    } = step;
    let StepRouting {
        when,
        next,
        terminal,
        depends_on,
        switch,
    } = routing;
    SopStep {
        number: *number,
        title: title.clone(),
        body: md_body_lines(body).join("\n"),
        suggested_tools: list(suggested_tools),
        requires_confirmation: *requires_confirmation,
        kind: *kind,
        schema: schema
            .clone()
            .filter(|StepSchema { input, output }| input.is_some() || output.is_some()),
        scope: scope
            .as_ref()
            .map(|StepToolScope { allow, deny }| StepToolScope {
                allow: allow.as_deref().map(list),
                deny: list(deny),
            })
            .filter(|scope| scope.allow.is_some() || !scope.deny.is_empty()),
        routing: StepRouting {
            when: optional(when),
            next: *next,
            terminal: *terminal,
            depends_on: depends_on.clone(),
            switch: switch
                .iter()
                .map(|SwitchRule { name, when, goto }| SwitchRule {
                    name: name.trim().to_string(),
                    when: optional(when),
                    goto: *goto,
                })
                .collect(),
        },
        on_failure: on_failure.clone(),
        mode: *mode,
        calls: calls.clone(),
        pos: None,
        agent: optional(agent),
        // The parser keeps an empty `capability:` value as `Some("")`.
        capability: capability.as_deref().map(|id| id.trim().to_string()),
        capability_input: capability_input.clone(),
        policy: optional(policy),
        gate_prompt: optional(gate_prompt),
        edit: optional(edit),
        decide: optional(decide),
        unless_decided: *unless_decided,
    }
}

/// The SOP.md keys whose values `loaded` does not hold as `saved` has them,
/// both taken in the form SOP.md holds (`md_canonical_step`). The step
/// number is positional in SOP.md and is compared by the callers that need
/// it; the canvas position is not carried.
fn md_field_differences(saved: &SopStep, loaded: &SopStep) -> Vec<&'static str> {
    let saved = md_canonical_step(saved);
    let loaded = md_canonical_step(loaded);
    // Destructured without `..`: a new field does not compile until it is
    // compared here.
    let SopStep {
        number: _,
        title,
        body,
        suggested_tools,
        requires_confirmation,
        kind,
        schema,
        scope,
        routing,
        on_failure,
        mode,
        calls,
        pos: _,
        agent,
        capability,
        capability_input,
        policy,
        gate_prompt,
        edit,
        decide,
        unless_decided,
    } = &saved;
    let StepRouting {
        when,
        next,
        terminal,
        depends_on,
        switch,
    } = routing;
    let allow = |scope: &Option<StepToolScope>| scope.as_ref().and_then(|s| s.allow.clone());
    let deny = |scope: &Option<StepToolScope>| scope.as_ref().map(|s| s.deny.clone());
    let input = |schema: &Option<StepSchema>| schema.as_ref().and_then(|s| s.input.clone());
    let output = |schema: &Option<StepSchema>| schema.as_ref().and_then(|s| s.output.clone());
    let back = &loaded.routing;
    [
        ("title", *title != loaded.title),
        ("body", *body != loaded.body),
        ("tools", *suggested_tools != loaded.suggested_tools),
        ("allow-tools", allow(scope) != allow(&loaded.scope)),
        ("deny-tools", deny(scope) != deny(&loaded.scope)),
        (
            "requires_confirmation",
            *requires_confirmation != loaded.requires_confirmation,
        ),
        ("kind", *kind != loaded.kind),
        ("capability", *capability != loaded.capability),
        ("with", *capability_input != loaded.capability_input),
        ("input", input(schema) != input(&loaded.schema)),
        ("output", output(schema) != output(&loaded.schema)),
        ("when", *when != back.when),
        ("next", *next != back.next),
        ("terminal", *terminal != back.terminal),
        ("depends_on", *depends_on != back.depends_on),
        ("switch", *switch != back.switch),
        ("on_failure", *on_failure != loaded.on_failure),
        ("mode", *mode != loaded.mode),
        ("agent", *agent != loaded.agent),
        ("policy", *policy != loaded.policy),
        ("prompt", *gate_prompt != loaded.gate_prompt),
        ("edit", *edit != loaded.edit),
        ("decide", *decide != loaded.decide),
        ("unless_decided", *unless_decided != loaded.unless_decided),
        ("call", *calls != loaded.calls),
    ]
    .into_iter()
    .filter_map(|(key, differs)| differs.then_some(key))
    .collect()
}

/// How `block`, one step as SOP.md text, loads back other than as `step`:
/// the SOP.md keys whose values differ from the first step it loads as, and
/// how many steps it loads as. `None` when it loads back as exactly `step`.
fn md_block_differences(step: &SopStep, block: &str) -> Option<(Vec<&'static str>, usize)> {
    let loaded = parse_steps(&format!("## Steps\n\n{block}"));
    let fields = loaded
        .first()
        .map(|first| md_field_differences(step, first))
        .unwrap_or_default();
    (loaded.len() != 1 || !fields.is_empty()).then_some((fields, loaded.len()))
}

/// What to change when `key` does not load back, for the keys SOP.md limits.
fn md_field_hint(key: &str) -> &'static str {
    match key {
        "title" => {
            " (SOP.md ends a bold title at the next `**`, so a title holding `**` or ending in \
             `*` is written unbolded, which needs no surrounding spaces, no second `**`, and no \
             body line SOP.md reads as structure)"
        }
        "body" => {
            " (after the first line, a body line cannot start with `## `, with a number and \
             `. `, or with `- ` and a step key such as `tools:`)"
        }
        "switch" => {
            " (a port name or condition cannot contain `>` or `;`, and a port needs a name)"
        }
        "tools" | "allow-tools" | "deny-tools" => " (a tool name cannot contain `,`)",
        "with" | "input" | "output" | "call" => " (the JSON value does not read back unchanged)",
        _ => "",
    }
}

fn md_field_problem(number: u32, key: &str) -> String {
    format!(
        "Step {number}: `{key}` would not load back from SOP.md as saved{}",
        md_field_hint(key)
    )
}

/// Whether `md` loads back as `steps`, step by step in the form SOP.md holds.
fn md_loads_back(steps: &[SopStep], md: &str) -> bool {
    let loaded = parse_steps(md);
    loaded.len() == steps.len()
        && steps
            .iter()
            .zip(&loaded)
            .all(|(step, back)| md_field_differences(step, back).is_empty())
}

/// The reload-and-compare check a strict save runs before it replaces any
/// file: render the steps as a save writes them, parse that as the loader
/// does, and refuse unless every step loads back as saved, field by field
/// in the form SOP.md holds. A refusal names the step and the SOP.md key,
/// never the value.
///
/// A line break in the title or in a one-line value keeps its own message,
/// which says what to change. Other steps are then named from the bold form
/// of the step as SOP.md holds it; a broken bold title also garbles the
/// body that shares its line, so only the title is named for it.
fn sop_md_problems(steps: &[SopStep]) -> Vec<String> {
    let line_breaks: Vec<Vec<String>> = steps.iter().map(single_line_value_problems).collect();
    let mut problems: Vec<String> = line_breaks.iter().flatten().cloned().collect();
    if md_loads_back(steps, &render_steps(steps)) {
        return problems;
    }
    for (step, breaks) in steps.iter().zip(&line_breaks) {
        if !breaks.is_empty() || md_block_differences(step, &render_step(step)).is_none() {
            continue;
        }
        let bold = render_step_bold(&md_canonical_step(step));
        let Some((mut fields, count)) = md_block_differences(step, &bold) else {
            continue;
        };
        if fields.contains(&"title") {
            fields.retain(|key| *key != "body");
        }
        if fields.is_empty() {
            problems.push(format!(
                "Step {}: would load back from SOP.md as {count} steps",
                step.number
            ));
        }
        problems.extend(
            fields
                .into_iter()
                .map(|key| md_field_problem(step.number, key)),
        );
    }
    if problems.is_empty() {
        problems.push("SOP.md would not load back as saved".to_string());
    }
    problems
}

/// Why `md`, SOP.md text produced other than by `render_steps`, would not
/// load back as `steps`. Steps are compared in order, the step number
/// included because SOP.md numbers steps by position, and the comparison
/// stops at the first step that differs, since every later step shifts
/// once one splits.
pub(crate) fn sop_md_load_problems(steps: &[SopStep], md: &str) -> Vec<String> {
    let loaded = parse_steps(md);
    for (step, back) in steps.iter().zip(&loaded) {
        let mut fields = md_field_differences(step, back);
        if step.number != back.number {
            fields.insert(0, "number");
        }
        if !fields.is_empty() {
            return fields
                .into_iter()
                .map(|key| md_field_problem(step.number, key))
                .collect();
        }
    }
    if loaded.len() != steps.len() {
        return vec![format!(
            "SOP.md would load back as {} steps, not {}",
            loaded.len(),
            steps.len()
        )];
    }
    Vec::new()
}

/// Line breaks in a value `render_steps` writes on one line of SOP.md: the
/// title, or the value of any `- key: value` bullet. The text after the break
/// would load back as body text, another bullet, or another step. A break
/// at either end of a bullet value is surrounding whitespace, which SOP.md
/// does not keep anyway, so only the value as SOP.md holds it is checked.
fn single_line_value_problems(step: &SopStep) -> Vec<String> {
    let mut problems = Vec::new();
    if step.title.contains('\n') {
        problems.push(format!(
            "Step {}: the title spans more than one line, but SOP.md stores it on one line",
            step.number
        ));
    }
    for bullet in render_step_bullets(&md_canonical_step(step)) {
        if bullet.contains('\n') {
            let key = bullet.split(':').next().unwrap_or_default();
            problems.push(format!(
                "Step {}: `{key}` spans more than one line, but SOP.md stores it on one line",
                step.number
            ));
        }
    }
    problems
}

/// Persist an SOP to `<sops_dir>/<name>/` as `SOP.toml` + `SOP.md`.
/// Normalizes step numbers first, then rejects the write entirely if
/// strict validation finds blocking problems; nothing touches disk on
/// failure.
pub fn save_sop(sops_dir: &Path, sop: &Sop) -> Result<()> {
    let _lock = lock_sops_dir(sops_dir)?;
    save_sop_unlocked(sops_dir, sop)
}

/// `save_sop`'s body without the root lock, for callers that already hold it.
fn save_sop_unlocked(sops_dir: &Path, sop: &Sop) -> Result<()> {
    let mut sop = sop.clone();
    normalize_step_numbers(&mut sop);
    let sop = &sop;
    let validation = validate_sop_strict(sop);
    if !validation.is_ok() {
        anyhow::bail!("SOP rejected: {}", validation.blocking.join("; "));
    }

    let sop_dir = resolve_sop_dir(sops_dir, &sop.name)?;
    std::fs::create_dir_all(&sop_dir)?;

    let manifest = SopManifest::from_sop(sop);
    let toml_content = toml::to_string_pretty(&manifest)?;
    // Each file is replaced atomically, so an unlocked reader never sees a
    // truncated or half-written file. The two files are still two writes:
    // see the reader contract in `docs/book/src/sop/how-it-works.md`.
    write_file_atomic(&sop_dir.join("SOP.toml"), &toml_content)?;
    write_file_atomic(&sop_dir.join("SOP.md"), &render_steps(&sop.steps))?;

    Ok(())
}

/// Save edits to a SOP that already exists, under the authoring lock.
///
/// An edit-save names the SOP it was loaded from. If that SOP has since been
/// renamed or deleted, writing it would silently resurrect a retired identity
/// alongside the renamed one. Creating a SOP is its own explicit operation
/// ([`create_sop_typed`]), so an edit-save whose target no longer exists is
/// refused as `NotFound`. The target is also resolved without following
/// symlinks and confirmed to sit inside the SOP root before anything is
/// written, so a planted link cannot redirect the save outside it.
pub fn save_existing_sop_typed(
    sops_dir: &Path,
    sop: &Sop,
) -> std::result::Result<(), SopAuthorError> {
    let _lock = lock_sops_dir(sops_dir).map_err(SopAuthorError::Io)?;
    resolve_existing_sop_dir(sops_dir, &sop.name)?;
    save_sop_unlocked(sops_dir, sop).map_err(classify_author_error)
}

// ── Validation ──────────────────────────────────────────────────

/// Validate a loaded SOP and return a list of warnings.
pub fn validate_sop(sop: &Sop) -> Vec<String> {
    let mut warnings = Vec::new();

    if sop.name.is_empty() {
        warnings.push("SOP name is empty".into());
    }
    if sop.description.is_empty() {
        warnings.push("SOP description is empty".into());
    }
    if sop.triggers.is_empty() {
        warnings.push("SOP has no triggers defined".into());
    }
    if sop.steps.is_empty() {
        warnings.push("SOP has no steps (missing or empty SOP.md)".into());
    }

    // Check step numbering continuity
    for (i, step) in sop.steps.iter().enumerate() {
        let expected = u32::try_from(i).unwrap_or(u32::MAX).saturating_add(1);
        if step.number != expected {
            warnings.push(format!(
                "Step numbering gap: expected {expected}, got {}",
                step.number
            ));
        }
        if step.title.is_empty() {
            warnings.push(format!("Step {} has an empty title", step.number));
        }
        // The Markdown parser keeps unrecognized bullets in the step body.
        // Match the lowercase spelling of its config keys so labels like
        // "Note:" are left as prose.
        let mut fence = None;
        for line in step.body.lines().map(str::trim) {
            if let Some((marker, len)) = fence {
                if line.len() >= len && line.trim_start_matches(marker).is_empty() {
                    fence = None;
                }
                continue;
            }
            if let Some(marker @ ('`' | '~')) = line.chars().next() {
                let rest = line.trim_start_matches(marker);
                let len = line.len() - rest.len();
                if len >= 3 && (marker != '`' || !rest.contains('`')) {
                    fence = Some((marker, len));
                }
                continue;
            }
            let Some(bullet) = line.strip_prefix("- ").map(str::trim) else {
                continue;
            };
            if let Some((key, _)) = bullet.split_once(':')
                && key.starts_with(|c: char| c.is_ascii_lowercase())
                && key.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
                && parse_step_bullet(bullet).is_none()
            {
                warnings.push(crate::i18n::get_required_cli_string_with_args(
                    "cli-sop-unknown-step-bullet",
                    &[("step", &step.number.to_string()), ("key", key)],
                ));
            }
        }
    }

    warnings
}

/// Validate planned-call binding references across the SOP. Blocking:
/// malformed binding syntax, `steps.N` naming an unknown step, a step
/// referencing itself or a later step, and `calls.K` at or past the
/// referencing call's own index. Warning: a `steps.N` reference to a step
/// that declares no output schema and no planned calls (nothing known to
/// bind against).
fn validate_planned_call_bindings(
    sop: &Sop,
    blocking: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let known: std::collections::HashMap<u32, &SopStep> =
        sop.steps.iter().map(|s| (s.number, s)).collect();
    for step in &sop.steps {
        for (call_idx, call) in step.calls.iter().enumerate() {
            let label = format!("Step {} call {call_idx} ({})", step.number, call.tool);
            for extracted in binding::extract_bindings(&call.args) {
                match extracted {
                    binding::ExtractedBinding::Malformed { raw, reason } => {
                        blocking.push(format!("{label}: malformed binding '{raw}': {reason}"));
                    }
                    binding::ExtractedBinding::Valid(bref) => match bref.scope {
                        binding::BindingScope::Step(n) => match known.get(&n) {
                            None => blocking.push(format!(
                                "{label}: binding '{}' references unknown step {n}",
                                bref.raw
                            )),
                            Some(_) if n >= step.number => blocking.push(format!(
                                "{label}: binding '{}' references step {n}, which does not run before step {}",
                                bref.raw, step.number
                            )),
                            Some(target)
                                if target.calls.is_empty()
                                    && target
                                        .schema
                                        .as_ref()
                                        .is_none_or(|s| s.output.is_none()) =>
                            {
                                warnings.push(format!(
                                    "{label}: binding '{}' targets step {n}, which declares no output schema or planned calls",
                                    bref.raw
                                ));
                            }
                            Some(_) => {}
                        },
                        binding::BindingScope::Call(k) => {
                            if k as usize >= call_idx {
                                blocking.push(format!(
                                    "{label}: binding '{}' references call {k}, which does not run before call {call_idx}",
                                    bref.raw
                                ));
                            }
                        }
                    },
                }
            }
        }
    }
}

/// `execute` step numbers that resolve no owning agent, from the step's own
/// `agent` or the procedure's.
///
/// One source for both the authoring gate and the run surfaces that start a
/// procedure with no ambient agent turn, so a start can never be permitted on a
/// rule the executing driver does not share. `checkpoint` and `capability` steps
/// are exempt — they park for approval and run through the deterministic
/// capability registry respectively, neither of which assumes an agent.
#[must_use]
pub fn unowned_execute_steps(sop: &Sop) -> Vec<u32> {
    let has_owner = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|alias| !alias.trim().is_empty())
    };
    if has_owner(&sop.agent) {
        return Vec::new();
    }
    sop.steps
        .iter()
        .filter(|step| step.kind == SopStepKind::Execute && !has_owner(&step.agent))
        .map(|step| step.number)
        .collect()
}

/// The refusal a headless start surface returns for a procedure whose `execute`
/// steps resolve no owner. `None` when every step has one.
///
/// Phrased for the operator who pressed the button rather than for the author,
/// but drawn from [`unowned_execute_steps`] — the same rule the authoring gate
/// and the headless driver apply.
#[must_use]
pub fn headless_ownership_refusal(sop: &Sop) -> Option<String> {
    let steps = unowned_execute_steps(sop);
    if steps.is_empty() {
        return None;
    }
    let numbers = steps
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "SOP '{}' cannot be started here: step(s) [{numbers}] resolve no owning agent, and a run \
         started outside an agent turn has none to inherit. Set `agent` on the SOP or on the \
         step, or start the procedure from an agent with `sop_execute`.",
        sop.name
    ))
}

/// Every `execute` step reachable by a headless trigger must resolve an owning
/// agent.
///
/// Blocking rather than advisory: a headless trigger has no ambient agent turn
/// to borrow an identity from, so the headless driver refuses an unowned step
/// outright. Saving such a SOP produces a procedure that fires on schedule and
/// then fails every run at dispatch.
///
/// `manual` is the one trigger that can start from either side, so it warns
/// instead of blocking: through `sop_execute` the calling agent owns the run and
/// no declared owner is needed, but the dashboard's run endpoint emits the same
/// Manual event from outside any agent turn and hands the run to the headless
/// driver. That endpoint refuses an unowned procedure at start
/// ([`headless_ownership_refusal`]); blocking the save instead would force an
/// owner on every ordinary agent-driven procedure.
fn validate_headless_ownership(sop: &Sop, blocking: &mut Vec<String>, warnings: &mut Vec<String>) {
    let unowned = unowned_execute_steps(sop);
    if unowned.is_empty() {
        return;
    }
    let mut sources: Vec<String> = sop
        .triggers
        .iter()
        .filter(|trigger| trigger.is_headless())
        .map(|trigger| trigger.source().to_string())
        .collect();
    sources.sort();
    sources.dedup();

    if sources.is_empty() {
        if sop
            .triggers
            .iter()
            .any(|trigger| matches!(trigger, SopTrigger::Manual))
        {
            warnings.push(format!(
                "Step(s) [{}]: no owning agent. `sop_execute` runs these under the calling agent, \
                 but a dashboard-started run has no agent turn to inherit from and will be \
                 refused. Set `agent` on the SOP or on the step to make it startable from the \
                 dashboard.",
                unowned
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        return;
    }

    for step in unowned {
        blocking.push(format!(
            "Step {step}: no owning agent for headless trigger(s) [{}]. Set `agent` on the SOP or \
             on the step; a headless run has no agent turn to inherit one from.",
            sources.join(", ")
        ));
    }
}

/// Result of `validate_sop_strict`: `blocking` problems reject a save,
/// `warnings` surface in editors but do not block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SopValidation {
    pub blocking: Vec<String>,
    pub warnings: Vec<String>,
}

impl SopValidation {
    pub fn is_ok(&self) -> bool {
        self.blocking.is_empty()
    }
}

/// Authoring-gate validation: empty name, empty step titles, and duplicate
/// step numbers block, as do graph projection errors (dangling `next` /
/// `depends_on` / switch / goto targets, unsatisfiable required inputs),
/// capability steps the loader would reject, and steps that would not load
/// back from SOP.md as saved (`sop_md_problems`).
/// Graph warnings and the legacy `validate_sop` findings are advisory.
pub fn validate_sop_strict(sop: &Sop) -> SopValidation {
    let mut blocking = Vec::new();

    if sop.name.trim().is_empty() {
        blocking.push("SOP name is empty".into());
    }

    let mut seen = std::collections::HashSet::new();
    for step in &sop.steps {
        if step.title.trim().is_empty() {
            blocking.push(format!("Step {} has an empty title", step.number));
        }
        if !seen.insert(step.number) {
            blocking.push(format!("Duplicate step number {}", step.number));
        }
    }

    // The loader rejects an invalid `[decision]` table, so saving one would
    // make the SOP disappear on the next reload.
    if let Some(spec) = &sop.decision
        && let Err(e) = spec.validate(
            &sop.name,
            sop.deterministic,
            !decision::part_steps(sop).is_empty(),
        )
    {
        blocking.push(e.to_string());
    }
    if let Err(e) = decision::validate_parts(sop) {
        blocking.push(e.to_string());
    }
    // The loader also rejects a capability step it cannot run (unknown id,
    // missing id, invalid authored input); since a save writes capability
    // steps to SOP.md, saving one would make the SOP disappear on reload.
    if let Err(e) = capability::SopCapabilityRegistry::with_builtins().validate_sop(sop) {
        blocking.push(format!("{e:#}"));
    }
    // A save writes each step to SOP.md, which the loader reads in preference
    // to SOP.toml. Steps that would load back as anything else are refused
    // rather than silently rewritten into different steps or settings.
    blocking.extend(sop_md_problems(&sop.steps));

    let mut warnings = Vec::new();
    validate_headless_ownership(sop, &mut blocking, &mut warnings);
    validate_planned_call_bindings(sop, &mut blocking, &mut warnings);

    let graph = SopGraph::from_sop(sop);
    for diag in &graph.diagnostics {
        match diag.severity {
            GraphSeverity::Error => {
                blocking.push(format!("Step {}: {}", diag.step, diag.message));
            }
            GraphSeverity::Warning => {
                warnings.push(format!("Step {}: {}", diag.step, diag.message));
            }
        }
    }

    warnings.extend(validate_sop(sop));

    SopValidation { blocking, warnings }
}

#[cfg(test)]
mod tests {
    /// `sops/runs` returns summaries by design; the detail lookup is what a UI
    /// drills into for a selected run. Covers the live branch, the retained
    /// terminal branch (`advance_step` completes the single step in-process,
    /// no provider involved — `SopEngine::get_run` owns both lookups), and
    /// the unknown-id refusal.
    #[test]
    fn run_detail_finds_an_active_run_and_rejects_unknown_ids() {
        use crate::sop::types::{
            Sop, SopAdmissionPolicy, SopEvent, SopExecutionMode, SopPriority, SopRunAction,
            SopStep, SopStepKind, SopTriggerSource,
        };
        let mut engine = SopEngine::new(crate::sop::SopConfig::default());
        engine.set_sops_for_test(vec![Sop {
            name: "detail-test".into(),
            description: "run detail lookup regression".into(),
            version: "0.1.0".into(),
            execution_mode: SopExecutionMode::Auto,
            priority: SopPriority::Normal,
            triggers: vec![],
            steps: vec![SopStep {
                number: 1,
                title: "Step one".into(),
                body: "Do step one".into(),
                suggested_tools: vec![],
                requires_confirmation: false,
                kind: SopStepKind::default(),
                schema: None,
                ..SopStep::default()
            }],
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: false,
            admission_policy: SopAdmissionPolicy::Parallel,
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        }]);
        let action = engine
            .start_run(
                "detail-test",
                SopEvent {
                    source: SopTriggerSource::Manual,
                    topic: None,
                    payload: None,
                    timestamp: "2026-01-01T00:00:00Z".into(),
                },
            )
            .expect("run starts");
        let SopRunAction::ExecuteStep { run_id, .. } = action else {
            panic!("an auto SOP with one step starts at ExecuteStep, got {action:?}");
        };
        let engine = std::sync::Arc::new(std::sync::Mutex::new(engine));

        let (run, active) = run_detail_for(&engine, &run_id).expect("active run is found");
        assert_eq!(run.run_id, run_id);
        assert_eq!(run.sop_name, "detail-test");
        assert_eq!(run.current_step, 1);
        assert!(active, "a running run is reported live");

        engine
            .lock()
            .unwrap()
            .advance_step(
                &run_id,
                crate::sop::types::SopStepResult {
                    step_number: 1,
                    status: crate::sop::types::SopStepStatus::Completed,
                    output: "ok".into(),
                    started_at: "2026-01-01T00:00:01Z".into(),
                    completed_at: Some("2026-01-01T00:00:02Z".into()),
                    effective_agent: None,
                    tool_calls: Vec::new(),
                },
            )
            .expect("the single step completes the run in-process");

        let (run, active) = run_detail_for(&engine, &run_id)
            .expect("the retained terminal run resolves through the same lookup");
        assert_eq!(run.status, crate::sop::types::SopRunStatus::Completed);
        assert!(!active, "a retained terminal run is not live");

        let err =
            run_detail_for(&engine, "run-does-not-exist").expect_err("unknown id must not resolve");
        assert!(err.to_string().contains("not found"), "{err}");
    }

    use serde_json::json;

    use super::*;

    #[test]
    fn resolve_sops_dir_joins_relative_config_value_to_install_root() {
        // The documented `shared/sops` must resolve to `<install>/shared/sops`,
        // not double the `shared` segment. Regression guard for a config that
        // carries `sops_dir = "shared/sops"`.
        let install_root = Path::new("/test/install");
        let resolved = resolve_sops_dir(install_root, Some("shared/sops"));
        assert_eq!(resolved, install_root.join("shared").join("sops"));
    }

    #[test]
    fn resolve_sops_dir_joins_bare_relative_value_under_install_root() {
        let install_root = Path::new("/test/install");
        let resolved = resolve_sops_dir(install_root, Some("custom-sops"));
        assert_eq!(resolved, install_root.join("custom-sops"));
    }

    #[test]
    fn resolve_sops_dir_keeps_absolute_config_value_as_is() {
        let install_root = Path::new("/test/install");
        let resolved = resolve_sops_dir(install_root, Some("/srv/shared/sops"));
        assert_eq!(resolved, Path::new("/srv/shared/sops"));
    }

    #[test]
    fn resolve_sops_dir_falls_back_to_shared_sops_when_unset() {
        let install_root = Path::new("/test/install");
        let canonical = install_root.join("shared").join("sops");
        assert_eq!(resolve_sops_dir(install_root, None), canonical);
        assert_eq!(resolve_sops_dir(install_root, Some("")), canonical);
        // Whitespace-only is the disabled sentinel `runtime_enabled()` also
        // rejects; the scan root must fall back, not join a garbage segment.
        assert_eq!(resolve_sops_dir(install_root, Some("   ")), canonical);
    }

    fn write_definition(sops_dir: &Path, name: &str, toml: &str) {
        let dir = sops_dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SOP.toml"), toml).unwrap();
        std::fs::write(dir.join("SOP.md"), "## Steps\n\n1. **Do it** - do it.\n").unwrap();
    }

    const VALID_SOP_TOML: &str = "[sop]\nname = \"demo\"\ndescription = \"d\"\n";

    fn config_with_sops_dir(sops_dir: Option<&str>) -> SopConfig {
        SopConfig {
            sops_dir: sops_dir.map(str::to_string),
            ..SopConfig::default()
        }
    }

    #[test]
    fn disabled_sop_definitions_reports_default_dir_for_every_disabled_form() {
        for disabled in [None, Some(""), Some("   ")] {
            let root = tempfile::tempdir().unwrap();
            let sops = root.path().join("shared").join("sops");
            write_definition(&sops, "demo", VALID_SOP_TOML);
            write_definition(&sops, "other", VALID_SOP_TOML);
            let config = config_with_sops_dir(disabled);
            assert!(!config.runtime_enabled(), "{disabled:?} must be disabled");

            let found = disabled_sop_definitions(&config, root.path());

            assert_eq!(found, Some((sops, 2)), "{disabled:?}");
        }
    }

    #[test]
    fn disabled_sop_definitions_is_quiet_when_the_runtime_is_enabled() {
        let root = tempfile::tempdir().unwrap();
        write_definition(
            &root.path().join("shared").join("sops"),
            "demo",
            VALID_SOP_TOML,
        );
        let config = config_with_sops_dir(Some("shared/sops"));
        assert!(config.runtime_enabled());

        assert_eq!(disabled_sop_definitions(&config, root.path()), None);
    }

    #[test]
    fn disabled_sop_definitions_is_quiet_for_absent_and_empty_dirs_and_creates_nothing() {
        let root = tempfile::tempdir().unwrap();
        let sops = root.path().join("shared").join("sops");
        let config = config_with_sops_dir(None);

        assert_eq!(disabled_sop_definitions(&config, root.path()), None);
        assert!(!sops.exists(), "the check must not create the directory");
        assert!(!root.path().join("shared").exists());

        std::fs::create_dir_all(&sops).unwrap();
        assert_eq!(disabled_sop_definitions(&config, root.path()), None);
    }

    #[test]
    fn disabled_sop_definitions_ignores_entries_that_are_not_definitions() {
        let root = tempfile::tempdir().unwrap();
        let sops = root.path().join("shared").join("sops");
        std::fs::create_dir_all(sops.join("no-manifest")).unwrap();
        std::fs::write(sops.join("no-manifest").join("SOP.md"), "## Steps\n").unwrap();
        std::fs::write(sops.join("SOP.toml"), VALID_SOP_TOML).unwrap();
        std::fs::write(sops.join("notes.md"), "not a SOP").unwrap();
        std::fs::write(sops.join(AUTHORING_LOCK_FILE), "").unwrap();

        assert_eq!(
            disabled_sop_definitions(&config_with_sops_dir(None), root.path()),
            None
        );
    }

    #[test]
    fn disabled_sop_definitions_counts_a_malformed_manifest_as_present() {
        let root = tempfile::tempdir().unwrap();
        let sops = root.path().join("shared").join("sops");
        write_definition(&sops, "broken", "this is not toml [");

        assert_eq!(
            disabled_sop_definitions(&config_with_sops_dir(None), root.path()),
            Some((sops, 1))
        );
    }

    #[test]
    fn disabled_sop_definitions_counts_what_the_loader_loads() {
        let root = tempfile::tempdir().unwrap();
        let sops = root.path().join("shared").join("sops");
        write_definition(&sops, "demo", VALID_SOP_TOML);

        let loaded = load_sops(root.path(), None, SopExecutionMode::Supervised);

        assert_eq!(loaded.len(), 1, "fixture must be a loadable SOP");
        assert_eq!(
            disabled_sop_definitions(&config_with_sops_dir(None), root.path()),
            Some((sops, loaded.len()))
        );
    }

    #[test]
    fn warn_if_sop_definitions_disabled_logs_one_system_notice_only_when_disabled() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut rx = zeroclaw_log::subscribe_or_install();
        while rx.try_recv().is_ok() {}

        let disabled_root = tempfile::tempdir().unwrap();
        let disabled_dir = disabled_root.path().join("shared").join("sops");
        write_definition(&disabled_dir, "demo", VALID_SOP_TOML);
        write_definition(&disabled_dir, "other", VALID_SOP_TOML);
        let enabled_root = tempfile::tempdir().unwrap();
        write_definition(
            &enabled_root.path().join("shared").join("sops"),
            "demo",
            VALID_SOP_TOML,
        );
        let empty_root = tempfile::tempdir().unwrap();

        warn_if_sop_definitions_disabled(&config_with_sops_dir(None), disabled_root.path());
        warn_if_sop_definitions_disabled(
            &config_with_sops_dir(Some("shared/sops")),
            enabled_root.path(),
        );
        warn_if_sop_definitions_disabled(&config_with_sops_dir(None), empty_root.path());

        // `record_event` forwards to the hook synchronously, so every event this
        // test caused is already queued; events from other tests are skipped by
        // matching on this test's temp roots.
        let roots = [disabled_root.path(), enabled_root.path(), empty_root.path()];
        let mut ours = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(value) => {
                    let Ok(event) = serde_json::from_value::<zeroclaw_log::LogEvent>(value) else {
                        continue;
                    };
                    let from_this_test = event
                        .attributes
                        .get("sops_dir")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|dir| {
                            roots.iter().any(|root| Path::new(dir).starts_with(root))
                        });
                    if from_this_test {
                        ours.push(event);
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        zeroclaw_log::clear_broadcast_hook();

        assert_eq!(
            ours.len(),
            1,
            "only the disabled-with-definitions case may log: {ours:#?}"
        );
        let event = &ours[0];
        assert_eq!(event.severity_text, "WARN");
        assert_eq!(event.event.category, "system");
        assert_eq!(
            event
                .attributes
                .get("sops_dir")
                .and_then(serde_json::Value::as_str),
            Some(disabled_dir.display().to_string().as_str())
        );
        assert_eq!(
            event
                .attributes
                .get("definitions")
                .and_then(serde_json::Value::as_u64),
            Some(2)
        );
        let message = event.message.as_deref().unwrap_or_default();
        assert!(
            message.contains("sop.sops_dir") && message.contains("shared/sops"),
            "the notice must name the setting and the value: {message}"
        );
    }

    // Boundary regression: for the documented `sops_dir = "shared/sops"`, the
    // authoring write path (`create_sop_typed`, used by web/RPC), the runtime/CLI
    // load path (`load_sops`), and the delete path (`delete_sop_typed`) must all
    // resolve against the install root and converge on `<install>/shared/sops`.
    // This is the documented shared-workspace configuration; before the
    // install-root base it doubled to `<install>/shared/shared/sops` and authored
    // SOPs were invisible to loading.
    #[test]
    fn shared_sops_config_converges_across_author_load_and_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let install_root = tmp.path();
        let config_dir = Some("shared/sops");
        let canonical = install_root.join("shared").join("sops");

        // The authoring surface resolves the write directory the same way the
        // loader does — one resolver, one root.
        let author_dir = resolve_sops_dir(install_root, config_dir);
        assert_eq!(
            author_dir, canonical,
            "author path must target <install>/shared/sops"
        );

        // Author a SOP (web/RPC `handle_sop_create` -> `create_sop_typed`).
        let sop = authoring_sop(vec![titled_step(1, "Do the thing")]);
        create_sop_typed(&author_dir, &sop).expect("author create should succeed");
        assert!(
            canonical.join("authoring").join("SOP.toml").exists(),
            "authored SOP.toml must land under <install>/shared/sops"
        );
        assert!(
            !install_root
                .join("shared")
                .join("shared")
                .join("sops")
                .exists(),
            "resolution must not double the shared segment"
        );

        // The runtime/CLI loader sees the authored SOP through the same base.
        let loaded = load_sops(install_root, config_dir, SopExecutionMode::Supervised);
        assert_eq!(loaded.len(), 1, "loader must see exactly the authored SOP");
        assert_eq!(loaded[0].name, "authoring");

        // Delete resolves to the same directory and removes it.
        delete_sop_typed(&author_dir, "authoring").expect("delete should succeed");
        assert!(
            !canonical.join("authoring").exists(),
            "delete must remove the SOP from <install>/shared/sops"
        );
        assert!(
            load_sops(install_root, config_dir, SopExecutionMode::Supervised).is_empty(),
            "loader must see the SOP gone after delete"
        );
    }

    #[test]
    fn absolute_sops_dir_converges_across_author_and_load() {
        let tmp = tempfile::tempdir().unwrap();
        let install_root = tmp.path().join("install");
        let abs_sops = tmp.path().join("elsewhere").join("sops");
        std::fs::create_dir_all(&install_root).unwrap();
        let config_dir = Some(abs_sops.to_string_lossy());
        let config_dir = config_dir.as_deref();

        // An absolute value ignores the install root entirely.
        assert_eq!(resolve_sops_dir(&install_root, config_dir), abs_sops);

        let sop = authoring_sop(vec![titled_step(1, "Do the thing")]);
        create_sop_typed(&abs_sops, &sop).expect("author create should succeed");
        let loaded = load_sops(&install_root, config_dir, SopExecutionMode::Supervised);
        assert_eq!(loaded.len(), 1, "absolute-path SOP must load");
        assert_eq!(loaded[0].name, "authoring");
    }

    fn authoring_sop(steps: Vec<SopStep>) -> Sop {
        Sop {
            name: "authoring".into(),
            description: "test".into(),
            version: "0.1.0".into(),
            priority: SopPriority::Normal,
            execution_mode: SopExecutionMode::Auto,
            triggers: vec![SopTrigger::Manual],
            steps,
            cooldown_secs: 0,
            max_concurrent: 1,
            location: None,
            deterministic: false,
            admission_policy: Default::default(),
            max_pending_approvals: 0,
            agent: None,
            decision: None,
        }
    }

    fn titled_step(number: u32, title: &str) -> SopStep {
        SopStep {
            number,
            title: title.to_string(),
            ..SopStep::default()
        }
    }

    #[test]
    fn normalize_step_numbers_remaps_all_references() {
        let mut s3 = titled_step(30, "c");
        s3.routing.next = Some(10);
        s3.routing.depends_on = vec![20, 99];
        s3.routing.switch = vec![SwitchRule {
            name: "port".into(),
            when: None,
            goto: Some(20),
        }];
        s3.on_failure = StepFailure::Goto { step: 10 };
        let mut sop = authoring_sop(vec![titled_step(10, "a"), titled_step(20, "b"), s3]);

        normalize_step_numbers(&mut sop);

        let numbers: Vec<u32> = sop.steps.iter().map(|s| s.number).collect();
        assert_eq!(numbers, vec![1, 2, 3]);
        assert_eq!(sop.steps[2].routing.next, Some(1));
        assert_eq!(
            sop.steps[2].routing.depends_on,
            vec![2],
            "dangling ref 99 dropped"
        );
        assert_eq!(sop.steps[2].routing.switch[0].goto, Some(2));
        assert_eq!(sop.steps[2].on_failure, StepFailure::Goto { step: 1 });
    }

    #[test]
    fn normalize_step_numbers_refuses_duplicate_numbers() {
        let mut sop = authoring_sop(vec![titled_step(1, "a"), titled_step(1, "b")]);
        let before = sop.steps.clone();
        normalize_step_numbers(&mut sop);
        assert_eq!(
            sop.steps, before,
            "ambiguous numbering must not be remapped"
        );
    }

    #[test]
    fn normalize_dangling_failure_goto_falls_back_to_fail() {
        let mut s1 = titled_step(1, "a");
        s1.on_failure = StepFailure::Goto { step: 99 };
        let mut sop = authoring_sop(vec![s1]);
        normalize_step_numbers(&mut sop);
        assert_eq!(sop.steps[0].on_failure, StepFailure::Fail);
    }

    #[test]
    fn render_parse_roundtrip_preserves_full_step_contract() {
        let mut step = titled_step(1, "Collect");
        step.body = "Gather context.".into();
        step.suggested_tools = vec!["read_file".into(), "shell".into()];
        step.requires_confirmation = true;
        step.kind = SopStepKind::Checkpoint;
        step.schema = Some(StepSchema {
            input: Some(json!({"type": "object", "required": ["ticket"]})),
            output: Some(json!({"type": "boolean"})),
        });
        step.scope = Some(crate::sop::scope::StepToolScope {
            allow: Some(vec!["fs".into()]),
            deny: vec!["shell".into()],
        });
        step.routing = StepRouting {
            when: Some("$.steps.1.ok == true".into()),
            next: Some(2),
            terminal: false,
            depends_on: vec![2],
            switch: vec![
                SwitchRule {
                    name: "pr".into(),
                    when: Some("$.event".into()),
                    goto: Some(2),
                },
                SwitchRule {
                    name: "catch_all".into(),
                    when: None,
                    goto: None,
                },
            ],
        };
        step.on_failure = StepFailure::Retry { max: 2 };
        step.mode = Some(SopExecutionMode::Auto);

        let mut terminal = titled_step(2, "Done");
        terminal.routing.terminal = true;

        let rendered = render_steps(&[step.clone(), terminal.clone()]);
        let parsed = parse_steps(&rendered);

        assert_eq!(parsed, vec![step, terminal]);
    }

    #[test]
    fn save_sop_rejects_blocking_validation_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "")]);
        let err = save_sop(dir.path(), &sop).unwrap_err();
        assert!(err.to_string().contains("SOP rejected"));
        assert!(!dir.path().join("authoring").exists());
    }

    #[test]
    fn save_then_load_roundtrips_via_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut s1 = titled_step(1, "First");
        s1.body = "Do the thing.".into();
        s1.routing.next = Some(2);
        let sop = authoring_sop(vec![s1, titled_step(2, "Second")]);

        save_sop(dir.path(), &sop).unwrap();

        let loaded =
            load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
        assert_eq!(loaded.name, sop.name);
        assert_eq!(loaded.execution_mode, SopExecutionMode::Auto);
        assert_eq!(loaded.triggers, sop.triggers);
        assert_eq!(loaded.steps, sop.steps);

        delete_sop(dir.path(), "authoring").unwrap();
        assert!(load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).is_err());
    }

    #[test]
    fn step_pos_roundtrips_via_toml_and_stays_out_of_markdown() {
        let dir = tempfile::tempdir().unwrap();
        let mut s1 = titled_step(1, "First");
        s1.body = "Do the thing.".into();
        s1.pos = Some(types::StepPos { x: 320.5, y: -48.0 });
        let sop = authoring_sop(vec![s1, titled_step(2, "Second")]);

        save_sop(dir.path(), &sop).unwrap();

        let toml = std::fs::read_to_string(dir.path().join("authoring/SOP.toml")).unwrap();
        assert!(
            toml.contains("[[positions]]"),
            "positions block in TOML: {toml}"
        );
        let md = std::fs::read_to_string(dir.path().join("authoring/SOP.md")).unwrap();
        assert!(
            !md.contains("320.5"),
            "coordinate must not leak into SOP.md: {md}"
        );

        let loaded =
            load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
        assert_eq!(
            loaded.steps[0].pos,
            Some(types::StepPos { x: 320.5, y: -48.0 })
        );
        assert_eq!(loaded.steps[1].pos, None);
    }

    #[test]
    fn sop_name_path_traversal_is_rejected_across_all_helpers() {
        let dir = tempfile::tempdir().unwrap();
        let hostile = [
            "../escape",
            "..",
            ".",
            "/etc/shadow",
            "a/b",
            "a\\b",
            "../../etc/cron.d/evil",
            "",
        ];
        for name in hostile {
            assert!(
                load_sop_by_name(dir.path(), name, SopExecutionMode::Supervised).is_err(),
                "load must reject {name:?}"
            );
            assert!(
                delete_sop(dir.path(), name).is_err(),
                "delete must reject {name:?}"
            );
            let mut sop = authoring_sop(vec![titled_step(1, "First")]);
            sop.name = name.into();
            assert!(
                save_sop(dir.path(), &sop).is_err(),
                "save must reject {name:?}"
            );
            assert!(
                create_sop(dir.path(), &sop).is_err(),
                "create must reject {name:?}"
            );
        }
        let escape = dir.path().parent().unwrap().join("escape");
        assert!(!escape.exists(), "no write may land outside the SOP root");
    }

    /// Every SOP directory under `sops_dir` must be internally consistent: its
    /// manifest identity matches its directory name, and the steps recorded in
    /// `SOP.toml` match the ones in `SOP.md`. A directory whose identity
    /// disagrees with its manifest, or a pair of files from two different
    /// revisions, is precisely the damage unsynchronized authoring causes.
    /// Returns the SOP names found, sorted.
    fn assert_root_consistent(sops_dir: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(sops_dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let dir_name = entry.file_name().to_string_lossy().into_owned();
            let raw = std::fs::read_to_string(path.join("SOP.toml"))
                .unwrap_or_else(|e| panic!("{dir_name}: manifest unreadable: {e}"));
            let manifest: types::SopManifest = toml::from_str(&raw)
                .unwrap_or_else(|e| panic!("{dir_name}: manifest unparsable: {e}"));
            assert_eq!(
                manifest.sop.name, dir_name,
                "directory name and manifest identity must agree"
            );
            if !manifest.steps.is_empty() {
                let md = std::fs::read_to_string(path.join("SOP.md"))
                    .unwrap_or_else(|e| panic!("{dir_name}: SOP.md unreadable: {e}"));
                let md_titles: Vec<String> =
                    parse_steps(&md).into_iter().map(|s| s.title).collect();
                let manifest_titles: Vec<String> =
                    manifest.steps.iter().map(|s| s.title.clone()).collect();
                assert_eq!(
                    md_titles, manifest_titles,
                    "{dir_name}: SOP.toml and SOP.md are from different revisions"
                );
            }
            names.push(dir_name);
        }
        names.sort();
        names
    }

    fn named_sop(name: &str, step_title: &str) -> Sop {
        let mut sop = authoring_sop(vec![titled_step(1, step_title)]);
        sop.name = name.to_string();
        sop
    }

    #[cfg(unix)]
    #[test]
    fn sync_dir_flushes_a_real_directory_and_reports_a_missing_one() {
        // The rename's durability rests on this, so a silent no-op would be
        // worse than a failure: it would leave the docs claiming a guarantee
        // nothing delivers.
        let dir = tempfile::tempdir().unwrap();
        sync_dir(dir.path()).expect("an existing directory must synchronize");

        let missing = dir.path().join("not-here");
        let err = sync_dir(&missing).expect_err("a missing directory must not report success");
        assert!(err.to_string().contains("synchronizing directory"), "{err}");
    }

    #[test]
    fn write_file_atomic_survives_a_read_only_parent_by_failing_not_lying() {
        // `write_file_atomic` now flushes the parent after persisting. The
        // staging file lands in the same directory, so a directory that cannot
        // be written fails before anything is replaced.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested").join("SOP.toml");
        let err = write_file_atomic(&target, "x = 1\n")
            .expect_err("writing into a directory that does not exist must fail");
        assert!(!target.exists(), "{err}");
    }

    /// A flush failure after the new manifest is already published must not
    /// abort the rename. Returning early left the SOP under its old directory
    /// with a manifest naming the new one, and the rollback never ran because
    /// it only covers a failed move. The rename completes instead, so the
    /// directory and the manifest agree.
    #[test]
    fn rename_completes_when_the_manifest_flush_fails_after_publishing() {
        let root = tempfile::tempdir().unwrap();
        save_sop(root.path(), &named_sop("alpha", "Only step")).unwrap();

        // The first directory flush in the rename is the one right after the
        // manifest is replaced.
        FAIL_NEXT_SYNC_DIR.with(|remaining| remaining.set(1));
        let result = rename_sop_typed(root.path(), "alpha", "beta", SopExecutionMode::Supervised);
        FAIL_NEXT_SYNC_DIR.with(|remaining| remaining.set(0));

        result.expect("a flush failure after publishing is advisory, not a failed rename");
        assert!(!root.path().join("alpha").exists(), "the SOP moved");
        let moved = load_sop(&root.path().join("beta"), SopExecutionMode::Supervised)
            .expect("the renamed SOP loads");
        assert_eq!(moved.name, "beta", "directory and manifest agree");
    }

    /// Readers take no lock, so a save must never expose a truncated or
    /// half-written file. Each of the two files is replaced atomically; a
    /// reader racing the saves always loads a complete SOP whose steps are
    /// one revision or the other.
    #[test]
    fn a_concurrent_reader_never_loads_a_partial_save() {
        let root = tempfile::tempdir().unwrap();
        let revisions = ["Revision one step", "Revision two step"];
        save_sop(root.path(), &named_sop("busy", revisions[0])).unwrap();
        let sop_dir = root.path().join("busy");

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let stop = std::sync::Arc::clone(&stop);
            let sop_dir = sop_dir.clone();
            std::thread::spawn(move || {
                let mut reads = 0usize;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let sop = load_sop(&sop_dir, SopExecutionMode::Supervised)
                        .expect("a reader must never see a truncated or missing file");
                    assert_eq!(sop.name, "busy");
                    assert_eq!(sop.steps.len(), 1, "the steps file is always complete");
                    assert!(
                        revisions.contains(&sop.steps[0].title.as_str()),
                        "a reader sees a whole revision of each file, got {:?}",
                        sop.steps[0].title
                    );
                    reads += 1;
                }
                reads
            })
        };
        let saved =
            (0..300).try_for_each(|i| save_sop(root.path(), &named_sop("busy", revisions[i % 2])));
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let reads = reader.join().expect("the reader never saw a partial file");
        // Checked once the reader has stopped, so a refused save reports
        // itself instead of the reader losing the directory as the test unwinds.
        saved.expect("a save must not fail while a reader has the files open");
        assert!(reads > 0, "the reader actually raced the saves");
    }

    /// A reader holding the SOP files open must not stop a save from replacing
    /// them, and keeps reading the revision it opened. Windows refuses a plain
    /// replace of an open file, so this pins the replace itself rather than
    /// leaving it to a race.
    #[test]
    fn a_save_replaces_files_a_reader_holds_open() {
        let root = tempfile::tempdir().unwrap();
        save_sop(root.path(), &named_sop("held", "Old step")).unwrap();
        let sop_dir = root.path().join("held");
        let _held_manifest = std::fs::File::open(sop_dir.join("SOP.toml")).unwrap();
        let mut held_steps = std::fs::File::open(sop_dir.join("SOP.md")).unwrap();

        save_sop(root.path(), &named_sop("held", "New step"))
            .expect("an open reader must not stop the save");

        let old_steps = std::io::read_to_string(&mut held_steps).unwrap();
        assert!(old_steps.contains("Old step"), "{old_steps}");
        let loaded = load_sop(&sop_dir, SopExecutionMode::Supervised).unwrap();
        assert_eq!(loaded.steps[0].title, "New step");
    }

    /// An edit-save names the SOP it was loaded from. After that SOP is
    /// renamed, a stale edit must not recreate it under the retired name.
    #[test]
    fn an_edit_save_does_not_recreate_a_renamed_sop() {
        let root = tempfile::tempdir().unwrap();
        save_sop(root.path(), &named_sop("alpha", "Original step")).unwrap();
        rename_sop_typed(root.path(), "alpha", "beta", SopExecutionMode::Supervised).unwrap();

        let err = save_existing_sop_typed(root.path(), &named_sop("alpha", "Stale edit"))
            .expect_err("saving a retired name must not recreate it");
        assert!(matches!(err, SopAuthorError::NotFound(_)), "{err}");
        assert!(
            !root.path().join("alpha").exists(),
            "the retired name stays retired"
        );
        assert_eq!(
            load_sop(&root.path().join("beta"), SopExecutionMode::Supervised)
                .unwrap()
                .steps[0]
                .title,
            "Original step",
            "the renamed SOP is untouched by the stale edit"
        );
    }

    /// An edit-save resolves its target without following links. A symlink
    /// planted in the SOP root must not redirect the save to a directory
    /// outside it.
    #[cfg(unix)]
    #[test]
    fn an_edit_save_refuses_a_symlinked_target_and_writes_nothing_outside_the_root() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        save_sop(outside.path(), &named_sop("linked", "Outside step")).unwrap();
        let external_manifest = outside.path().join("linked").join("SOP.toml");
        let before = std::fs::read(&external_manifest).unwrap();
        std::os::unix::fs::symlink(outside.path().join("linked"), root.path().join("linked"))
            .unwrap();

        let err = save_existing_sop_typed(root.path(), &named_sop("linked", "Redirected edit"))
            .expect_err("a symlinked SOP must not be saved through");
        assert!(
            err.to_string().contains("not a directory in the SOP root"),
            "{err}"
        );
        assert_eq!(
            std::fs::read(&external_manifest).unwrap(),
            before,
            "nothing outside the root is written"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rename_sop_refuses_a_symlinked_source_and_leaves_the_target_untouched() {
        // A symlink planted in the SOP root passes the lexical single-component
        // check, and every read and write would then follow it out of the root
        // while the final move only relocates the link. Rename must refuse the
        // source outright, before it touches the external manifest.
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        save_sop(outside.path(), &named_sop("external", "Outside step")).unwrap();
        let external_dir = outside.path().join("external");
        let external_manifest = external_dir.join("SOP.toml");
        let before = std::fs::read(&external_manifest).unwrap();

        std::os::unix::fs::symlink(&external_dir, root.path().join("linked")).unwrap();

        let err = rename_sop_typed(
            root.path(),
            "linked",
            "captured",
            SopExecutionMode::Supervised,
        )
        .expect_err("a symlinked source SOP must be refused");
        assert!(
            err.to_string().contains("not a directory in the SOP root"),
            "{err}"
        );

        assert_eq!(
            std::fs::read(&external_manifest).unwrap(),
            before,
            "the external manifest must be byte-for-byte untouched"
        );
        assert!(
            std::fs::symlink_metadata(root.path().join("linked"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "the rejected source must be left exactly where it was"
        );
        assert!(!root.path().join("captured").exists());
    }

    #[test]
    fn concurrent_create_and_rename_cannot_merge_two_sops() {
        // Without a shared boundary the create can claim the target between
        // rename's collision check and its move, after which the move replaces
        // the empty directory and create writes its files over the moved SOP.
        for round in 0..12 {
            let dir = tempfile::tempdir().unwrap();
            save_sop(dir.path(), &named_sop("alpha", "Alpha step")).unwrap();
            let root_a = dir.path().to_path_buf();
            let root_b = dir.path().to_path_buf();

            let renamer = std::thread::spawn(move || {
                rename_sop_typed(&root_a, "alpha", "beta", SopExecutionMode::Supervised).is_ok()
            });
            let creator = std::thread::spawn(move || {
                create_sop_typed(&root_b, &named_sop("beta", "Beta step")).is_ok()
            });
            let renamed = renamer.join().unwrap();
            let created = creator.join().unwrap();

            let names = assert_root_consistent(dir.path());
            assert!(
                names.contains(&"beta".to_string()),
                "round {round}: beta must exist whoever won, got {names:?}"
            );
            let beta = load_sop_by_name(dir.path(), "beta", SopExecutionMode::Supervised).unwrap();
            assert!(
                beta.steps[0].title == "Alpha step" || beta.steps[0].title == "Beta step",
                "round {round}: beta must be exactly one definition, got {:?}",
                beta.steps[0].title
            );
            if renamed && created {
                // Both winning means the rename moved alpha to beta and the
                // create then had to lose, or vice versa. They cannot both
                // have written beta.
                panic!("round {round}: create and rename must not both claim 'beta'");
            }
            assert!(
                renamed || created,
                "round {round}: one of the two operations must succeed"
            );
        }
    }

    #[test]
    fn concurrent_save_and_rename_cannot_tear_a_revision() {
        // Rename snapshots the manifest, then writes it back. A save landing in
        // between would be reverted by that stale snapshot, leaving the
        // manifest and SOP.md describing different revisions.
        for round in 0..12 {
            let dir = tempfile::tempdir().unwrap();
            save_sop(dir.path(), &named_sop("alpha", "V1")).unwrap();
            let root_a = dir.path().to_path_buf();
            let root_b = dir.path().to_path_buf();

            let renamer = std::thread::spawn(move || {
                rename_sop_typed(&root_a, "alpha", "beta", SopExecutionMode::Supervised).is_ok()
            });
            let saver =
                std::thread::spawn(move || save_sop(&root_b, &named_sop("alpha", "V2")).is_ok());
            let renamed = renamer.join().unwrap();
            saver.join().unwrap();

            let names = assert_root_consistent(dir.path());
            assert!(
                renamed,
                "round {round}: a save of a different SOP name must not block the rename"
            );
            assert!(
                names.contains(&"beta".to_string()),
                "round {round}: got {names:?}"
            );
            for name in &names {
                let sop = load_sop_by_name(dir.path(), name, SopExecutionMode::Supervised).unwrap();
                assert!(
                    sop.steps[0].title == "V1" || sop.steps[0].title == "V2",
                    "round {round}: {name} must hold one whole revision, got {:?}",
                    sop.steps[0].title
                );
            }
        }
    }

    #[test]
    fn concurrent_renames_of_one_sop_leave_a_single_definition() {
        for round in 0..12 {
            let dir = tempfile::tempdir().unwrap();
            save_sop(dir.path(), &named_sop("alpha", "Only step")).unwrap();
            let root_a = dir.path().to_path_buf();
            let root_b = dir.path().to_path_buf();

            let to_beta = std::thread::spawn(move || {
                rename_sop_typed(&root_a, "alpha", "beta", SopExecutionMode::Supervised).is_ok()
            });
            let to_gamma = std::thread::spawn(move || {
                rename_sop_typed(&root_b, "alpha", "gamma", SopExecutionMode::Supervised).is_ok()
            });
            let beta_won = to_beta.join().unwrap();
            let gamma_won = to_gamma.join().unwrap();

            let names = assert_root_consistent(dir.path());
            assert_eq!(
                names.len(),
                1,
                "round {round}: two renames of one SOP must not fork it, got {names:?}"
            );
            assert_ne!(
                beta_won, gamma_won,
                "round {round}: exactly one rename may succeed"
            );
            assert_eq!(
                names[0],
                if beta_won { "beta" } else { "gamma" },
                "round {round}: the surviving name must be the winner's"
            );
        }
    }

    #[test]
    fn rename_sop_moves_the_directory_and_rewrites_the_manifest_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut sop = authoring_sop(vec![titled_step(1, "First")]);
        sop.steps[0].body = "Do the thing.".into();
        save_sop(dir.path(), &sop).unwrap();

        rename_sop_typed(
            dir.path(),
            "authoring",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .unwrap();

        assert!(
            !dir.path().join("authoring").exists(),
            "the directory the SOP was renamed away from must be gone"
        );
        let loaded = load_sop_by_name(dir.path(), "renamed", SopExecutionMode::Supervised).unwrap();
        assert_eq!(loaded.name, "renamed");
        assert_eq!(loaded.steps, sop.steps);

        // The whole point of the move/delete ordering: one copy, always.
        let dirs: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap())
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            dirs,
            vec!["renamed".to_string()],
            "a rename may leave neither a fork nor a hole"
        );
        // The lock file shares the root with the SOPs, so the loader has to
        // keep ignoring anything that is not a SOP directory.
        assert_eq!(
            load_sops_from_directory(dir.path(), SopExecutionMode::Supervised)
                .into_iter()
                .map(|s| s.name)
                .collect::<Vec<_>>(),
            vec!["renamed".to_string()],
            "the authoring lock file must never be loaded as a SOP"
        );
    }

    #[test]
    fn rename_sop_changes_only_the_manifest_name() {
        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "First")]);
        save_sop(dir.path(), &sop).unwrap();

        // Make the manifest look like a checked-in one: a comment, and no
        // `execution_mode` so the SOP inherits the runtime default. A rename
        // that round-tripped the SOP through load/save would drop the comment
        // and bake the default in.
        let manifest_path = dir.path().join("authoring").join("SOP.toml");
        let hand_authored: String = std::iter::once("# hand-authored, keep me\n".to_string())
            .chain(
                std::fs::read_to_string(&manifest_path)
                    .unwrap()
                    .lines()
                    .filter(|line| !line.starts_with("execution_mode"))
                    .map(|line| format!("{line}\n")),
            )
            .collect();
        std::fs::write(&manifest_path, &hand_authored).unwrap();
        let md_before =
            std::fs::read_to_string(dir.path().join("authoring").join("SOP.md")).unwrap();

        rename_sop_typed(
            dir.path(),
            "authoring",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .unwrap();

        let after = std::fs::read_to_string(dir.path().join("renamed").join("SOP.toml")).unwrap();
        assert_eq!(
            after,
            hand_authored.replace("name = \"authoring\"", "name = \"renamed\""),
            "the name value is the only byte a rename is allowed to change"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("renamed").join("SOP.md")).unwrap(),
            md_before,
            "SOP.md carries no identity, so a rename must not rewrite it"
        );
    }

    #[test]
    fn rename_sop_rejects_a_collision_and_touches_neither_sop() {
        let dir = tempfile::tempdir().unwrap();
        let mut alpha = authoring_sop(vec![titled_step(1, "First")]);
        alpha.name = "alpha".into();
        save_sop(dir.path(), &alpha).unwrap();
        let mut beta = authoring_sop(vec![titled_step(1, "Other")]);
        beta.name = "beta".into();
        save_sop(dir.path(), &beta).unwrap();

        let alpha_before =
            std::fs::read_to_string(dir.path().join("alpha").join("SOP.toml")).unwrap();
        let beta_before =
            std::fs::read_to_string(dir.path().join("beta").join("SOP.toml")).unwrap();

        let err = rename_sop_typed(dir.path(), "alpha", "beta", SopExecutionMode::Supervised)
            .expect_err("renaming onto an existing SOP must be refused, not merged");
        assert!(
            matches!(&err, SopAuthorError::AlreadyExists(name) if name == "beta"),
            "{err:?}"
        );

        assert_eq!(
            std::fs::read_to_string(dir.path().join("alpha").join("SOP.toml")).unwrap(),
            alpha_before
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("beta").join("SOP.toml")).unwrap(),
            beta_before
        );
        assert_eq!(
            load_sop_by_name(dir.path(), "beta", SopExecutionMode::Supervised)
                .unwrap()
                .steps[0]
                .title,
            "Other",
            "the SOP that owns the name keeps its own steps"
        );
    }

    #[test]
    fn rename_sop_rejects_path_traversal_in_either_name() {
        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "First")]);
        save_sop(dir.path(), &sop).unwrap();

        let hostile = [
            "../escape",
            "..",
            ".",
            "/etc/shadow",
            "a/b",
            "a\\b",
            "../../etc/cron.d/evil",
            "",
        ];
        for name in hostile {
            assert!(
                rename_sop_typed(dir.path(), "authoring", name, SopExecutionMode::Supervised)
                    .is_err(),
                "rename target must reject {name:?}"
            );
            assert!(
                rename_sop_typed(dir.path(), name, "authoring", SopExecutionMode::Supervised)
                    .is_err(),
                "rename source must reject {name:?}"
            );
        }
        let escape = dir.path().parent().unwrap().join("escape");
        assert!(!escape.exists(), "no rename may land outside the SOP root");
        assert!(
            load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).is_ok(),
            "a rejected rename leaves the SOP exactly where it was"
        );
    }

    #[test]
    fn rename_sop_rejects_an_unknown_source() {
        let dir = tempfile::tempdir().unwrap();
        let err = rename_sop_typed(
            dir.path(),
            "missing",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .expect_err("renaming a SOP that does not exist must be refused");
        assert!(
            matches!(&err, SopAuthorError::NotFound(name) if name == "missing"),
            "{err:?}"
        );
        assert!(!dir.path().join("renamed").exists());
    }

    #[test]
    fn rename_sop_rejects_renaming_to_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "First")]);
        save_sop(dir.path(), &sop).unwrap();

        let err = rename_sop_typed(
            dir.path(),
            "authoring",
            "authoring",
            SopExecutionMode::Supervised,
        )
        .expect_err("a no-op rename is a caller mistake, not a silent success");
        assert!(err.to_string().contains("already named"), "{err}");
        assert!(load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).is_ok());
    }

    #[test]
    fn rename_sop_applies_strict_save_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = titled_step(1, "First");
        first.routing.next = Some(2);
        let sop = authoring_sop(vec![first, titled_step(2, "Second")]);
        save_sop(dir.path(), &sop).unwrap();

        // Route step 1 at a step that does not exist: the same blocking
        // problem that stops `save_sop` writing a SOP in the first place.
        let md_path = dir.path().join("authoring").join("SOP.md");
        let broken = std::fs::read_to_string(&md_path)
            .unwrap()
            .replace("next: 2", "next: 99");
        std::fs::write(&md_path, broken).unwrap();

        let err = rename_sop_typed(
            dir.path(),
            "authoring",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .expect_err("a rename must not smuggle a SOP strict save would reject onto disk");
        assert!(err.to_string().contains("SOP rejected"), "{err}");
        assert!(
            !dir.path().join("renamed").exists(),
            "nothing moves when validation fails"
        );
        assert!(dir.path().join("authoring").exists());
    }

    #[test]
    fn rename_sop_keeps_a_trailing_comment_on_the_name_line() {
        // The name line is the one line a rename edits, so it is the line most
        // at risk of losing its decoration. Swapping the whole TOML item would
        // drop the comment; only the string may change.
        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "First")]);
        save_sop(dir.path(), &sop).unwrap();

        let manifest_path = dir.path().join("authoring").join("SOP.toml");
        let annotated = std::fs::read_to_string(&manifest_path).unwrap().replace(
            "name = \"authoring\"",
            "name = \"authoring\" # operator note, keep me",
        );
        std::fs::write(&manifest_path, &annotated).unwrap();

        rename_sop_typed(
            dir.path(),
            "authoring",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .unwrap();

        let after = std::fs::read_to_string(dir.path().join("renamed").join("SOP.toml")).unwrap();
        assert!(
            after.contains("name = \"renamed\" # operator note, keep me"),
            "the comment on the renamed line must survive: {after}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rename_sop_preserves_the_manifest_file_mode() {
        // The manifest is replaced by renaming a fresh file over it, which
        // would otherwise hand it whatever mode the umask dictates and widen a
        // deliberately tight one.
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "First")]);
        save_sop(dir.path(), &sop).unwrap();

        let manifest_path = dir.path().join("authoring").join("SOP.toml");
        std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        rename_sop_typed(
            dir.path(),
            "authoring",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .unwrap();

        let mode = std::fs::metadata(dir.path().join("renamed").join("SOP.toml"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "a rename must not widen the manifest's mode");
    }

    #[cfg(unix)]
    #[test]
    fn rename_sop_does_not_write_through_a_planted_staging_symlink() {
        // A predictable staging name (`.SOP.toml.tmp`) would be followed and
        // its target truncated. Staging under an unpredictable, exclusively
        // created name means a planted link is simply never opened.
        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "First")]);
        save_sop(dir.path(), &sop).unwrap();

        let outside = dir.path().join("outside-victim");
        std::fs::write(&outside, "do not truncate me").unwrap();
        std::os::unix::fs::symlink(&outside, dir.path().join("authoring/.SOP.toml.tmp")).unwrap();

        rename_sop_typed(
            dir.path(),
            "authoring",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "do not truncate me",
            "the staging write must not follow a planted symlink"
        );
        let after = std::fs::read_to_string(dir.path().join("renamed").join("SOP.toml")).unwrap();
        assert!(after.contains("name = \"renamed\""), "{after}");
    }

    #[cfg(unix)]
    #[test]
    fn rename_sop_rolls_back_the_manifest_when_the_move_fails() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sop = authoring_sop(vec![titled_step(1, "First")]);
        save_sop(dir.path(), &sop).unwrap();
        let before =
            std::fs::read_to_string(dir.path().join("authoring").join("SOP.toml")).unwrap();

        // Deny the move (renaming a directory needs write on its parent) while
        // leaving the SOP's own directory writable, so the manifest rewrite
        // lands and only the commit step fails.
        let root_perms = std::fs::metadata(dir.path()).unwrap().permissions();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let probe = dir.path().join(".write-probe");
        if std::fs::File::create(&probe).is_ok() {
            // Running as root, where the mode bits above are advisory. The
            // rollback path is unreachable here; leave it to a non-root run.
            let _ = std::fs::remove_file(&probe);
            std::fs::set_permissions(dir.path(), root_perms).unwrap();
            return;
        }
        let err = rename_sop_typed(
            dir.path(),
            "authoring",
            "renamed",
            SopExecutionMode::Supervised,
        )
        .expect_err("a move that cannot happen must not report success");
        std::fs::set_permissions(dir.path(), root_perms).unwrap();

        assert!(
            matches!(err, SopAuthorError::Io(_)),
            "a failed move is a filesystem failure, not a bad request: {err:?}"
        );
        assert!(err.to_string().contains("failed to move"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("authoring").join("SOP.toml")).unwrap(),
            before,
            "the manifest goes back to the name the SOP still answers to on disk"
        );
        assert!(!dir.path().join("renamed").exists());
    }

    #[test]
    fn validate_sop_strict_blocks_graph_errors_and_duplicates() {
        let mut s1 = titled_step(1, "a");
        s1.routing.next = Some(99);
        let validation = validate_sop_strict(&authoring_sop(vec![s1, titled_step(1, "b")]));
        assert!(!validation.is_ok());
        assert!(
            validation
                .blocking
                .iter()
                .any(|b| b.contains("Duplicate step number 1"))
        );
        assert!(validation.blocking.iter().any(|b| b.contains("step 99")));

        let ok = validate_sop_strict(&authoring_sop(vec![titled_step(1, "a")]));
        assert!(ok.is_ok());
    }

    fn cron_sop(steps: Vec<SopStep>, agent: Option<&str>) -> Sop {
        Sop {
            triggers: vec![SopTrigger::Cron {
                expression: "* * * * *".into(),
            }],
            agent: agent.map(str::to_string),
            ..authoring_sop(steps)
        }
    }

    /// A headless trigger has no agent turn to inherit an owner from, so the
    /// authoring gate must reject an unowned procedure rather than let it fire
    /// on schedule and fail every run at dispatch.
    #[test]
    fn validate_sop_strict_blocks_unowned_headless_sop() {
        let validation = validate_sop_strict(&cron_sop(vec![titled_step(1, "a")], None));

        assert!(!validation.is_ok());
        let blocking = validation
            .blocking
            .iter()
            .find(|b| b.contains("no owning agent"))
            .expect("missing owner should block, got {validation:?}");
        assert!(
            blocking.contains("cron"),
            "the message should name the headless trigger, got {blocking:?}"
        );
    }

    /// The owner may come from either level: the procedure's `agent`, or the
    /// step's own override.
    #[test]
    fn validate_sop_strict_accepts_owned_headless_sop() {
        let by_sop = validate_sop_strict(&cron_sop(vec![titled_step(1, "a")], Some("ops")));
        assert!(by_sop.is_ok(), "{:?}", by_sop.blocking);

        let mut step = titled_step(1, "a");
        step.agent = Some("ops".into());
        let by_step = validate_sop_strict(&cron_sop(vec![step], None));
        assert!(by_step.is_ok(), "{:?}", by_step.blocking);
    }

    /// `Manual` is agent-initiated through `sop_execute`, so the calling turn
    /// owns the run and no declared `agent` is required. Guards the rule
    /// against over-blocking every ordinary procedure.
    #[test]
    fn validate_sop_strict_allows_unowned_manual_sop() {
        let validation = validate_sop_strict(&authoring_sop(vec![titled_step(1, "a")]));

        assert!(validation.is_ok(), "{:?}", validation.blocking);
    }

    /// ...but a Manual SOP is also startable from the dashboard, which has no
    /// agent turn behind it. That start is refused, so the author is warned
    /// rather than left with a procedure that only works from one of its two
    /// surfaces.
    #[test]
    fn validate_sop_strict_warns_that_an_unowned_manual_sop_is_not_dashboard_startable() {
        let sop = authoring_sop(vec![titled_step(1, "a")]);

        let validation = validate_sop_strict(&sop);

        let warning = validation
            .warnings
            .iter()
            .find(|w| w.contains("no owning agent"))
            .unwrap_or_else(|| panic!("expected an ownership warning, got {validation:?}"));
        assert!(
            warning.contains("dashboard"),
            "the warning should name the surface that refuses the start, got {warning:?}"
        );

        let owned = Sop {
            agent: Some("ops".into()),
            ..sop
        };
        assert!(
            !validate_sop_strict(&owned)
                .warnings
                .iter()
                .any(|w| w.contains("no owning agent")),
            "an owned procedure must not warn"
        );
    }

    /// The refusal a headless start surface returns is derived from the same
    /// rule the authoring gate uses, so a start can never be permitted on a
    /// rule the executing driver does not share.
    #[test]
    fn headless_ownership_refusal_names_every_unowned_execute_step() {
        let mut owned_step = titled_step(2, "b");
        owned_step.agent = Some("ops".into());
        let mut checkpoint = titled_step(3, "approve");
        checkpoint.kind = SopStepKind::Checkpoint;
        let sop = authoring_sop(vec![titled_step(1, "a"), owned_step, checkpoint]);

        assert_eq!(unowned_execute_steps(&sop), vec![1]);
        let refusal =
            headless_ownership_refusal(&sop).expect("an unowned execute step must be refused");
        assert!(
            refusal.contains("[1]"),
            "only the unowned execute step should be named — the owned step and the checkpoint \
             carry their own exemption, got {refusal:?}"
        );

        let owned = Sop {
            agent: Some("ops".into()),
            ..sop
        };
        assert!(unowned_execute_steps(&owned).is_empty());
        assert!(
            headless_ownership_refusal(&owned).is_none(),
            "a procedure whose SOP-level agent covers every step must start"
        );
    }

    /// Only `execute` steps need an agent: checkpoints park for human approval
    /// and capability steps run through the deterministic registry.
    #[test]
    fn validate_sop_strict_exempts_non_execute_steps_from_ownership() {
        let mut checkpoint = titled_step(1, "approve");
        checkpoint.kind = SopStepKind::Checkpoint;
        let mut capability = titled_step(2, "compute");
        capability.kind = SopStepKind::Capability;

        let validation = validate_sop_strict(&cron_sop(vec![checkpoint, capability], None));

        assert!(
            !validation
                .blocking
                .iter()
                .any(|b| b.contains("owning agent")),
            "non-execute steps should not require an owner, got {:?}",
            validation.blocking
        );
    }

    #[test]
    fn strict_validation_blocks_an_invalid_decision_table() {
        let mut sop = authoring_sop(vec![titled_step(1, "a")]);
        sop.decision = Some(decision::SopDecisionSpec {
            model: "jev".into(),
            gate: Some("Is this a refund?".into()),
            gate_threshold: 1.5,
            gate_on_error: decision::GateOnError::RunStrict,
            modes: vec![],
            mode_instructions: None,
            min_confidence: 0.7,
            part_threshold: 0.5,
        });
        let v = validate_sop_strict(&sop);
        assert!(
            v.blocking.iter().any(|b| b.contains("gate_threshold")),
            "{:?}",
            v.blocking
        );
        sop.decision.as_mut().unwrap().gate_threshold = 0.7;
        assert!(validate_sop_strict(&sop).is_ok());
    }

    #[test]
    fn load_report_names_sops_that_fail_to_load() {
        let tmp = tempfile::tempdir().unwrap();
        for (dir, decision) in [
            ("good", "model = \"jev\"\ngate = \"x\""),
            ("bad", "gate = \"x\""),
        ] {
            let d = tmp.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("SOP.toml"),
                format!("[sop]\nname = \"{dir}\"\ndescription = \"t\"\n\n[decision]\n{decision}\n"),
            )
            .unwrap();
            std::fs::write(d.join("SOP.md"), "## Steps\n\n1. **Do it** - do it.\n").unwrap();
        }
        let (sops, failures) =
            load_sops_from_directory_report(tmp.path(), SopExecutionMode::Supervised);
        assert_eq!(
            sops.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["good"]
        );
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, "bad");
        assert!(failures[0].1.contains("model"), "{}", failures[0].1);
    }
    #[test]
    fn parse_steps_reads_decision_part_bullets_and_round_trips() {
        let steps = parse_steps(
            r#"
## Steps
1. **Hold** - Draft a scope comment.
   - decide: Does this add a feature outside the roadmap?
2. **Review** - Review the change.
   - unless-decided: 1
"#,
        );
        assert_eq!(
            steps[0].decide.as_deref(),
            Some("Does this add a feature outside the roadmap?")
        );
        assert_eq!(steps[1].unless_decided, Some(1));
        assert_eq!(parse_steps(&render_steps(&steps)), steps);
    }

    #[test]
    fn validate_sop_warns_on_unknown_step_bullets() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("SOP.toml"),
            "[sop]\nname = \"example\"\ndescription = \"Example\"\n[[triggers]]\ntype = \"manual\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("SOP.md"),
            r#"
## Steps
1. **Collect** - Gather context.
   - tools: shell
   - allow_tools: shell
   - capability-input: {"path":"example"}
   - Note: Keep this text.
   - Expected result: A summary.
   - Follow up tomorrow.
   - address : A space before the colon.
2. **Review** - Review the summary.
   - toolz: shell
## Notes
- outside: This is outside the steps.
"#,
        )
        .unwrap();

        let sop = load_sop(dir.path(), SopExecutionMode::Supervised).unwrap();
        let warnings = validate_sop(&sop);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("capability-input"), "{warnings:?}");
        assert!(warnings[1].contains("toolz"), "{warnings:?}");
        assert!(sop.steps[0].body.contains("- Note: Keep this text."));
    }

    #[test]
    fn validate_sop_warns_on_unknown_bullet_after_inline_backticks() {
        let mut step = titled_step(1, "Collect");
        step.body = "```echo `pwd` ```\n- toolz: shell".into();

        let warnings = validate_sop(&authoring_sop(vec![step]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("toolz"), "{warnings:?}");
    }

    #[test]
    fn validate_sop_ignores_unknown_step_bullets_in_fenced_code() {
        let mut step = titled_step(1, "Collect");
        step.body = r#"
   ````yaml
   - name: example
   ```
   - short: still fenced
   ~~~~
   - mismatched: still fenced
   ````text
   - trailing: still fenced
   `````
   - toolz: shell
   ~~~yaml
   - name: another example
   ~~~
   - retryz: 3
"#
        .into();

        let warnings = validate_sop(&authoring_sop(vec![step]));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("toolz"), "{warnings:?}");
        assert!(warnings[1].contains("retryz"), "{warnings:?}");
    }

    #[test]
    fn parse_steps_keeps_legacy_tools_hint() {
        let steps = parse_steps(
            r#"
## Steps
1. **Collect** - Gather context.
   - tools: read_file, shell
"#,
        );

        assert_eq!(steps.len(), 1);
        assert_eq!(steps[0].suggested_tools, vec!["read_file", "shell"]);
        assert!(steps[0].scope.is_none());
        assert_eq!(
            steps[0]
                .effective_tool_scope()
                .as_ref()
                .and_then(|scope| scope.allow.clone()),
            Some(vec!["read_file".to_string(), "shell".to_string()])
        );
        assert!(steps[0].routing.when.is_none());
        assert_eq!(steps[0].on_failure, StepFailure::Fail);
    }

    #[test]
    fn parse_steps_populates_contract_bullets() {
        let steps = parse_steps(
            r#"
## Steps
1. **Collect** - Gather context.
   - input: {"type":"object","required":["ticket"]}
   - output: {"type":"object","properties":{"ok":{"type":"boolean"}}}
   - allow-tools: fs
   - deny-tools: shell
   - when: $.steps.1.ok == true
   - next: 3
   - depends_on: 1, 2
   - switch: pull_request>$.event>3; catch_all>>2
   - on_failure: retry:2
   - mode: auto
"#,
        );

        let step = &steps[0];
        assert_eq!(
            step.schema.as_ref().and_then(|schema| schema.input.clone()),
            Some(json!({"type":"object","required":["ticket"]}))
        );
        assert_eq!(
            step.schema
                .as_ref()
                .and_then(|schema| schema.output.clone()),
            Some(json!({"type":"object","properties":{"ok":{"type":"boolean"}}}))
        );
        assert_eq!(
            step.scope.as_ref().and_then(|scope| scope.allow.clone()),
            Some(vec!["fs".to_string()])
        );
        assert_eq!(
            step.scope.as_ref().map(|scope| scope.deny.clone()),
            Some(vec!["shell".to_string()])
        );
        assert_eq!(step.routing.when.as_deref(), Some("$.steps.1.ok == true"));
        assert_eq!(step.routing.next, Some(3));
        assert_eq!(step.routing.depends_on, vec![1, 2]);
        assert_eq!(
            step.routing.switch,
            vec![
                SwitchRule {
                    name: "pull_request".into(),
                    when: Some("$.event".into()),
                    goto: Some(3),
                },
                SwitchRule {
                    name: "catch_all".into(),
                    when: None,
                    goto: Some(2),
                },
            ]
        );
        assert_eq!(step.on_failure, StepFailure::Retry { max: 2 });
        assert_eq!(step.mode, Some(SopExecutionMode::Auto));
    }

    #[test]
    fn step_agent_override_roundtrips_through_render_and_parse() {
        let mut step = titled_step(1, "notify");
        step.agent = Some("pr_bot".into());
        let parsed = parse_steps(&render_steps(&[step.clone()]));
        assert_eq!(parsed[0].agent.as_deref(), Some("pr_bot"));

        let mut plain = titled_step(2, "wait");
        plain.agent = None;
        let parsed = parse_steps(&render_steps(&[plain]));
        assert!(parsed[0].agent.is_none(), "no agent bullet when unset");
    }

    #[test]
    fn effective_agent_prefers_step_override_then_parent() {
        let mut step = titled_step(1, "s");
        assert_eq!(step.effective_agent(Some("parent")), Some("parent"));
        assert_eq!(step.effective_agent(None), None);
        step.agent = Some("override".into());
        assert_eq!(step.effective_agent(Some("parent")), Some("override"));
    }

    fn planned(tool: &str, args: serde_json::Value) -> PlannedToolCall {
        PlannedToolCall {
            tool: tool.into(),
            args,
            pinned: None,
        }
    }

    #[test]
    fn planned_calls_roundtrip_through_render_and_parse() {
        let mut step = titled_step(1, "fetch");
        step.calls = vec![
            planned("http_request", json!({"url": "https://example.com"})),
            PlannedToolCall {
                tool: "calculator".into(),
                args: json!({"function": "add", "values": "{{calls.0.status}}"}),
                pinned: Some(json!({"result": 3.0})),
            },
        ];
        let rendered = render_steps(std::slice::from_ref(&step));
        let parsed = parse_steps(&rendered);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].calls, step.calls);
    }

    #[test]
    fn strict_save_blocks_forward_step_binding() {
        let mut s1 = titled_step(1, "a");
        s1.calls = vec![planned("shell", json!({"command": "{{steps.2.out}}"}))];
        let sop = authoring_sop(vec![s1, titled_step(2, "b")]);
        let v = validate_sop_strict(&sop);
        assert!(
            v.blocking
                .iter()
                .any(|b| b.contains("does not run before step 1")),
            "got: {:?}",
            v.blocking
        );
    }

    #[test]
    fn strict_save_blocks_unknown_step_and_self_call_bindings() {
        let mut s2 = titled_step(2, "b");
        s2.calls = vec![
            planned("shell", json!({"command": "{{steps.9.out}}"})),
            planned("shell", json!({"command": "{{calls.1.out}}"})),
        ];
        let sop = authoring_sop(vec![titled_step(1, "a"), s2]);
        let v = validate_sop_strict(&sop);
        assert!(
            v.blocking.iter().any(|b| b.contains("unknown step 9")),
            "got: {:?}",
            v.blocking
        );
        assert!(
            v.blocking
                .iter()
                .any(|b| b.contains("does not run before call 1")),
            "got: {:?}",
            v.blocking
        );
    }

    #[test]
    fn strict_save_blocks_malformed_binding() {
        let mut s1 = titled_step(1, "a");
        s1.calls = vec![planned("shell", json!({"command": "{{bogus.thing}}"}))];
        let sop = authoring_sop(vec![s1]);
        let v = validate_sop_strict(&sop);
        assert!(
            v.blocking.iter().any(|b| b.contains("malformed binding")),
            "got: {:?}",
            v.blocking
        );
    }

    #[test]
    fn strict_save_accepts_valid_bindings_and_warns_on_schemaless_target() {
        let mut s1 = titled_step(1, "a");
        s1.schema = Some(StepSchema {
            input: None,
            output: Some(json!({"type": "object"})),
        });
        let mut s2 = titled_step(2, "b");
        s2.calls = vec![
            planned("http_request", json!({"url": "{{steps.1.url}}"})),
            planned("shell", json!({"command": "echo {{calls.0.status}}"})),
        ];
        let mut s3 = titled_step(3, "c");
        s3.calls = vec![planned("shell", json!({"command": "{{steps.2.out}}"}))];
        let sop = authoring_sop(vec![s1, s2, s3]);
        let v = validate_sop_strict(&sop);
        assert!(v.is_ok(), "blocking: {:?}", v.blocking);

        let mut s4 = titled_step(1, "bare");
        let mut s5 = titled_step(2, "binder");
        s5.calls = vec![planned("shell", json!({"command": "{{steps.1.out}}"}))];
        s4.calls = Vec::new();
        let sop = authoring_sop(vec![s4, s5]);
        let v = validate_sop_strict(&sop);
        assert!(v.is_ok());
        assert!(
            v.warnings
                .iter()
                .any(|w| w.contains("no output schema or planned calls")),
            "got: {:?}",
            v.warnings
        );
    }

    #[test]
    fn normalize_step_numbers_rewrites_call_bindings() {
        let mut s3 = titled_step(30, "c");
        s3.calls = vec![planned(
            "shell",
            json!({"command": "{{steps.10.out}} then {{steps.20.ok}}"}),
        )];
        let mut sop = authoring_sop(vec![titled_step(10, "a"), titled_step(20, "b"), s3]);
        normalize_step_numbers(&mut sop);
        assert_eq!(
            sop.steps[2].calls[0].args,
            json!({"command": "{{steps.1.out}} then {{steps.2.ok}}"})
        );
    }

    #[test]
    fn parse_steps_reads_policy_bullet() {
        let steps = parse_steps(
            r#"
## Steps
1. **Gate** - Requires the release group.
   - policy: prod
2. **Go** - Unpoliced.
"#,
        );
        assert_eq!(steps[0].policy.as_deref(), Some("prod"));
        assert_eq!(
            steps[1].policy, None,
            "a step with no policy bullet stays None"
        );
    }

    #[test]
    fn parse_steps_populates_capability_bullets() {
        let steps = parse_steps(
            r#"
## Steps
1. **Status** - Check the repository.
   - kind: capability
   - capability: git.status
   - with: { require_clean = true }
"#,
        );

        let step = &steps[0];
        assert_eq!(step.kind, SopStepKind::Capability);
        assert_eq!(step.capability.as_deref(), Some("git.status"));
        assert_eq!(
            step.capability_input.clone(),
            Some(json!({"require_clean": true}))
        );
    }

    #[test]
    fn load_sop_reads_admission_policy_and_pending_cap() {
        // A2: admission_policy + max_pending_approvals are user-facing SOP.toml knobs;
        // prove they survive the SOP.toml -> runtime Sop load path.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("s");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("SOP.toml"),
            "[sop]\nname = \"s\"\ndescription = \"d\"\nadmission_policy = \"drop\"\nmax_pending_approvals = 1\n",
        )
        .unwrap();
        let sop = load_sop(&dir, SopExecutionMode::Supervised).expect("load ok");
        assert_eq!(
            sop.admission_policy,
            crate::sop::types::SopAdmissionPolicy::Drop
        );
        assert_eq!(sop.max_pending_approvals, 1);
    }

    // ── SOP.md round trip ───────────────────────────────────────────
    //
    // `save_sop` writes every step to SOP.md with `render_steps`, and
    // `load_sop` reads steps back with `parse_steps` whenever SOP.md exists.
    // A step that does not survive that trip is silently rewritten by any
    // save, from the dashboard, the TUI or the API.

    /// Steps that between them set every `SopStep` field to a non-default
    /// value, including both non-default kinds. Struct literals with no `..`,
    /// so a field added to `SopStep` or to the routing, schema, scope and
    /// switch types does not compile here until the round-trip tests cover it.
    fn every_field_steps() -> Vec<SopStep> {
        vec![
            SopStep {
                number: 1,
                title: "Gate".into(),
                body: "Confirm the release.\nCheck the changelog first.".into(),
                suggested_tools: vec!["read_file".into(), "shell".into()],
                requires_confirmation: true,
                kind: SopStepKind::Checkpoint,
                schema: Some(StepSchema {
                    input: Some(json!({"type": "object", "required": ["version"]})),
                    output: Some(json!({"type": "object"})),
                }),
                scope: Some(StepToolScope {
                    allow: Some(vec!["fs".into()]),
                    deny: vec!["shell".into()],
                }),
                routing: StepRouting {
                    when: Some("$.event.ok == true".into()),
                    next: None,
                    terminal: false,
                    depends_on: Vec::new(),
                    switch: vec![
                        SwitchRule {
                            name: "ship".into(),
                            when: Some("$.event.ship".into()),
                            goto: Some(2),
                        },
                        SwitchRule {
                            name: "hold".into(),
                            when: None,
                            goto: Some(3),
                        },
                    ],
                },
                on_failure: StepFailure::Retry { max: 2 },
                mode: Some(SopExecutionMode::StepByStep),
                calls: vec![PlannedToolCall {
                    tool: "http_request".into(),
                    args: json!({"url": "https://example.com"}),
                    pinned: Some(json!({"status": 200})),
                }],
                // Canvas coordinates are stored in SOP.toml, not SOP.md; the
                // save-then-load test sets one.
                pos: None,
                agent: Some("release_bot".into()),
                capability: None,
                capability_input: None,
                policy: Some("prod".into()),
                gate_prompt: Some("Ship {{version}} to production?".into()),
                edit: Some("body".into()),
                decide: None,
                unless_decided: None,
            },
            SopStep {
                number: 2,
                title: "Status".into(),
                body: "Check the repository.".into(),
                suggested_tools: Vec::new(),
                requires_confirmation: false,
                kind: SopStepKind::Capability,
                schema: None,
                scope: None,
                routing: StepRouting {
                    when: None,
                    next: Some(4),
                    terminal: false,
                    depends_on: vec![1],
                    switch: Vec::new(),
                },
                on_failure: StepFailure::Goto { step: 1 },
                mode: None,
                calls: Vec::new(),
                pos: None,
                agent: None,
                capability: Some("git.status".into()),
                capability_input: Some(json!({"require_clean": true})),
                policy: None,
                gate_prompt: None,
                edit: None,
                decide: None,
                unless_decided: None,
            },
            SopStep {
                number: 3,
                title: "Hold".into(),
                body: "Draft a scope comment.".into(),
                suggested_tools: Vec::new(),
                requires_confirmation: false,
                kind: SopStepKind::Execute,
                schema: None,
                scope: None,
                routing: StepRouting {
                    when: None,
                    next: None,
                    terminal: true,
                    depends_on: Vec::new(),
                    switch: Vec::new(),
                },
                on_failure: StepFailure::Fail,
                mode: None,
                calls: Vec::new(),
                pos: None,
                agent: None,
                capability: None,
                capability_input: None,
                policy: None,
                gate_prompt: None,
                edit: None,
                decide: Some("Does this add a feature outside the roadmap?".into()),
                unless_decided: None,
            },
            SopStep {
                number: 4,
                title: "Review".into(),
                body: "Review the change.".into(),
                suggested_tools: Vec::new(),
                requires_confirmation: false,
                kind: SopStepKind::Execute,
                schema: None,
                scope: None,
                routing: StepRouting {
                    when: None,
                    next: None,
                    terminal: false,
                    depends_on: Vec::new(),
                    switch: Vec::new(),
                },
                on_failure: StepFailure::Fail,
                mode: None,
                calls: Vec::new(),
                pos: None,
                agent: None,
                capability: None,
                capability_input: None,
                policy: None,
                gate_prompt: None,
                edit: None,
                decide: None,
                unless_decided: Some(3),
            },
        ]
    }

    /// A hand-written SOP.md with an approval gate and a capability step,
    /// rendered back the way a save does.
    #[test]
    fn render_steps_round_trips_gate_and_capability_bullets() {
        let steps = parse_steps(
            r#"
## Steps
1. **Gate** - Requires the release group.
   - kind: checkpoint
   - policy: prod
   - prompt: Ship {{version}} to production?
   - edit: body
2. **Status** - Check the repository.
   - kind: capability
   - capability: git.status
   - with: { require_clean = true }
"#,
        );
        assert_eq!(steps[0].policy.as_deref(), Some("prod"));
        assert_eq!(
            steps[0].gate_prompt.as_deref(),
            Some("Ship {{version}} to production?")
        );
        assert_eq!(steps[0].edit.as_deref(), Some("body"));
        assert_eq!(steps[1].kind, SopStepKind::Capability);
        assert_eq!(steps[1].capability.as_deref(), Some("git.status"));

        let reparsed = parse_steps(&render_steps(&steps));
        assert_eq!(reparsed[0].policy, steps[0].policy, "approval policy lost");
        assert_eq!(
            reparsed[0].gate_prompt, steps[0].gate_prompt,
            "gate prompt lost"
        );
        assert_eq!(reparsed[0].edit, steps[0].edit, "edit opt-in lost");
        assert_eq!(reparsed[1].kind, steps[1].kind, "capability kind lost");
        assert_eq!(
            reparsed[1].capability, steps[1].capability,
            "capability lost"
        );
        assert_eq!(reparsed, steps);
    }

    /// The invariant `render_steps` documents: render -> parse is lossless for
    /// every field a step carries in SOP.md.
    #[test]
    fn render_parse_roundtrip_preserves_every_step_field() {
        let steps = every_field_steps();
        let rendered = render_steps(&steps);
        assert_eq!(parse_steps(&rendered), steps, "SOP.md written:\n{rendered}");
    }

    /// The same invariant through the files every authoring surface writes:
    /// what `save_sop` writes, `load_sop_by_name` reads back unchanged.
    #[test]
    fn save_then_load_preserves_every_step_field() {
        let dir = tempfile::tempdir().unwrap();
        let mut steps = every_field_steps();
        steps[1].pos = Some(types::StepPos { x: 120.5, y: -8.0 });
        let mut sop = authoring_sop(steps);
        // Step 3's `decide` question needs a decision model to save and load.
        sop.decision = Some(serde_json::from_value(json!({"model": "triage"})).unwrap());

        save_sop(dir.path(), &sop).unwrap();
        assert!(
            dir.path().join("authoring/SOP.md").exists(),
            "the loader must read the steps from SOP.md"
        );
        let loaded =
            load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();

        assert_eq!(loaded.steps, sop.steps);
    }

    /// A save must never refuse, or change, a SOP that was loaded from SOP.md:
    /// the parser cannot produce a step that the authoring checks reject or
    /// that renders differently.
    #[test]
    fn steps_parsed_from_sop_md_pass_strict_validation_and_round_trip() {
        let steps = parse_steps(
            r#"
## Steps

1. **Collect** - 2. the first line may look like a list item
   Gather context.
   - open the ticket
   - Input: a capitalised key is text
   -tools: no space after the dash is text
   1) read the log
   # a level-one heading
   ### a level-three heading
   - tools: read_file, shell
2. Plain title without bold
   - kind: capability
   - capability: git.status
   - with: { require_clean = true }
3. **Gate**
   - kind: approval
   - policy: prod
   - prompt: Ship {{version}}?
   - edit: body

## Notes
Not part of any step.
"#,
        );
        assert_eq!(steps.len(), 3);
        assert_eq!(
            steps[0].body.lines().count(),
            8,
            "body: {:?}",
            steps[0].body
        );

        let sop = authoring_sop(steps);
        let validation = validate_sop_strict(&sop);
        assert!(validation.is_ok(), "{:?}", validation.blocking);
        assert_eq!(parse_steps(&render_steps(&sop.steps)), sop.steps);
    }

    /// A value SOP.md keeps on one line (the title, or any `- key: value`
    /// bullet) cannot hold a line break: the text after it would load back as
    /// body text, a bullet, or a new step.
    #[test]
    fn strict_save_blocks_line_breaks_in_single_line_step_values() {
        let dir = tempfile::tempdir().unwrap();
        let mut gate = titled_step(1, "Gate");
        gate.kind = SopStepKind::Checkpoint;
        gate.gate_prompt = Some("Ship it?\n- agent: release_bot".into());
        let report = titled_step(2, "Report\n3. **Extra**");
        let sop = authoring_sop(vec![gate, report]);

        let reparsed = parse_steps(&render_steps(&sop.steps));
        assert_ne!(reparsed.len(), 2, "the fixture must corrupt on reload");

        let validation = validate_sop_strict(&sop);
        assert!(
            validation
                .blocking
                .iter()
                .any(|b| b.starts_with("Step 1:") && b.contains("`prompt`")),
            "{:?}",
            validation.blocking
        );
        assert!(
            validation
                .blocking
                .iter()
                .any(|b| b.starts_with("Step 2:") && b.contains("title")),
            "{:?}",
            validation.blocking
        );
        let err = save_sop(dir.path(), &sop).unwrap_err();
        assert!(err.to_string().contains("SOP rejected"), "{err}");
        assert!(!dir.path().join("authoring").exists());
    }

    /// The loader rejects a capability step it cannot run, so a save that
    /// wrote one would make the SOP disappear on the next reload.
    #[test]
    fn strict_save_blocks_capability_steps_the_loader_rejects() {
        let dir = tempfile::tempdir().unwrap();
        let mut unknown = titled_step(1, "Status");
        unknown.kind = SopStepKind::Capability;
        unknown.capability = Some("git.stauts".into());
        let mut unnamed = titled_step(2, "Wait");
        unnamed.kind = SopStepKind::Capability;
        let sop = authoring_sop(vec![unknown, unnamed]);

        let validation = validate_sop_strict(&sop);
        assert!(
            validation
                .blocking
                .iter()
                .any(|b| b.contains("unknown capability 'git.stauts'")),
            "{:?}",
            validation.blocking
        );
        let err = save_sop(dir.path(), &sop).unwrap_err();
        assert!(err.to_string().contains("SOP rejected"), "{err}");
        assert!(!dir.path().join("authoring").exists());

        let mut known = titled_step(1, "Status");
        known.kind = SopStepKind::Capability;
        known.capability = Some("git.status".into());
        assert!(validate_sop_strict(&authoring_sop(vec![known])).is_ok());
    }

    // ── Strict save: reload and compare ─────────────────────────────

    fn step_with(number: u32, title: &str, body: &str) -> SopStep {
        SopStep {
            number,
            title: title.to_string(),
            body: body.to_string(),
            ..SopStep::default()
        }
    }

    /// Both files of the `authoring` SOP under `root`, as bytes.
    fn authoring_files(root: &Path) -> (Vec<u8>, Vec<u8>) {
        let dir = root.join("authoring");
        (
            std::fs::read(dir.join("SOP.toml")).unwrap(),
            std::fs::read(dir.join("SOP.md")).unwrap(),
        )
    }

    /// What SOP.md keeps of a step, written out here independently of the
    /// production comparison: the title exactly; no leading or trailing
    /// whitespace on any other value; no blank body lines or empty list
    /// entries; a blank optional value, an empty scope and an empty schema
    /// read back as unset. The step number is positional and the canvas
    /// position lives in SOP.toml, so neither is compared.
    fn md_normal_form(step: &SopStep) -> SopStep {
        fn optional(value: &Option<String>) -> Option<String> {
            value
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        }
        fn list(values: &[String]) -> Vec<String> {
            values
                .iter()
                .map(|v| v.trim())
                .filter(|v| !v.is_empty())
                .map(str::to_string)
                .collect()
        }
        let mut out = step.clone();
        out.number = 0;
        out.pos = None;
        out.body = step
            .body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        out.suggested_tools = list(&step.suggested_tools);
        out.scope = step
            .scope
            .as_ref()
            .map(|scope| StepToolScope {
                allow: scope.allow.as_deref().map(list),
                deny: list(&scope.deny),
            })
            .filter(|scope| scope.allow.is_some() || !scope.deny.is_empty());
        out.schema = step
            .schema
            .clone()
            .filter(|schema| schema.input.is_some() || schema.output.is_some());
        out.routing.when = optional(&step.routing.when);
        for rule in &mut out.routing.switch {
            rule.name = rule.name.trim().to_string();
            rule.when = optional(&rule.when);
        }
        out.agent = optional(&step.agent);
        out.capability = step.capability.as_deref().map(|c| c.trim().to_string());
        out.policy = optional(&step.policy);
        out.gate_prompt = optional(&step.gate_prompt);
        out.edit = optional(&step.edit);
        out.decide = optional(&step.decide);
        out
    }

    fn md_normal_forms(steps: &[SopStep]) -> Vec<SopStep> {
        steps.iter().map(md_normal_form).collect()
    }

    /// Whether SOP.md can hold `step` at all, from the parser's rules alone
    /// rather than from the writer: the oracle for "nothing is refused that
    /// SOP.md can in fact carry".
    ///
    /// The title sits on the numbered line, either in bold (then it cannot
    /// contain `**` or end in `*`, and only the first body line shares its
    /// line) or unbolded (then it is trimmed, cannot hold a `**` pair, and
    /// every body line follows on lines of its own). A body line on a line
    /// of its own is read as body only if it is not a `## ` heading, a
    /// numbered item, or a `- ` line naming a step key. Values on bullet
    /// lines cannot hold a line break once trimmed; list entries cannot hold
    /// `,`; switch port names and conditions cannot hold `>` or `;`, and a
    /// port needs a name. A planned call's pinned `null` reads back as no pin.
    fn sop_md_can_hold(step: &SopStep) -> bool {
        let lines: Vec<&str> = step
            .body
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let read_as_body = |line: &&str| {
            !line.starts_with("## ")
                && parse_numbered_item(line).is_none()
                && !(line.starts_with("- ")
                    && parse_step_bullet(line.trim_start_matches("- ").trim()).is_some())
        };
        let title = step.title.as_str();
        let bold = !title.contains("**")
            && !title.ends_with('*')
            && lines.iter().skip(1).all(read_as_body);
        let bold_pair = title
            .find("**")
            .is_some_and(|at| title[at + 2..].contains("**"));
        let plain = !title.is_empty()
            && title == title.trim()
            && !bold_pair
            && lines.iter().all(read_as_body);
        let one_line = |value: &str| !value.trim().contains('\n');
        let no_separator = |value: &str| !value.contains(['>', ';', '\n']);
        let optional = [
            &step.routing.when,
            &step.agent,
            &step.capability,
            &step.policy,
            &step.gate_prompt,
            &step.edit,
            &step.decide,
        ];
        let empty = Vec::new();
        let (allow, deny) = step.scope.as_ref().map_or((&empty, &empty), |s| {
            (s.allow.as_ref().unwrap_or(&empty), &s.deny)
        });
        !title.contains('\n')
            && (bold || plain)
            && optional.iter().all(|v| v.as_deref().is_none_or(one_line))
            && step
                .suggested_tools
                .iter()
                .chain(allow)
                .chain(deny)
                .all(|tool| one_line(tool) && !tool.contains(','))
            && step.routing.switch.iter().all(|rule| {
                let name = rule.name.trim();
                !name.is_empty()
                    && no_separator(name)
                    && rule.when.as_deref().map(str::trim).is_none_or(no_separator)
            })
            && step
                .calls
                .iter()
                .all(|call| call.pinned != Some(serde_json::Value::Null))
    }

    /// A body line after the first that SOP.md reads as a
    /// heading, a new step or a step key. A strict save refuses it, names the
    /// step and the field but not the text, and leaves both files as they
    /// were. As the first body line, which shares the title's line, the same
    /// text is carried.
    #[test]
    fn strict_save_refuses_body_lines_sop_md_reads_as_structure() {
        let dir = tempfile::tempdir().unwrap();
        save_sop(
            dir.path(),
            &authoring_sop(vec![step_with(1, "T", "a"), step_with(2, "Z", "z")]),
        )
        .unwrap();
        let before = authoring_files(dir.path());

        for (body, line) in [
            ("a\n## H", "## H"),
            ("a\n1. b", "1. b"),
            ("a\n- tools: x", "- tools: x"),
            ("a\n## Steps", "## Steps"),
            ("a\n   12. b", "12. b"),
            ("a\n- - policy: p", "- - policy: p"),
        ] {
            let sop = authoring_sop(vec![step_with(1, "T", body), step_with(2, "Z", "z")]);
            let blocking = validate_sop_strict(&sop).blocking;
            assert!(
                blocking.iter().any(|b| b.starts_with("Step 1: `body`")),
                "{body:?}: {blocking:?}"
            );
            assert!(
                blocking.iter().all(|b| !b.contains(line)),
                "{body:?}: a refusal names the field, not the value: {blocking:?}"
            );
            let err = save_existing_sop_typed(dir.path(), &sop).unwrap_err();
            assert!(
                err.to_string().contains("Step 1: `body`"),
                "{body:?}: {err}"
            );
            assert_eq!(
                authoring_files(dir.path()),
                before,
                "{body:?}: a refused save must leave SOP.toml and SOP.md unchanged"
            );
        }

        for body in [
            "## H",
            "1. b",
            "- tools: x",
            "## Steps\nb",
            "\n\n## H\n\nb\n",
        ] {
            let sop = authoring_sop(vec![step_with(1, "T", body), step_with(2, "Z", "z")]);
            save_existing_sop_typed(dir.path(), &sop).unwrap_or_else(|e| panic!("{body:?}: {e}"));
            let loaded =
                load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
            assert_eq!(
                md_normal_forms(&loaded.steps),
                md_normal_forms(&sop.steps),
                "{body:?}"
            );
        }
    }

    /// The writer joins a port's parts with `>` and ports with
    /// `;`, and the parser splits on both, so a port name or condition that
    /// contains either, or a port with no name, cannot be carried.
    #[test]
    fn strict_save_refuses_switch_ports_sop_md_cannot_hold() {
        let dir = tempfile::tempdir().unwrap();
        save_sop(
            dir.path(),
            &authoring_sop(vec![step_with(1, "T", "a"), step_with(2, "Z", "z")]),
        )
        .unwrap();
        let before = authoring_files(dir.path());

        for (name, when) in [
            ("r", Some("x > 1")),
            ("a;b", None),
            ("", Some("x")),
            ("  ", None),
            ("a>b", None),
            ("r", Some("x; y")),
        ] {
            let mut first = step_with(1, "T", "a");
            first.routing.switch = vec![SwitchRule {
                name: name.into(),
                when: when.map(str::to_string),
                goto: Some(2),
            }];
            let sop = authoring_sop(vec![first, step_with(2, "Z", "z")]);
            let blocking = validate_sop_strict(&sop).blocking;
            assert!(
                blocking.iter().any(|b| b.starts_with("Step 1: `switch`")),
                "{name:?} {when:?}: {blocking:?}"
            );
            assert!(save_existing_sop_typed(dir.path(), &sop).is_err());
            assert_eq!(authoring_files(dir.path()), before, "{name:?} {when:?}");
        }

        // Surrounding whitespace and a blank condition are whitespace to the
        // parser, which trims them, so they are carried.
        for (name, when) in [
            (" r ", Some("  ")),
            ("r", Some("$.ok == true")),
            ("r", None),
        ] {
            let mut first = step_with(1, "T", "a");
            first.routing.switch = vec![SwitchRule {
                name: name.into(),
                when: when.map(str::to_string),
                goto: Some(2),
            }];
            let sop = authoring_sop(vec![first, step_with(2, "Z", "z")]);
            save_existing_sop_typed(dir.path(), &sop)
                .unwrap_or_else(|e| panic!("{name:?} {when:?}: {e}"));
            let loaded =
                load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
            assert_eq!(
                md_normal_forms(&loaded.steps),
                md_normal_forms(&sop.steps),
                "{name:?} {when:?}"
            );
        }
    }

    /// The parser takes the first closing `**`, so a bold title
    /// cannot end in `*` or hold `**`. The parser also reads an unbolded
    /// numbered line as the title, which carries such titles exactly.
    #[test]
    fn titles_with_asterisks_load_back_as_saved_or_are_refused() {
        // A hand-written file: a title read from an unbolded line, loaded and
        // saved back without changes.
        let dir = tempfile::tempdir().unwrap();
        let sop_dir = dir.path().join("authoring");
        std::fs::create_dir_all(&sop_dir).unwrap();
        let manifest = types::SopManifest::from_sop(&authoring_sop(Vec::new()));
        std::fs::write(
            sop_dir.join("SOP.toml"),
            toml::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        std::fs::write(sop_dir.join("SOP.md"), "## Steps\n1. *\n").unwrap();
        let loaded =
            load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
        assert_eq!(loaded.steps[0].title, "*");
        save_existing_sop_typed(dir.path(), &loaded).unwrap();
        let reloaded =
            load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
        assert_eq!(reloaded.steps, loaded.steps);
        assert_eq!(
            std::fs::read_to_string(sop_dir.join("SOP.md")).unwrap(),
            "## Steps\n\n1. *\n"
        );

        // Titles SOP.md can hold, bold or not, load back exactly.
        for (title, body) in [
            ("a*", "x"),
            ("*", "x\ny"),
            ("a**b", ""),
            ("a**b", "b"),
            ("**a", "x"),
            ("*a", "x"),
            ("a*b", "x"),
            (" a* ", "x"),
        ] {
            let sop = authoring_sop(vec![step_with(1, title, body), step_with(2, "Z", "z")]);
            save_existing_sop_typed(dir.path(), &sop)
                .unwrap_or_else(|e| panic!("{title:?} {body:?}: {e}"));
            let loaded =
                load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
            assert_eq!(loaded.steps[0].title, title, "{title:?} {body:?}");
            assert_eq!(loaded.steps[0].body, body, "{title:?} {body:?}");
            assert_eq!(loaded.steps.len(), 2, "{title:?} {body:?}");
        }

        // Titles it cannot hold are refused, naming the title.
        let before = authoring_files(dir.path());
        for (title, body) in [
            ("a**b**c", ""),
            ("a**b**c", "x"),
            ("a*", "## H"),
            (" a*", "x"),
        ] {
            let sop = authoring_sop(vec![step_with(1, title, body), step_with(2, "Z", "z")]);
            let blocking = validate_sop_strict(&sop).blocking;
            assert!(
                blocking.iter().any(|b| b.starts_with("Step 1: `title`")),
                "{title:?} {body:?}: {blocking:?}"
            );
            assert!(save_existing_sop_typed(dir.path(), &sop).is_err());
            assert_eq!(authoring_files(dir.path()), before, "{title:?} {body:?}");
        }
    }

    /// A small deterministic generator (splitmix64): no new dependency, and
    /// a failure reproduces from the seed and case number in its message.
    struct Gen(u64);

    impl Gen {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap()
        }

        fn chance(&mut self, one_in: usize) -> bool {
            self.below(one_in) == 0
        }

        fn text(&mut self) -> String {
            // Awkward values: empty and blank strings, leading and
            // trailing spaces, colons, backticks, values beginning with `- `,
            // `#`, or a number and a dot, text that looks like another key,
            // `>` and `;`, `*`, multi-byte text; and sometimes a line break.
            const AWKWARD: &[&str] = &[
                "",
                " ",
                "x",
                " x",
                "x ",
                " both ends ",
                ":",
                "a: b",
                "`code`",
                "- x",
                "- tools: t",
                "- - policy: p",
                "# h",
                "## H",
                "## Steps",
                "1. b",
                "12. b",
                "tools: t",
                "policy: p",
                "with: {}",
                ">",
                "a>b",
                "x > 1",
                ";",
                "a;b",
                ",",
                "a,b",
                "*",
                "**",
                "***",
                "a*",
                "*a",
                "a**b",
                "**a**b",
                "日本語 — ü",
                "é\u{2028}x",
                "\tx",
                "x\r",
            ];
            const LINE_BROKEN: &[&str] = &["a\nb", "x\n", "\nx", "a\n- agent: b", "a\n2. **B**"];
            if self.chance(12) {
                LINE_BROKEN[self.below(LINE_BROKEN.len())].to_string()
            } else {
                AWKWARD[self.below(AWKWARD.len())].to_string()
            }
        }

        fn non_blank_text(&mut self) -> String {
            loop {
                let text = self.text();
                if !text.trim().is_empty() {
                    return text;
                }
            }
        }

        fn optional_text(&mut self) -> Option<String> {
            self.chance(2).then(|| self.text())
        }

        fn list(&mut self) -> Vec<String> {
            (0..self.below(3)).map(|_| self.text()).collect()
        }

        fn sop(&mut self) -> Sop {
            let count = 1 + u32::try_from(self.below(3)).unwrap();
            let steps = (1..=count).map(|n| self.step(n, count)).collect();
            let mut sop = authoring_sop(steps);
            if sop.steps.iter().any(|s| s.decide.is_some()) {
                sop.decision = Some(serde_json::from_value(json!({"model": "triage"})).unwrap());
            }
            sop
        }

        fn step(&mut self, number: u32, count: u32) -> SopStep {
            let target = |g: &mut Self| 1 + u32::try_from(g.below(count as usize)).unwrap();
            let mut body = (0..self.below(4))
                .map(|_| self.text())
                .collect::<Vec<_>>()
                .join("\n");
            if self.chance(6) {
                body.insert(0, '\n');
            }
            if self.chance(6) {
                body.push('\n');
            }
            let object = json!({"type": "object"});
            SopStep {
                number,
                title: self.non_blank_text(),
                body,
                suggested_tools: self.list(),
                requires_confirmation: self.chance(4),
                kind: if self.chance(3) {
                    SopStepKind::Checkpoint
                } else {
                    SopStepKind::Execute
                },
                schema: self.chance(4).then(|| StepSchema {
                    input: self.chance(2).then(|| object.clone()),
                    output: self.chance(2).then(|| object.clone()),
                }),
                scope: self.chance(4).then(|| StepToolScope {
                    allow: self.chance(2).then(|| self.list()),
                    deny: self.list(),
                }),
                routing: StepRouting {
                    when: self.optional_text(),
                    next: self.chance(4).then(|| target(self)),
                    terminal: self.chance(5),
                    depends_on: if number > 1 && self.chance(4) {
                        vec![1]
                    } else {
                        Vec::new()
                    },
                    switch: (0..self.below(3))
                        .map(|_| SwitchRule {
                            name: self.text(),
                            when: self.optional_text(),
                            goto: Some(target(self)),
                        })
                        .collect(),
                },
                on_failure: match self.below(3) {
                    0 => StepFailure::Fail,
                    1 => StepFailure::Retry { max: 2 },
                    _ => StepFailure::Goto { step: target(self) },
                },
                mode: self.chance(4).then_some(SopExecutionMode::StepByStep),
                calls: (0..self.below(2))
                    .map(|_| PlannedToolCall {
                        tool: self.non_blank_text(),
                        args: json!({"k": self.text()}),
                        pinned: match self.below(6) {
                            0 => Some(serde_json::Value::Null),
                            1 | 2 => Some(json!({"ok": true})),
                            _ => None,
                        },
                    })
                    .collect(),
                pos: None,
                agent: self.optional_text(),
                capability: None,
                capability_input: None,
                policy: self.optional_text(),
                gate_prompt: self.optional_text(),
                edit: self.optional_text(),
                // `decide` needs a non-blank question; only the last step
                // asks one, so `depends_on: [1]` never waits on a skippable
                // part.
                decide: (number == count && count > 1 && self.chance(4))
                    .then(|| self.non_blank_text()),
                unless_decided: None,
            }
        }
    }

    /// The round-trip property, over generated procedures: every
    /// strict save either loads back as saved (up to the whitespace SOP.md
    /// does not keep) or is refused for SOP.md, and it is refused for SOP.md
    /// exactly when SOP.md cannot hold one of its steps.
    #[test]
    fn generated_saves_load_back_as_saved_or_are_refused() {
        let mut generator = Gen(0x5EED_0001);
        let (mut accepted, mut refused) = (0usize, 0usize);
        for case in 0..20_000 {
            let sop = generator.sop();
            let blocking = validate_sop_strict(&sop).blocking;
            let refused_for_md = blocking.iter().any(|b| b.contains("SOP.md"));
            let holdable = sop.steps.iter().all(sop_md_can_hold);
            assert_eq!(
                refused_for_md, !holdable,
                "case {case}: refused for SOP.md must mean SOP.md cannot hold it\n\
                 steps: {:#?}\nblocking: {blocking:?}",
                sop.steps
            );
            if blocking.is_empty() {
                accepted += 1;
                let reloaded = parse_steps(&render_steps(&sop.steps));
                assert_eq!(
                    md_normal_forms(&reloaded),
                    md_normal_forms(&sop.steps),
                    "case {case}: an accepted save must load back as saved\nSOP.md:\n{}",
                    render_steps(&sop.steps)
                );
            } else if refused_for_md {
                refused += 1;
            }
        }
        assert!(
            accepted > 1_000 && refused > 1_000,
            "the generator must exercise both outcomes: {accepted} accepted, {refused} refused"
        );
    }

    /// The same property through the files: an accepted save loads back as
    /// saved from disk, and a refused one writes nothing.
    #[test]
    fn generated_saves_through_the_files_load_back_or_write_nothing() {
        let mut generator = Gen(0xF11E_0002);
        let dir = tempfile::tempdir().unwrap();
        let mut accepted = 0usize;
        for case in 0..300 {
            let sop = generator.sop();
            let root = dir.path().join(case.to_string());
            match save_sop(&root, &sop) {
                Ok(()) => {
                    accepted += 1;
                    let loaded = load_sop_by_name(&root, "authoring", SopExecutionMode::Supervised)
                        .unwrap_or_else(|e| panic!("case {case}: {e}"));
                    assert_eq!(
                        md_normal_forms(&loaded.steps),
                        md_normal_forms(&sop.steps),
                        "case {case}"
                    );
                }
                Err(_) => assert!(!root.join("authoring").exists(), "case {case}"),
            }
        }
        assert!(accepted > 20, "{accepted} accepted");
    }

    /// SOP.md as written, and the SHA-256 of SOP.toml as written, for each of
    /// `byte_pinned_sops`, recorded from the writer before the reload check
    /// was added.
    const BYTE_PINS: &[(&str, &str)] = &[
        (
            "## Steps\n\n1. **Check** - Do it.\n",
            "0fe6494af8f7404fa9d9de45dd71f42f2604484b786fe0c88a8b82a47aeb5377",
        ),
        (
            "## Steps\n\n1. **Gate** - Confirm the release.\nCheck the changelog first.\n   - tools: read_file, shell\n   - allow-tools: fs\n   - deny-tools: shell\n   - requires_confirmation: true\n   - kind: checkpoint\n   - input: {\"required\":[\"version\"],\"type\":\"object\"}\n   - output: {\"type\":\"object\"}\n   - when: $.event.ok == true\n   - switch: ship>$.event.ship>2; hold>>3\n   - on_failure: retry: 2\n   - mode: step_by_step\n   - agent: release_bot\n   - policy: prod\n   - prompt: Ship {{version}} to production?\n   - edit: body\n   - call: {\"tool\":\"http_request\",\"args\":{\"url\":\"https://example.com\"},\"pinned\":{\"status\":200}}\n2. **Status** - Check the repository.\n   - kind: capability\n   - capability: git.status\n   - with: {\"require_clean\":true}\n   - next: 4\n   - depends_on: 1\n   - on_failure: goto: 1\n3. **Hold** - Draft a scope comment.\n   - terminal: true\n   - decide: Does this add a feature outside the roadmap?\n4. **Review** - Review the change.\n   - unless_decided: 3\n",
            "54e44f6f770b2dbf80e6bdcf7324de62946d35b676fb9fe52c8e461ca37afd7e",
        ),
        (
            "## Steps\n\n1. **Collect** - 2. the first line may look like a list item\nGather context.\n- open the ticket\n- Input: a capitalised key is text\n-tools: no space after the dash is text\n1) read the log\n# a level-one heading\n### a level-three heading\n   - tools: read_file, shell\n2. **Plain title without bold**\n   - kind: capability\n   - capability: git.status\n   - with: {\"require_clean\":true}\n3. **Gate**\n   - kind: checkpoint\n   - policy: prod\n   - prompt: Ship {{version}}?\n   - edit: body\n",
            "56245f1dac91219fd2fccbcebfb3e70851576e3ce497429cbfed3148d175bcd8",
        ),
        (
            "## Steps\n\n1. **Alpha**\n2. **Beta**\n   - terminal: true\n3. **Gamma**\n",
            "7a98060c01d7015937eb1ed059da60cf9ba031d44a4ee12790e3c87031a69da8",
        ),
        (
            "## Steps\n\n1. **A** - First line.\n\n   Second line, indented.\n\n\n2. **B** - \n\nStarts after blank lines.\n3. **C** -   \n  \n",
            "5124d817e7c7544c9ab1ed34ada5155974f1d09e79db000e447b81f7b922b518",
        ),
        (
            "## Steps\n\n1. ** Spaced ** - x\n2. **a*b** - y\n3. **日本語 — ü** - z\n4. ***Urgent** - w\n",
            "a3c8b15c9fa32793fe632d70fa7dcd61588ca8d3e00db83e9e60fbc7c36bef55",
        ),
        (
            "## Steps\n\n1. **Route** - Pick a branch.\n   - when: $.x == 1\n   - switch: ok>$.ok == true>3; fallback>>2\n2. **Fallback** - Handle it.\n   - next: 3\n   - depends_on: 1\n3. **Finish** - Wrap up.\n   - terminal: true\n",
            "3a0ae3c9858f400fb20c3fa7048536d5540640bc65c8c0796afc9b667f05951e",
        ),
        (
            "## Steps\n\n1. **Gate** - - leading dash line\nsecond line\n   - kind: checkpoint\n   - policy:  prod \n   - prompt:   Ship?  \n   - edit:  body \n2. **Heading first** - ## not a heading on the first line\n   - agent:  bot \n",
            "c171bfd09eda490859f14f44539307b5af434c685f531d3f842c93841c0e78bf",
        ),
        (
            "## Steps\n\n1. **Tools** - t\n   - tools:  read_file , shell\n   - allow-tools: \n   - deny-tools: net\n2. **Scoped** - u\n   - allow-tools: fs, git\n",
            "73e7b9a1b3d378f7a8fa3d2f88c1e3d9d21b6fa5ae8db4db43051590e0bb14b4",
        ),
        (
            "## Steps\n\n1. **Fetch** - Fetch it.\n   - input: {\"type\":\"object\"}\n   - output: {\"type\":\"object\"}\n   - on_failure: retry: 3\n   - mode: step_by_step\n   - call: {\"tool\":\"http_request\",\"args\":{\"n\":3,\"url\":\"https://example.com\"},\"pinned\":{\"ok\":true}}\n2. **Again** - Retry path.\n   - on_failure: goto: 1\n",
            "6d0bed5ca19309b451b294c847faa9b75d23747fa3424347e8a7663de45f186d",
        ),
        (
            "## Steps\n\n1. **Tricky** - 1. first line looks like a list item\n# level one\n### level three\n- not a key\n-tools: no space\n1) paren\n- Input: capitalised\n",
            "15f8408a368dc443ec348268eb45961fd27368031d3a539f4a14b7962cb7100d",
        ),
        (
            "## Steps\n\n1. **Status** - Check the repository.\n   - requires_confirmation: true\n   - kind: capability\n   - capability: git.status\n   - with: {\"require_clean\":true}\n",
            "997f99b2c6f7c08e0fa3d8e72001c4a6ac5dbf855ccdd9448185136129ef9dca",
        ),
    ];

    /// A procedure that already saved and loaded back as saved is written
    /// byte for byte as before: the reload-and-compare check and the
    /// alternative forms only come into play when the usual form would not
    /// load back.
    #[test]
    fn saves_that_already_loaded_back_write_the_same_bytes() {
        use sha2::{Digest as _, Sha256};
        let sops = byte_pinned_sops();
        assert_eq!(sops.len(), BYTE_PINS.len());
        for (case, (sop, (md, toml_sha256))) in sops.iter().zip(BYTE_PINS).enumerate() {
            let dir = tempfile::tempdir().unwrap();
            save_sop(dir.path(), sop).unwrap_or_else(|e| panic!("procedure {case}: {e}"));
            let (toml, written_md) = authoring_files(dir.path());
            assert_eq!(
                String::from_utf8(written_md).unwrap(),
                *md,
                "procedure {case}: SOP.md"
            );
            assert_eq!(
                hex::encode(Sha256::digest(toml)),
                *toml_sha256,
                "procedure {case}: SOP.toml"
            );
            let loaded =
                load_sop_by_name(dir.path(), "authoring", SopExecutionMode::Supervised).unwrap();
            assert_eq!(
                md_normal_forms(&loaded.steps),
                md_normal_forms(&sop.steps),
                "procedure {case}"
            );
        }
    }

    const HAND_WRITTEN_SOP_MD: &str = r#"
## Steps

1. **Collect** - 2. the first line may look like a list item
   Gather context.
   - open the ticket
   - Input: a capitalised key is text
   -tools: no space after the dash is text
   1) read the log
   # a level-one heading
   ### a level-three heading
   - tools: read_file, shell
2. Plain title without bold
   - kind: capability
   - capability: git.status
   - with: { require_clean = true }
3. **Gate**
   - kind: approval
   - policy: prod
   - prompt: Ship {{version}}?
   - edit: body

## Notes
Not part of any step.
"#;

    /// Twelve procedures that saved and loaded back as saved before strict
    /// saves compared the reloaded steps, chosen to cover every kind of value
    /// the writer emits.
    fn byte_pinned_sops() -> Vec<Sop> {
        let mut sops = Vec::new();

        // 1. One plain step.
        sops.push(authoring_sop(vec![step_with(1, "Check", "Do it.")]));

        // 2. Every field set somewhere, with a decision model and a position.
        let mut steps = every_field_steps();
        steps[1].pos = Some(types::StepPos { x: 120.5, y: -8.0 });
        let mut sop = authoring_sop(steps);
        sop.decision = Some(serde_json::from_value(json!({"model": "triage"})).unwrap());
        sops.push(sop);

        // 3. A hand-written SOP.md, loaded and saved back.
        sops.push(authoring_sop(parse_steps(HAND_WRITTEN_SOP_MD)));

        // 4. Titles with no body; a terminal step in the middle.
        let mut beta = step_with(2, "Beta", "");
        beta.routing.terminal = true;
        sops.push(authoring_sop(vec![
            step_with(1, "Alpha", ""),
            beta,
            step_with(3, "Gamma", ""),
        ]));

        // 5. Blank lines, indentation and trailing line breaks in bodies.
        sops.push(authoring_sop(vec![
            step_with(1, "A", "First line.\n\n   Second line, indented.\n\n"),
            step_with(2, "B", "\n\nStarts after blank lines."),
            step_with(3, "C", "  \n  "),
        ]));

        // 6. Titles with spaces, a lone `*`, a leading `*`, multi-byte text.
        sops.push(authoring_sop(vec![
            step_with(1, " Spaced ", "x"),
            step_with(2, "a*b", "y"),
            step_with(3, "日本語 — ü", "z"),
            step_with(4, "*Urgent", "w"),
        ]));

        // 7. Routing: a guard, switch ports, next, depends_on, terminal.
        let mut route = step_with(1, "Route", "Pick a branch.");
        route.routing.when = Some("$.x == 1".into());
        route.routing.switch = vec![
            SwitchRule {
                name: "ok".into(),
                when: Some("$.ok == true".into()),
                goto: Some(3),
            },
            SwitchRule {
                name: "fallback".into(),
                when: None,
                goto: Some(2),
            },
        ];
        let mut fallback = step_with(2, "Fallback", "Handle it.");
        fallback.routing.next = Some(3);
        fallback.routing.depends_on = vec![1];
        let mut finish = step_with(3, "Finish", "Wrap up.");
        finish.routing.terminal = true;
        sops.push(authoring_sop(vec![route, fallback, finish]));

        // 8. Surrounding spaces in values; first body lines that would be
        //    structure on a line of their own.
        let mut gate = step_with(1, "Gate", "- leading dash line\nsecond line");
        gate.kind = SopStepKind::Checkpoint;
        gate.policy = Some(" prod ".into());
        gate.gate_prompt = Some("  Ship?  ".into());
        gate.edit = Some(" body ".into());
        let mut heading = step_with(2, "Heading first", "## not a heading on the first line");
        heading.agent = Some(" bot ".into());
        sops.push(authoring_sop(vec![gate, heading]));

        // 9. Tool lists, an empty allow-list, a deny-list.
        let mut tools = step_with(1, "Tools", "t");
        tools.suggested_tools = vec![" read_file ".into(), "shell".into()];
        tools.scope = Some(StepToolScope {
            allow: Some(Vec::new()),
            deny: vec!["net".into()],
        });
        let mut scoped = step_with(2, "Scoped", "u");
        scoped.scope = Some(StepToolScope {
            allow: Some(vec!["fs".into(), "git".into()]),
            deny: Vec::new(),
        });
        sops.push(authoring_sop(vec![tools, scoped]));

        // 10. Planned calls, schemas, a mode, failure handling.
        let mut fetch = step_with(1, "Fetch", "Fetch it.");
        fetch.calls = vec![PlannedToolCall {
            tool: "http_request".into(),
            args: json!({"url": "https://example.com", "n": 3}),
            pinned: Some(json!({"ok": true})),
        }];
        fetch.schema = Some(StepSchema {
            input: Some(json!({"type": "object"})),
            output: Some(json!({"type": "object"})),
        });
        fetch.mode = Some(SopExecutionMode::StepByStep);
        fetch.on_failure = StepFailure::Retry { max: 3 };
        let mut again = step_with(2, "Again", "Retry path.");
        again.on_failure = StepFailure::Goto { step: 1 };
        sops.push(authoring_sop(vec![fetch, again]));

        // 11. Later body lines that look like Markdown but are not structure.
        sops.push(authoring_sop(vec![step_with(
            1,
            "Tricky",
            "1. first line looks like a list item\n# level one\n### level three\n\
             - not a key\n-tools: no space\n1) paren\n- Input: capitalised",
        )]));

        // 12. A confirmed capability step.
        let mut status = step_with(1, "Status", "Check the repository.");
        status.kind = SopStepKind::Capability;
        status.capability = Some("git.status".into());
        status.capability_input = Some(json!({"require_clean": true}));
        status.requires_confirmation = true;
        sops.push(authoring_sop(vec![status]));

        sops
    }
}

#[cfg(test)]
mod loop_closeout_tests;

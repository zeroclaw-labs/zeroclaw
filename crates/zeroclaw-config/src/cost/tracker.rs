use super::types::{
    AgentCostStats, BudgetCheck, ConversationCostStats, CostRecord, CostSummary, ModelSpend,
    ModelStats, PeriodModelCosts, TokenUsage, UsagePeriod,
};
use crate::schema::CostConfig;
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, NaiveDate, Utc};
use parking_lot::{Mutex, MutexGuard, RwLock};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Process-local subtree accounting for one hop of a delegation chain.
///
/// Single source of truth: the durable ledger remains the source of truth
/// for every alias's own daily spend, which budget checks read per alias;
/// the descendant accumulator holds only what THIS delegation chain's
/// descendants recorded during this process lifetime. It exists because
/// descendants attribute their ledger records to their own alias, not the
/// ancestor's, so an ancestor's per-alias daily total alone cannot see
/// them. Descendant accounting is per process lifetime and per UTC day:
/// each record lands in the accumulator under the UTC day of its own
/// timestamp, the same day the ledger's daily aggregates fold that row
/// into, so the accumulator rolls over with the ledger's daily totals at
/// UTC midnight instead of carrying one day's descendant spend into the
/// next day's ceiling check. A daemon restart therefore forgets
/// descendant spend while every alias's own ledger total persists.
///
/// Shared by `Arc` into the budget scopes of the whole chain: the entry's
/// owning scope checks it in `check_budget`, and every descendant tracker
/// recording under an inherited chain adds its recorded cost to the
/// accumulator. A descendant recording under an alias that also appears
/// as an ancestor entry (a chain that revisits an agent) does not add to
/// that entry: the ancestor's check already reads the row through its
/// alias's ledger total.
pub struct SubtreeSpend {
    alias: String,
    daily_ceiling_usd: f64,
    descendant_spend: Mutex<DescendantSpend>,
}

/// One UTC day's worth of descendant spend in a [`SubtreeSpend`] entry.
/// The stored total counts toward `day`'s ceiling check only: reads for
/// any other day see zero, so a stale day's spend never leaks into
/// another day's check. `day` is `None` until the first record opens the
/// slot: the entry is created when its tracker is derived, not when its
/// first descendant spend arrives, so an unopened slot must not behave
/// as if the derivation day had already accumulated spend (a record
/// stamped before the derivation would otherwise be dropped as older
/// than a day that never opened).
#[derive(Clone, Copy)]
struct DescendantSpend {
    day: Option<NaiveDate>,
    usd: f64,
}

impl SubtreeSpend {
    fn new(alias: &str, daily_ceiling_usd: f64) -> Self {
        Self {
            alias: alias.to_string(),
            daily_ceiling_usd,
            descendant_spend: Mutex::new(DescendantSpend {
                day: None,
                usd: 0.0,
            }),
        }
    }

    /// Descendant spend counted toward `day`'s ceiling check: the stored
    /// total when the stored day is `day`, zero for any other day. Read
    /// only, so a reader on a stale day just sees zero and never disturbs
    /// the stored slot.
    fn descendants_usd_for(&self, day: NaiveDate) -> f64 {
        let spend = *self.descendant_spend.lock();
        if spend.day == Some(day) {
            spend.usd
        } else {
            0.0
        }
    }

    /// Add `cost_usd` of descendant spend to `day`'s total. The first
    /// record opens the slot on its own day. After a day is open, a
    /// record for a NEWER day (the UTC rollover) resets the stored slot
    /// to `day` at zero first, so each UTC day starts from zero exactly
    /// like the ledger's daily aggregates; a record for the SAME day
    /// adds into that day's total; and a record for an OLDER day is
    /// dropped: the slot was already opened by a newer record (a usage
    /// stamped just before UTC midnight can be persisted just after
    /// another record already opened the new day), and resetting the
    /// slot back to the older day would lose the new day's accumulated
    /// spend at the next add. The older day's ceiling checks are over,
    /// and its ledger row still lands on its own day either way, so
    /// nothing else needs the stale amount.
    fn add_descendant_spend(&self, day: NaiveDate, cost_usd: f64) {
        let mut spend = self.descendant_spend.lock();
        if spend.day.is_none_or(|stored| stored < day) {
            *spend = DescendantSpend {
                day: Some(day),
                usd: 0.0,
            };
        }
        if spend.day == Some(day) {
            spend.usd += cost_usd;
        }
    }
}

/// Budget scope a derived tracker enforces its substituted daily limit
/// against. Private to the cost module: the shared ledger stays the source
/// of truth either way; the scope only chooses which total the substituted
/// daily limit compares against.
enum BudgetScope {
    /// Compare the substituted daily limit against the shared process-wide
    /// daily total (previous derived-tracker behavior).
    Shared,
    /// Compare the shared process-wide daily total against the global daily
    /// limit tightened by this per-hop ceiling
    /// (`config.daily_limit_usd.min(daily_ceiling_usd)`, read live each
    /// check). This is the `track_per_agent = false` degrade: per-alias
    /// daily totals cannot exist, so the per-hop ceiling can only tighten
    /// the shared check. No subtree chain rides on this scope: chains only
    /// apply to per-agent scopes, and the shared cap stays shared.
    SharedCapped { daily_ceiling_usd: f64 },
    /// Compare the named agent's OWN daily spend against this ceiling, so a
    /// per-profile cost ceiling means that agent's usage for the day. The
    /// shared daily/monthly limits still apply to the shared totals on top.
    /// `own` is this hop's subtree entry; `inherited` is the delegation
    /// chain's ancestor entries (nearest first), so a delegated descendant's
    /// spend also counts against every ancestor's ceiling. Chains only
    /// exist on per-agent scopes; the shared-cap degrade stays shared.
    Agent {
        own: Arc<SubtreeSpend>,
        inherited: Vec<Arc<SubtreeSpend>>,
    },
}

/// Where a tracker reads the two mutable mode flags that decide whether
/// it enforces and records at all (`enabled`) and whether its recorded
/// rows carry an agent alias (`track_per_agent`). Split from the limits
/// on purpose: the limits (`daily_limit_usd`, `monthly_limit_usd`,
/// `warn_at_percent`) always come from the live config handle, while the
/// mode is decided once for a derived tracker so a running delegation's
/// checks and records cannot be desynchronized by a mid-run reload.
#[derive(Clone, Copy)]
enum EnforcementMode {
    /// Read both flags from the live config on every use. The
    /// process-global tracker is live: an operator reload applies to its
    /// next check and its next record.
    Live,
    /// Both flags frozen for the derived tracker's whole lifetime:
    /// captured from the live config when deriving from a live base (the
    /// process-global tracker), and inherited verbatim from an
    /// already-frozen base, so the mode is fixed at the ROOT delegation
    /// of a tree and every nested hop of that tree derives with the same
    /// pair. A delegation that started scoped keeps checking and
    /// recording under the mode it started with, and one that started
    /// dropping aliases keeps dropping them, for the delegation's whole
    /// lifetime.
    Frozen {
        enabled: bool,
        track_per_agent: bool,
    },
}

pub struct CostTracker {
    /// Live cost policy. This is hot-swapped on config reload so budget checks
    /// see new global limits without rebuilding the tracker.
    config: Arc<RwLock<CostConfig>>,
    /// Durable JSONL ledger plus cached day/month aggregates for that ledger.
    storage: Arc<Mutex<CostStorage>>,
    /// Process-local tracker session id used to group records emitted by this
    /// daemon lifetime.
    session_id: String,
    /// Per-daemon-lifetime aggregates keyed by `Option<agent_alias>`,
    /// replacing the unbounded per-turn `Vec<CostRecord>`.
    session_totals: Arc<Mutex<HashMap<Option<String>, AgentTotals>>>,
    /// Which total the substituted daily limit compares against. The global
    /// tracker always enforces `Shared`; only derived trackers can carry an
    /// agent-scoped ceiling.
    budget_scope: BudgetScope,
    /// Where the enforcement mode comes from. The mode flags (`enabled`,
    /// `track_per_agent`) decide whether this tracker enforces and records
    /// at all and whether recorded rows carry an agent alias; the limits
    /// (`daily_limit_usd`, `monthly_limit_usd`, `warn_at_percent`) always
    /// come from the live config handle. The global tracker reads the mode
    /// live as well; every derived tracker freezes it at derivation so a
    /// delegation's checks and records keep agreeing for its whole
    /// lifetime.
    enforcement_mode: EnforcementMode,
}

/// Cheap process-local totals for one optional agent attribution bucket.
/// This never replaces the persisted ledger. It only avoids rereading JSONL for
/// current-session summary fields while the daemon is alive.
#[derive(Default, Clone, Copy)]
struct AgentTotals {
    /// USD total accumulated in this process for the bucket.
    cost_usd: f64,
    /// Token total accumulated in this process for the bucket.
    total_tokens: u64,
    /// Number of usage records accumulated in this process for the bucket.
    request_count: u64,
}

impl AgentTotals {
    fn record(&mut self, cost_usd: f64, total_tokens: u64) {
        self.cost_usd += cost_usd;
        self.total_tokens = self.total_tokens.saturating_add(total_tokens);
        self.request_count = self.request_count.saturating_add(1);
    }
}

/// Only the attempt recorder knows whether the adapter reported zero or
/// omitted the counter. Existing tracker callers supply normalized usage.
#[derive(Default)]
struct LedgerContext {
    conversation_id: Option<String>,
    cached_input_tokens_reported: Option<bool>,
}

// Ledger-only metadata preserves whether the adapter reported cache reads.
#[derive(serde::Serialize)]
struct LedgerRow<'a> {
    #[serde(flatten)]
    record: &'a CostRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    cached_input_tokens_reported: Option<bool>,
}

/// Dashboard projection; keep the public normalized record and stats types unchanged.
#[derive(Debug, Default, serde::Serialize)]
pub struct ConversationUsageReport {
    #[serde(flatten)]
    pub stats: ConversationCostStats,
    /// Input tokens in requests with an observed cache-read count, including zero.
    pub cache_reported_input_tokens: u64,
    /// Sum over reporting requests only. Never added to output, total or spend.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    pub reasoning_request_count: usize,
}

/// Mirror `CostRecord` at the ledger boundary. Deserialize the nested usage
/// directly: flattening here would buffer every record under the storage lock.
#[derive(serde::Deserialize)]
struct ConversationRow {
    id: String,
    usage: TokenUsage,
    session_id: String,
    conversation_id: Option<String>,
    agent_alias: Option<String>,
    #[serde(rename = "goal_task_id", alias = "task_id")]
    task_id: Option<String>,
    #[serde(default)]
    provider_ref: Option<String>,
    // A non-boolean extension must not make an otherwise readable cost disappear.
    #[serde(default)]
    cached_input_tokens_reported: serde_json::Value,
}

impl ConversationRow {
    fn into_record(self) -> CostRecord {
        CostRecord {
            id: self.id,
            usage: self.usage,
            session_id: self.session_id,
            conversation_id: self.conversation_id,
            agent_alias: self.agent_alias,
            task_id: self.task_id,
            provider_ref: self.provider_ref,
        }
    }
}

impl CostTracker {
    /// Create a new cost tracker.
    pub fn new(config: CostConfig, workspace_dir: &Path) -> Result<Self> {
        let storage_path = resolve_storage_path(workspace_dir)?;
        let storage = CostStorage::new(&storage_path).with_context(|| {
            format!("Failed to open cost storage at {}", storage_path.display())
        })?;

        Ok(Self {
            config: Arc::new(RwLock::new(config)),
            storage: Arc::new(Mutex::new(storage)),
            session_id: uuid::Uuid::new_v4().to_string(),
            session_totals: Arc::new(Mutex::new(HashMap::new())),
            budget_scope: BudgetScope::Shared,
            enforcement_mode: EnforcementMode::Live,
        })
    }

    fn config_snapshot(&self) -> CostConfig {
        self.config.read().clone()
    }

    pub fn config(&self) -> CostConfig {
        self.config_snapshot()
    }

    /// Whether this tracker enforces and records spend. The
    /// process-global tracker reads the live config, so a reload applies
    /// at its next check; a derived tracker reports the mode frozen at
    /// derivation time, matching what its checks and records actually
    /// honor for the delegation's whole lifetime.
    pub fn is_enabled(&self) -> bool {
        self.mode().0
    }

    /// The effective `(enabled, track_per_agent)` pair for this tracker,
    /// as the runtime reads it when deciding how a delegated sub-loop is
    /// scoped: the process-global tracker reports the live pair, and a
    /// derived tracker the pair frozen at derivation (for a nested hop,
    /// inherited from its delegating parent). Exposed as a plain pair
    /// rather than the mode itself so the public surface stays two
    /// booleans.
    pub fn enforcement_flags(&self) -> (bool, bool) {
        self.mode()
    }

    /// Hot-swap config so reloaded budget limits apply without a restart.
    pub fn update_config(&self, config: CostConfig) {
        *self.config.write() = config;
    }

    /// Derive an ephemeral tracker whose budget checks read only the
    /// shared process-wide daily and monthly totals against the global
    /// limits (read live each check), with no per-agent ceiling and no
    /// subtree chain: the frozen-mode equivalent of the global tracker.
    /// An independent nested delegation with no per-hop ceiling (`0` =
    /// inherit the global limit) uses this so the target runs under the
    /// shared global limits instead of its delegating parent's
    /// agent-scoped tracker, while the enforcement mode stays frozen
    /// from the base exactly as for every other derived tracker.
    pub fn derived_shared(&self) -> Self {
        self.derived_with_scope(BudgetScope::Shared)
    }

    /// Derive an ephemeral tracker whose shared daily check uses the base
    /// tracker's global daily limit tightened by `daily_ceiling_usd`
    /// (`config.daily_limit_usd.min(daily_ceiling_usd)`, read live each
    /// check). Delegated sub-loops use this when
    /// `[cost].track_per_agent` is false: per-alias daily totals cannot
    /// exist, so the per-hop ceiling can only tighten the shared check, and
    /// their recorded spend lands on the same durable ledger as every other
    /// path. The captured `track_per_agent = false` is frozen for the
    /// derived tracker's lifetime, so a mid-run reload enabling per-agent
    /// attribution does not start attributing this delegation's rows
    /// halfway through a run. The derived tracker is never registered as
    /// the process-global one; it lives only as long as the delegation
    /// that created it.
    pub fn derived_shared_capped(&self, daily_ceiling_usd: f64) -> Self {
        self.derived_with_scope(BudgetScope::SharedCapped { daily_ceiling_usd })
    }

    /// Derive an ephemeral tracker whose `daily_ceiling_usd` is compared
    /// against `agent_alias`'s OWN daily spend on the shared ledger, so a
    /// per-profile cost ceiling means that agent's usage for the day. The
    /// tracker's own shared daily and monthly limits still apply to the
    /// shared totals on top, so the derived tracker can only ever be
    /// stricter than the base tracker, never looser. The scope kind and
    /// the enforcement mode (`enabled`, `track_per_agent`, captured at
    /// derivation) are fixed for the derived tracker's lifetime; the
    /// limits themselves are read live from the base tracker's shared
    /// config handle, so config reloads apply at the next `check_budget`.
    pub fn derived_for_agent(&self, agent_alias: &str, daily_ceiling_usd: f64) -> Self {
        self.derived_for_agent_in_chain(agent_alias, daily_ceiling_usd, Vec::new())
    }

    /// `derived_for_agent` with an inherited delegation chain: `inherited`
    /// carries the ancestor subtree entries (nearest first) collected with
    /// [`Self::subtree_chain_for_children`] on the delegating parent's
    /// tracker. Budget checks through the derived tracker then also count
    /// this agent's spend against every ancestor's per-hop ceiling, and
    /// usage recorded through it accumulates into each ancestor entry's
    /// descendant total. Chains only apply to per-agent scopes.
    /// The scope kind and the enforcement mode (`enabled`,
    /// `track_per_agent`, captured at derivation) are fixed for the
    /// derived tracker's lifetime; the limits themselves are read live
    /// from the base tracker's shared config handle, so config reloads
    /// apply at the next `check_budget`.
    pub fn derived_for_agent_in_chain(
        &self,
        agent_alias: &str,
        daily_ceiling_usd: f64,
        inherited: Vec<Arc<SubtreeSpend>>,
    ) -> Self {
        self.derived_with_scope(BudgetScope::Agent {
            own: Arc::new(SubtreeSpend::new(agent_alias, daily_ceiling_usd)),
            inherited,
        })
    }

    /// The subtree entries a delegation FROM this tracker's agent passes to
    /// the child's budget scope: this agent's own entry first, then the
    /// inherited ancestor chain (nearest first). Empty when this tracker is
    /// not agent-scoped, so unscoped and shared-cap delegations carry no
    /// chain. Delegation plumbing calls this on the tracker of the loop a
    /// delegated sub-agent runs under when building that sub-agent's own
    /// delegate tool.
    pub fn subtree_chain_for_children(&self) -> Vec<Arc<SubtreeSpend>> {
        match &self.budget_scope {
            BudgetScope::Agent { own, inherited } => {
                let mut chain = Vec::with_capacity(inherited.len() + 1);
                chain.push(Arc::clone(own));
                chain.extend(inherited.iter().cloned());
                chain
            }
            BudgetScope::Shared | BudgetScope::SharedCapped { .. } => Vec::new(),
        }
    }

    fn derived_with_scope(&self, budget_scope: BudgetScope) -> Self {
        // Two sources of truth, split on purpose. The config handle is
        // shared, not snapshotted: a derived tracker sees every config
        // reload the base tracker sees (`update_config` writes the one
        // live `CostConfig`), so an operator lowering `daily_limit_usd`
        // mid-delegation binds the delegate's next `check_budget`. The
        // enforcement MODE is frozen instead, and where the frozen pair
        // comes from depends on the base: deriving from a LIVE base (the
        // process-global tracker, the root of a delegation tree)
        // captures `enabled` and `track_per_agent` from the config here,
        // because whether a delegation enforces at all and how its rows
        // are attributed are decisions taken at delegation start, same
        // as the scope kind fixed by `budget_scope`; deriving from a
        // FROZEN base (any nested hop inside a running delegation)
        // inherits the base's captured pair verbatim, so the mode is
        // fixed at the root of the tree and a mid-run reload of either
        // flag can neither untrack a scoped run, whose spend would then
        // escape every ceiling if tracking were re-enabled, nor start
        // reattributing an unattributed one halfway through a run.
        let enforcement_mode = match self.enforcement_mode {
            EnforcementMode::Live => {
                let (enabled, track_per_agent) = {
                    let config = self.config.read();
                    (config.enabled, config.track_per_agent)
                };
                EnforcementMode::Frozen {
                    enabled,
                    track_per_agent,
                }
            }
            frozen @ EnforcementMode::Frozen { .. } => frozen,
        };
        Self {
            config: Arc::clone(&self.config),
            storage: Arc::clone(&self.storage),
            session_id: self.session_id.clone(),
            session_totals: Arc::clone(&self.session_totals),
            budget_scope,
            enforcement_mode,
        }
    }

    /// The `(enabled, track_per_agent)` pair every enforcement and
    /// attribution decision on this tracker reads: the early return in
    /// `check_budget`, the record path's enabled gate, the alias
    /// stamping, and the ancestor-accumulator gate. A live tracker reads
    /// the pair from the config; a frozen one returns the pair captured
    /// at derivation, so a derived tracker keeps honoring the mode its
    /// delegation started under across later reloads.
    fn mode(&self) -> (bool, bool) {
        match &self.enforcement_mode {
            EnforcementMode::Live => {
                let config = self.config.read();
                (config.enabled, config.track_per_agent)
            }
            EnforcementMode::Frozen {
                enabled,
                track_per_agent,
            } => (*enabled, *track_per_agent),
        }
    }

    /// Get the session ID.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    fn lock_storage(&self) -> MutexGuard<'_, CostStorage> {
        self.storage.lock()
    }

    fn lock_session_totals(&self) -> MutexGuard<'_, HashMap<Option<String>, AgentTotals>> {
        self.session_totals.lock()
    }

    /// Check if a request is within budget.
    pub fn check_budget(&self, estimated_cost_usd: f64) -> Result<BudgetCheck> {
        self.check_budget_at_period(estimated_cost_usd, ReportingPeriod::current())
    }

    /// [`Self::check_budget`] against an injected reporting period, so
    /// tests can drive which UTC day the per-day accounting reads without
    /// waiting for a real midnight rollover.
    fn check_budget_at_period(
        &self,
        estimated_cost_usd: f64,
        period: ReportingPeriod,
    ) -> Result<BudgetCheck> {
        let config = self.config_snapshot();
        let (enabled, _) = self.mode();
        if !enabled {
            return Ok(BudgetCheck::Allowed);
        }

        if !estimated_cost_usd.is_finite() || estimated_cost_usd < 0.0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"estimated_cost_usd": estimated_cost_usd})),
                "cost budget check rejected: estimated cost is not finite or is negative"
            );
            anyhow::bail!("Estimated cost must be a finite, non-negative value");
        }

        let mut storage = self.lock_storage();
        let (daily_cost, monthly_cost) = storage.get_aggregated_costs_at_period(period)?;
        let day = storage.reporting_period().day;

        // Check daily limit (shared). A shared-capped scope tightens the
        // global daily limit by its per-hop ceiling; the global limit is
        // read live from the shared config handle each call, so an operator
        // reload applies to running delegates at their next check.
        let shared_daily_limit = match &self.budget_scope {
            BudgetScope::SharedCapped { daily_ceiling_usd } => {
                config.daily_limit_usd.min(*daily_ceiling_usd)
            }
            BudgetScope::Shared | BudgetScope::Agent { .. } => config.daily_limit_usd,
        };
        let projected_daily = daily_cost + estimated_cost_usd;
        if projected_daily > shared_daily_limit {
            return Ok(BudgetCheck::Exceeded {
                current_usd: daily_cost,
                limit_usd: shared_daily_limit,
                period: UsagePeriod::Day,
                agent_alias: None,
            });
        }

        // Per-agent daily ceiling: when this tracker was derived for a
        // specific agent, its ceiling means THAT agent's own spend for the
        // day, not the shared total, and the ceilings of every delegation
        // ancestor bind on top: a delegated descendant's spend counts
        // against each ancestor's ceiling through the chain's shared
        // subtree entries. The descendant total is read for the check's
        // accounting day, so it rolls over with the ledger's daily totals
        // at UTC midnight. Runs after the shared daily check, so the
        // derived tracker can only be stricter than the base tracker,
        // never looser. Own entry first, then ancestors nearest first, so
        // the nearest violated ceiling wins and names its agent.
        if let Some(exceeded) = self.exceeded_agent_ceiling(&storage, day, estimated_cost_usd) {
            return Ok(exceeded);
        }

        // Check monthly limit
        let projected_monthly = monthly_cost + estimated_cost_usd;
        if projected_monthly > config.monthly_limit_usd {
            return Ok(BudgetCheck::Exceeded {
                current_usd: monthly_cost,
                limit_usd: config.monthly_limit_usd,
                period: UsagePeriod::Month,
                agent_alias: None,
            });
        }

        // Check warning thresholds
        let warn_threshold = f64::from(config.warn_at_percent.min(100)) / 100.0;
        let daily_warn_threshold = config.daily_limit_usd * warn_threshold;
        let monthly_warn_threshold = config.monthly_limit_usd * warn_threshold;

        if projected_daily >= daily_warn_threshold {
            return Ok(BudgetCheck::Warning {
                current_usd: daily_cost,
                limit_usd: config.daily_limit_usd,
                period: UsagePeriod::Day,
            });
        }

        if projected_monthly >= monthly_warn_threshold {
            return Ok(BudgetCheck::Warning {
                current_usd: monthly_cost,
                limit_usd: config.monthly_limit_usd,
                period: UsagePeriod::Month,
            });
        }

        Ok(BudgetCheck::Allowed)
    }

    /// The per-hop and per-agent daily ceilings alone, without the shared
    /// daily and monthly limits that [`Self::check_budget`] checks first.
    /// `Exceeded` names the ceiling the current spend already breaks;
    /// `Allowed` when none does, and always for a tracker that carries no
    /// ceiling (the process-global one and [`Self::derived_shared`]). The
    /// runtime asks this when `[cost.enforcement] mode` lets an exceeded
    /// shared limit through: `check_budget` returns at the first limit it
    /// finds exceeded, so a delegation's own ceiling would otherwise go
    /// unchecked behind an exceeded shared limit.
    pub fn check_ceilings(&self) -> Result<BudgetCheck> {
        let (enabled, _) = self.mode();
        if !enabled {
            return Ok(BudgetCheck::Allowed);
        }
        let mut storage = self.lock_storage();
        let (daily_cost, _) = storage.get_aggregated_costs_at_period(ReportingPeriod::current())?;
        let day = storage.reporting_period().day;
        if let BudgetScope::SharedCapped { daily_ceiling_usd } = &self.budget_scope
            && daily_cost > *daily_ceiling_usd
        {
            return Ok(BudgetCheck::Exceeded {
                current_usd: daily_cost,
                limit_usd: *daily_ceiling_usd,
                period: UsagePeriod::Day,
                agent_alias: None,
            });
        }
        Ok(self
            .exceeded_agent_ceiling(&storage, day, 0.0)
            .unwrap_or(BudgetCheck::Allowed))
    }

    /// The nearest per-agent daily ceiling that `estimated_cost_usd` on top
    /// of today's spend would break, for a tracker derived for an agent:
    /// the agent's own entry first, then its delegation ancestors nearest
    /// first. `None` when no ceiling binds or the scope is not per-agent.
    fn exceeded_agent_ceiling(
        &self,
        storage: &CostStorage,
        day: NaiveDate,
        estimated_cost_usd: f64,
    ) -> Option<BudgetCheck> {
        let BudgetScope::Agent { own, inherited } = &self.budget_scope else {
            return None;
        };
        std::iter::once(own)
            .chain(inherited.iter())
            .find_map(|entry| {
                let agent_daily = storage.get_daily_cost_for_agent(&entry.alias);
                let descendants_usd = entry.descendants_usd_for(day);
                let projected = agent_daily + descendants_usd + estimated_cost_usd;
                (projected > entry.daily_ceiling_usd).then(|| BudgetCheck::Exceeded {
                    current_usd: agent_daily + descendants_usd,
                    limit_usd: entry.daily_ceiling_usd,
                    period: UsagePeriod::Day,
                    agent_alias: Some(entry.alias.clone()),
                })
            })
    }

    /// Record a usage event without per-agent attribution.
    pub fn record_usage(&self, usage: TokenUsage) -> Result<()> {
        self.record_usage_with_agent(usage, None)
    }

    /// Record a usage event attributed to a specific agent alias. When
    /// `[cost].track_per_agent` is false the alias is dropped before
    /// persistence.
    pub fn record_usage_with_agent(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
    ) -> Result<()> {
        self.record_usage_with_task_attribution(usage, agent_alias, None)
    }

    /// Record a usage event attributed to a specific agent alias and/or task.
    /// Agent attribution still follows `[cost].track_per_agent`; task
    /// attribution is independent because it keys feature-level usage back to
    /// the durable control-plane task that spent it.
    pub fn record_usage_with_task_attribution(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
        task_id: Option<&str>,
    ) -> Result<()> {
        self.record_usage_with_owned_task_attribution(
            usage,
            agent_alias,
            task_id.map(str::to_string),
        )
    }

    /// Record a usage event with an already-owned task id. Runtime attribution
    /// resolves the id from durable task state, so this avoids cloning that id
    /// again before persistence.
    pub fn record_usage_with_owned_task_attribution(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
        task_id: Option<String>,
    ) -> Result<()> {
        self.record_usage_with_owned_task_attribution_inner(usage, agent_alias, task_id, true)
    }

    /// Record a usage event attributed to an agent, a durable task, and the
    /// chat session that incurred it. `conversation_id` is the runtime
    /// session key scoped around the turn; `None` keeps the record
    /// attributable only to the daemon-lifetime tracker id.
    pub fn record_usage_attributed(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        conversation_id: Option<String>,
    ) -> Result<()> {
        self.record_usage_with_owned_task_attribution_inner_with_sync(
            usage,
            agent_alias,
            task_id,
            LedgerContext {
                conversation_id,
                ..Default::default()
            },
            true,
            File::sync_all,
        )
    }

    /// As `record_usage_attributed`, preserving the presence of a cache-read
    /// count before pricing normalized it. A positive count is always reported.
    /// The flag affects the ledger only.
    pub fn record_provider_usage_attributed(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        conversation_id: Option<String>,
        cached_input_tokens_reported: bool,
    ) -> Result<()> {
        let cached_input_tokens_reported =
            cached_input_tokens_reported || usage.cached_input_tokens > 0;
        self.record_usage_with_owned_task_attribution_inner_with_sync(
            usage,
            agent_alias,
            task_id,
            LedgerContext {
                conversation_id,
                cached_input_tokens_reported: Some(cached_input_tokens_reported),
            },
            true,
            File::sync_all,
        )
    }

    pub fn record_scoped_usage_with_owned_task_attribution(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
        task_id: Option<String>,
    ) -> Result<()> {
        self.record_usage_with_owned_task_attribution_inner(usage, agent_alias, task_id, false)
    }

    /// Persist ordered task-scoped usage events with their actual provider
    /// routes in one ledger append and one file sync. Before reporting success,
    /// also sync the ledger's directory entries where the platform supports
    /// it. A sync error can follow a completed append. This is for one
    /// already-admitted logical operation whose provider path surfaced more
    /// than one billed event; it does not coalesce or reattribute events.
    /// Each event updates every derived total and inherited ancestor exactly
    /// as the single scoped writer would. The optional conversation ID is the
    /// public ID bound to the admitted session, not the daemon tracker ID.
    ///
    /// Normalized usage leaves cache-read presence unknown. Use
    /// [`Self::record_scoped_provider_usage_batch`] to preserve whether the
    /// adapter supplied a cache-read count, including an explicit zero.
    pub fn record_scoped_usage_batch_with_owned_task_and_provider_attribution(
        &self,
        events: Vec<(TokenUsage, String)>,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        conversation_id: Option<String>,
    ) -> Result<()> {
        self.record_scoped_usage_batch_with_owned_task_and_provider_attribution_with_sync(
            events,
            agent_alias,
            task_id,
            conversation_id,
            File::sync_all,
            crate::migration::sync_directory,
        )
    }

    /// Append a scoped batch while retaining each adapter's cache-read evidence.
    /// Each tuple carries normalized usage, the provider route and whether the
    /// adapter supplied a cache-read count before normalization.
    pub fn record_scoped_provider_usage_batch(
        &self,
        events: Vec<(TokenUsage, String, bool)>,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        conversation_id: Option<String>,
    ) -> Result<()> {
        self.append_scoped_batch(
            events.into_iter().map(|(usage, route, reported)| {
                let reported = reported || usage.cached_input_tokens > 0;
                (usage, route, Some(reported))
            }),
            agent_alias,
            task_id,
            conversation_id,
            File::sync_all,
            crate::migration::sync_directory,
        )
    }

    fn record_scoped_usage_batch_with_owned_task_and_provider_attribution_with_sync(
        &self,
        events: Vec<(TokenUsage, String)>,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        conversation_id: Option<String>,
        sync_file: fn(&File) -> std::io::Result<()>,
        sync_directory: fn(&Path) -> Result<()>,
    ) -> Result<()> {
        self.append_scoped_batch(
            events
                .into_iter()
                .map(|(usage, route)| (usage, route, None)),
            agent_alias,
            task_id,
            conversation_id,
            sync_file,
            sync_directory,
        )
    }

    fn append_scoped_batch(
        &self,
        events: impl ExactSizeIterator<Item = (TokenUsage, String, Option<bool>)>,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        conversation_id: Option<String>,
        sync_file: fn(&File) -> std::io::Result<()>,
        sync_directory: fn(&Path) -> Result<()>,
    ) -> Result<()> {
        if events.len() == 0 {
            return Ok(());
        }

        let (_, track_per_agent) = self.mode();
        let effective_alias = track_per_agent
            .then(|| agent_alias.map(str::to_string))
            .flatten();
        let recorded_alias = effective_alias.clone();
        let mut records = Vec::with_capacity(events.len());
        let mut totals = Vec::with_capacity(events.len());
        let mut record_days_and_costs = Vec::with_capacity(events.len());

        for (usage, provider_ref, cached_input_tokens_reported) in events {
            anyhow::ensure!(
                !provider_ref.trim().is_empty(),
                "Task-scoped usage provider reference must be nonblank"
            );
            anyhow::ensure!(
                usage.cost_usd.is_finite() && usage.cost_usd >= 0.0,
                "Token usage cost must be a finite, non-negative value"
            );
            totals.push((usage.cost_usd, usage.total_tokens));
            record_days_and_costs.push((usage.timestamp.naive_utc().date(), usage.cost_usd));
            records.push((
                CostRecord::with_attribution_and_provider(
                    &self.session_id,
                    effective_alias.clone(),
                    task_id.clone(),
                    Some(provider_ref),
                    usage,
                )
                .with_conversation_id(conversation_id.clone()),
                cached_input_tokens_reported,
            ));
        }

        let mut storage = self.lock_storage();
        let append_outcome = storage.add_records_with_sync(records, sync_file, sync_directory)?;

        {
            let mut session_totals = self.lock_session_totals();
            let entry = session_totals.entry(effective_alias).or_default();
            for (cost_usd, total_tokens) in totals {
                entry.record(cost_usd, total_tokens);
            }
        }

        drop(storage);
        for (record_day, cost_usd) in record_days_and_costs {
            self.credit_inherited_descendant_spend(
                track_per_agent,
                recorded_alias.as_deref(),
                record_day,
                cost_usd,
            );
        }
        append_outcome.into_result()
    }

    fn record_usage_with_owned_task_attribution_inner(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        honor_enabled: bool,
    ) -> Result<()> {
        self.record_usage_with_owned_task_attribution_inner_with_sync(
            usage,
            agent_alias,
            task_id,
            LedgerContext::default(),
            honor_enabled,
            File::sync_all,
        )
    }

    fn record_usage_with_owned_task_attribution_inner_with_sync(
        &self,
        usage: TokenUsage,
        agent_alias: Option<&str>,
        task_id: Option<String>,
        context: LedgerContext,
        honor_enabled: bool,
        sync_file: fn(&File) -> std::io::Result<()>,
    ) -> Result<()> {
        let (enabled, track_per_agent) = self.mode();
        if honor_enabled && !enabled {
            return Ok(());
        }

        if !usage.cost_usd.is_finite() || usage.cost_usd < 0.0 {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"cost_usd": usage.cost_usd})),
                "token usage record rejected: cost is not finite or is negative"
            );
            anyhow::bail!("Token usage cost must be a finite, non-negative value");
        }

        let effective_alias = if track_per_agent {
            agent_alias.map(str::to_string)
        } else {
            None
        };
        let cost_usd = usage.cost_usd;
        let total_tokens = usage.total_tokens;
        // Kept past the session-totals move below: the ancestor
        // accumulator loop compares it against each ancestor's alias.
        let recorded_alias = effective_alias.clone();
        let record =
            CostRecord::with_attribution(&self.session_id, effective_alias.clone(), task_id, usage)
                .with_conversation_id(context.conversation_id);
        // The UTC day this record belongs to. The ledger's rebuild folds
        // the row into this day's aggregates and no other day's, so the
        // descendant accumulator keys on the same day and the two agree
        // on which day a record's spend counts under.
        let record_day = record.usage.timestamp.naive_utc().date();

        let mut storage = self.lock_storage();
        let append_outcome = storage.add_record_with_sync(
            record,
            context.cached_input_tokens_reported,
            sync_file,
        )?;

        {
            let mut totals = self.lock_session_totals();
            totals
                .entry(effective_alias)
                .or_default()
                .record(cost_usd, total_tokens);
        }

        drop(storage);

        self.credit_inherited_descendant_spend(
            track_per_agent,
            recorded_alias.as_deref(),
            record_day,
            cost_usd,
        );

        append_outcome.into_result()
    }

    fn credit_inherited_descendant_spend(
        &self,
        track_per_agent: bool,
        recorded_alias: Option<&str>,
        record_day: NaiveDate,
        cost_usd: f64,
    ) {
        // Delegation-chain accounting: usage recorded through an
        // agent-scoped tracker with an inherited chain lands on the ledger
        // under this tracker's own alias, so the ancestors' per-alias daily
        // totals never see it. Add it to each ancestor entry's
        // process-local descendant accumulator under the record's own UTC
        // day, so the ancestor's next `check_budget` counts it against the
        // ancestor's ceiling for that day and the accumulator rolls over
        // with the ledger's daily totals. Gated on the same
        // `track_per_agent` flag as the attribution above: chains only
        // exist on per-agent scopes. An ancestor entry whose alias is the
        // alias this record was just attributed to (a chain that revisits
        // an agent, A -> B -> A) is skipped: its `check_budget` already
        // reads this row through that alias's ledger daily total, so
        // adding it to the accumulator too would count the spend twice
        // against that ancestor's ceiling.
        if track_per_agent && let BudgetScope::Agent { inherited, .. } = &self.budget_scope {
            for entry in inherited {
                if recorded_alias == Some(entry.alias.as_str()) {
                    continue;
                }
                entry.add_descendant_spend(record_day, cost_usd);
            }
        }
    }

    /// Get the current cost summary. When `[cost].track_per_agent` is
    /// enabled, the response includes a `by_agent` rollup over the current
    /// month's records.
    pub fn get_summary(&self) -> Result<CostSummary> {
        self.get_summary_filtered(None)
    }

    /// Paid spend per model for the current UTC day and month, read from the
    /// cached period aggregates.
    pub fn get_period_model_costs(&self) -> Result<PeriodModelCosts> {
        self.get_period_model_costs_at_period(ReportingPeriod::current())
    }

    fn get_period_model_costs_at_period(
        &self,
        period: ReportingPeriod,
    ) -> Result<PeriodModelCosts> {
        let mut storage = self.lock_storage();
        storage.ensure_period_cache_current_at(period)?;
        Ok(PeriodModelCosts {
            daily: sorted_model_spend(&storage.daily_cost_by_model),
            monthly: sorted_model_spend(&storage.monthly_cost_by_model),
        })
    }

    /// Per-model rollup over every record in the current UTC month.
    ///
    /// [`CostSummary::by_model`] stays daily-scoped for dashboard and RPC
    /// consumers. Operator surfaces that qualify the monthly total, such as
    /// the `zeroclaw status` pricing-unavailable warning, need the whole
    /// month's recorded provenance so unpriced usage from an earlier day
    /// does not disappear at UTC day rollover while the monthly spend still
    /// omits its cost. Derived from the persisted ledger on demand; nothing
    /// is cached or duplicated.
    pub fn get_current_month_model_stats(&self) -> Result<HashMap<String, ModelStats>> {
        self.get_current_month_model_stats_at_period(ReportingPeriod::current())
    }

    fn get_current_month_model_stats_at_period(
        &self,
        period: ReportingPeriod,
    ) -> Result<HashMap<String, ModelStats>> {
        let mut storage = self.lock_storage();
        storage.ensure_period_cache_current_at(period)?;
        let period = storage.reporting_period();
        let (records, _) = storage.current_month_records(period)?;
        Ok(build_model_stats(records.iter()))
    }

    pub fn get_summary_in_bounds(
        &self,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> Result<CostSummary> {
        Ok(self.get_summary_in_bounds_with_period_models(from, to)?.0)
    }

    /// [`Self::get_summary_in_bounds`] paired with the current UTC day/month
    /// paid-model breakdown read under the same storage lock and period.
    pub fn get_summary_in_bounds_with_period_models(
        &self,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> Result<(CostSummary, PeriodModelCosts)> {
        let (daily_cost, monthly_cost, period_models, records, rejected_records) = {
            let mut storage = self.lock_storage();
            let (d, m) = storage.get_aggregated_costs()?;
            let models = PeriodModelCosts {
                daily: sorted_model_spend(&storage.daily_cost_by_model),
                monthly: sorted_model_spend(&storage.monthly_cost_by_model),
            };
            let (recs, rejected) = storage.records_in_bounds(from, to)?;
            (d, m, models, recs, rejected)
        };
        let total_cost: f64 = records.iter().map(|r| r.usage.cost_usd).sum();
        let total_tokens: u64 = records
            .iter()
            .map(|r| r.usage.total_tokens)
            .fold(0, u64::saturating_add);
        let request_count = records.len();
        let by_model = build_model_stats(records.iter());
        let by_agent = if self.config_snapshot().track_per_agent {
            build_agent_stats(&records)
        } else {
            HashMap::new()
        };
        Ok((
            CostSummary {
                session_cost_usd: total_cost,
                daily_cost_usd: daily_cost,
                monthly_cost_usd: monthly_cost,
                total_tokens,
                request_count,
                rejected_records,
                by_model,
                by_agent,
            },
            period_models,
        ))
    }

    /// Get the current cost summary scoped to a single agent alias. The
    /// session/day/month figures and `by_model` are filtered to records
    /// attributed to that alias; `by_agent` is left empty since the
    /// caller already chose the dimension.
    pub fn get_summary_for_agent(&self, agent_alias: &str) -> Result<CostSummary> {
        self.get_summary_filtered(Some(agent_alias))
    }

    /// Get usage summary for a durable attributed task. Totals are derived from
    /// persisted ledger rows carrying the task-attribution key; no consumed
    /// counters are stored on feature-specific extension records.
    pub fn get_summary_for_task(&self, task_id: &str) -> Result<CostSummary> {
        self.get_summary_for_task_at_period(task_id, ReportingPeriod::current())
    }

    fn get_summary_for_task_at_period(
        &self,
        task_id: &str,
        period: ReportingPeriod,
    ) -> Result<CostSummary> {
        let mut storage = self.lock_storage();
        storage.summary_for_task(task_id, period)
    }

    /// Get usage totals for a durable attributed task without building model/agent
    /// rollups. Totals are still derived from the canonical persisted ledger.
    pub fn get_usage_totals_for_task(&self, task_id: &str) -> Result<(u64, f64)> {
        let mut storage = self.lock_storage();
        storage.usage_totals_for_task(task_id)
    }

    pub fn get_usage_totals_for_task_with_pricing(
        &self,
        task_id: &str,
    ) -> Result<(u64, f64, bool)> {
        let mut storage = self.lock_storage();
        storage.usage_totals_for_task_with_pricing(task_id)
    }

    /// Totals for the records attributed to any of `conversation_ids`, read
    /// from the persisted ledger. Several ids let one conversation be found
    /// under each key form its transports record.
    pub fn get_conversation_stats(
        &self,
        conversation_ids: &[&str],
    ) -> Result<ConversationCostStats> {
        Ok(self.get_conversation_usage(conversation_ids)?.stats)
    }

    /// Include reporting coverage in the same ledger scan as the chat totals.
    pub fn get_conversation_usage(
        &self,
        conversation_ids: &[&str],
    ) -> Result<ConversationUsageReport> {
        let storage = self.lock_storage();
        let mut report = ConversationUsageReport::default();
        let stats = &mut report.stats;
        storage.for_each_row(|row: ConversationRow| {
            if !row
                .conversation_id
                .as_deref()
                .is_some_and(|id| conversation_ids.contains(&id))
            {
                return;
            }
            let reported = row.cached_input_tokens_reported.as_bool() == Some(true);
            let record = row.into_record();
            let usage = &record.usage;
            // Positive counts predate the marker. A legacy zero is ambiguous.
            if usage.cached_input_tokens > 0 || reported {
                report.cache_reported_input_tokens = report
                    .cache_reported_input_tokens
                    .saturating_add(usage.input_tokens);
            }
            if let Some(tokens) = usage.reasoning_tokens {
                report.reasoning_tokens = Some(
                    report
                        .reasoning_tokens
                        .unwrap_or_default()
                        .saturating_add(tokens),
                );
                report.reasoning_request_count += 1;
            }
            stats.cost_usd += usage.cost_usd;
            add_token_counts(
                usage,
                &mut stats.total_tokens,
                &mut stats.input_tokens,
                &mut stats.output_tokens,
                &mut stats.cached_input_tokens,
            );
            stats.cache_creation_input_tokens = stats
                .cache_creation_input_tokens
                .saturating_add(usage.cache_creation_input_tokens);
            stats.request_count += 1;
            add_model_stats(&mut stats.by_model, &record);
        })?;
        // The per-model rollup owns the unpriced-token rule; total what it says.
        stats.unpriced_tokens = stats.by_model.values().fold(0, |total, model| {
            total.saturating_add(model.unpriced_tokens)
        });
        Ok(report)
    }

    /// Derive task-attributed totals from a structurally valid canonical ledger.
    ///
    /// Unlike the reporting API, this rejects malformed JSONL and invalid task
    /// usage records. Callers which use the result to admit further work must
    /// fail closed instead of treating an unreadable record as zero usage.
    pub fn get_strict_usage_totals_for_task_with_pricing(
        &self,
        task_id: &str,
    ) -> Result<(u64, f64, bool)> {
        let storage = self.lock_storage();
        storage.strict_usage_totals_for_task_with_pricing(task_id)
    }

    fn get_summary_filtered(&self, agent_filter: Option<&str>) -> Result<CostSummary> {
        self.get_summary_filtered_at_period(agent_filter, ReportingPeriod::current())
    }

    fn get_summary_filtered_at_period(
        &self,
        agent_filter: Option<&str>,
        period: ReportingPeriod,
    ) -> Result<CostSummary> {
        let (daily_cost, monthly_cost, period, current_month_records, rejected_records) = {
            let mut storage = self.lock_storage();
            storage.ensure_period_cache_current_at(period)?;
            let period = storage.reporting_period();
            let daily_cost = storage.daily_cost_usd;
            let monthly_cost = storage.monthly_cost_usd;
            let (records, rejected) = storage.current_month_records(period)?;
            (daily_cost, monthly_cost, period, records, rejected)
        };

        let (session_cost, total_tokens, request_count) = {
            let totals = self.lock_session_totals();
            totals
                .iter()
                .filter(|(alias, _)| match agent_filter {
                    Some(want) => alias.as_deref() == Some(want),
                    None => true,
                })
                .fold((0.0_f64, 0_u64, 0_usize), |(c, t, r), (_, v)| {
                    (
                        c + v.cost_usd,
                        t.saturating_add(v.total_tokens),
                        r.saturating_add(v.request_count as usize),
                    )
                })
        };

        let matches_agent = |record: &CostRecord| match agent_filter {
            Some(alias) => record.agent_alias.as_deref() == Some(alias),
            None => true,
        };

        // Daily-scoped per-model rollup. Filter by agent when scoped.
        let by_model = build_model_stats(
            current_month_records
                .iter()
                .filter(|r| matches_agent(r))
                .filter(|r| period.contains_day(r.usage.timestamp)),
        );

        let (daily_total, monthly_total, by_agent) = if let Some(alias) = agent_filter {
            // Per-agent view: re-aggregate day/month from persisted records.
            let mut daily_total = 0.0;
            let mut monthly_total = 0.0;
            for record in &current_month_records {
                if record.agent_alias.as_deref() != Some(alias) {
                    continue;
                }
                if period.contains_day(record.usage.timestamp) {
                    daily_total += record.usage.cost_usd;
                }
                if period.contains_month(record.usage.timestamp) {
                    monthly_total += record.usage.cost_usd;
                }
            }
            (daily_total, monthly_total, HashMap::new())
        } else if self.config_snapshot().track_per_agent {
            let by_agent = build_agent_stats(&current_month_records);
            (daily_cost, monthly_cost, by_agent)
        } else {
            (daily_cost, monthly_cost, HashMap::new())
        };

        Ok(CostSummary {
            session_cost_usd: session_cost,
            daily_cost_usd: daily_total,
            monthly_cost_usd: monthly_total,
            total_tokens,
            request_count,
            rejected_records,
            by_model,
            by_agent,
        })
    }

    /// Get the daily cost for a specific date.
    pub fn get_daily_cost(&self, date: NaiveDate) -> Result<f64> {
        let storage = self.lock_storage();
        storage.get_cost_for_date(date)
    }

    /// Get the monthly cost for a specific month.
    pub fn get_monthly_cost(&self, year: i32, month: u32) -> Result<f64> {
        let storage = self.lock_storage();
        storage.get_cost_for_month(year, month)
    }
}

// ── Process-global trackers ─────────────────────────────────────────
// Both the gateway and the channels supervisor share a single CostTracker
// per ledger so that budget enforcement is consistent across all paths.
// Trackers are keyed by ledger path: resolving one ledger never replaces or
// reconfigures the tracker that owns another.

static GLOBAL_COST_TRACKERS: OnceLock<RwLock<HashMap<PathBuf, Arc<CostTracker>>>> = OnceLock::new();

impl CostTracker {
    /// Return the process-global `CostTracker` for the ledger under
    /// `workspace_dir`, applying `config` to the existing tracker on later
    /// calls and reusing the same `Arc`. Returns `None` while cost tracking is
    /// disabled and no tracker exists for that ledger yet; a later reload
    /// flipping `enabled` to `true` constructs it on demand.
    pub fn get_or_init_global(config: CostConfig, workspace_dir: &Path) -> Option<Arc<Self>> {
        let trackers = GLOBAL_COST_TRACKERS.get_or_init(|| RwLock::new(HashMap::new()));
        Self::resolve_global(trackers, config, workspace_dir)
    }

    /// Obtain the process-global tracker for the canonical ledger under
    /// `workspace_dir`, even when ordinary cost tracking is disabled.
    /// Trackers are keyed by ledger path, so this returns the tracker ordinary
    /// resolution uses for that ledger and never one bound to another ledger.
    /// Unlike `get_or_init_global`, path-resolution or construction failure is
    /// an error: durable task accounting fails closed.
    pub fn get_or_init_global_required(
        config: CostConfig,
        workspace_dir: &Path,
    ) -> Result<Arc<Self>> {
        let trackers = GLOBAL_COST_TRACKERS.get_or_init(|| RwLock::new(HashMap::new()));
        Self::resolve_global_required(trackers, config, workspace_dir)
    }

    fn resolve_global_required(
        trackers: &RwLock<HashMap<PathBuf, Arc<CostTracker>>>,
        config: CostConfig,
        workspace_dir: &Path,
    ) -> Result<Arc<Self>> {
        let storage_path = resolve_storage_path(workspace_dir)?;
        if let Some(tracker) = trackers.read().get(&storage_path).cloned() {
            tracker.update_config(config);
            return Ok(tracker);
        }

        let mut guard = trackers.write();
        if let Some(tracker) = guard.get(&storage_path).cloned() {
            tracker.update_config(config);
            return Ok(tracker);
        }

        let tracker = Arc::new(Self::new(config, workspace_dir)?);
        guard.insert(storage_path, Arc::clone(&tracker));
        Ok(tracker)
    }

    fn resolve_global(
        trackers: &RwLock<HashMap<PathBuf, Arc<CostTracker>>>,
        config: CostConfig,
        workspace_dir: &Path,
    ) -> Option<Arc<Self>> {
        let storage_path = match resolve_storage_path(workspace_dir) {
            Ok(path) => path,
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Failed to resolve global cost tracker storage path"
                );
                return None;
            }
        };

        if let Some(ct) = trackers.read().get(&storage_path).cloned() {
            ct.update_config(config);
            return Some(ct);
        }

        if !config.enabled {
            return None;
        }

        let mut guard = trackers.write();
        if let Some(ct) = guard.get(&storage_path).cloned() {
            ct.update_config(config);
            return Some(ct);
        }

        match Self::new(config, workspace_dir) {
            Ok(ct) => {
                let ct = Arc::new(ct);
                guard.insert(storage_path, ct.clone());
                Some(ct)
            }
            Err(e) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                        .with_attrs(::serde_json::json!({"error": format!("{}", e)})),
                    "Failed to initialize global cost tracker"
                );
                None
            }
        }
    }
}

fn resolve_storage_path(workspace_dir: &Path) -> Result<PathBuf> {
    let storage_path = workspace_dir.join("state").join("costs.jsonl");
    let legacy_path = workspace_dir.join(".zeroclaw").join("costs.db");

    if !storage_path.exists() && legacy_path.exists() {
        if let Some(parent) = storage_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        }

        if let Err(error) = fs::rename(&legacy_path, &storage_path) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown),
                &format!(
                    "Failed to move legacy cost storage from {} to {}: {error}; falling back to copy",
                    legacy_path.display(),
                    storage_path.display()
                )
            );
            fs::copy(&legacy_path, &storage_path).with_context(|| {
                format!(
                    "Failed to copy legacy cost storage from {} to {}",
                    legacy_path.display(),
                    storage_path.display()
                )
            })?;
        }
    }

    Ok(storage_path)
}

/// The directory holding `path`; a bare relative name lives in `.`.
fn containing_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn build_model_stats<'a, I>(records: I) -> HashMap<String, ModelStats>
where
    I: IntoIterator<Item = &'a CostRecord>,
{
    let mut by_model: HashMap<String, ModelStats> = HashMap::new();

    for record in records {
        add_model_stats(&mut by_model, record);
    }

    by_model
}

fn add_model_stats(by_model: &mut HashMap<String, ModelStats>, record: &CostRecord) {
    if let Some(entry) = by_model.get_mut(record.usage.model.as_str()) {
        add_usage_to_model_stats(entry, record);
        return;
    }
    let entry = by_model
        .entry(record.usage.model.clone())
        .or_insert_with(|| ModelStats {
            model: record.usage.model.clone(),
            cost_usd: 0.0,
            total_tokens: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            unpriced_tokens: 0,
            request_count: 0,
        });
    add_usage_to_model_stats(entry, record);
}

// Each reported dimension is a lower bound on overflow. Cache hits are
// already included in input, and the ledger retains each attempt unchanged.
fn add_token_counts(
    usage: &TokenUsage,
    total: &mut u64,
    input: &mut u64,
    output: &mut u64,
    cached: &mut u64,
) {
    *total = total.saturating_add(usage.total_tokens);
    *input = input.saturating_add(usage.input_tokens);
    *output = output.saturating_add(usage.output_tokens);
    *cached = cached.saturating_add(usage.cached_input_tokens);
}

fn add_usage_to_model_stats(entry: &mut ModelStats, record: &CostRecord) {
    entry.cost_usd += record.usage.cost_usd;
    add_token_counts(
        &record.usage,
        &mut entry.total_tokens,
        &mut entry.input_tokens,
        &mut entry.output_tokens,
        &mut entry.cached_input_tokens,
    );
    if record.usage.unpriced_tokens > 0 {
        entry.unpriced_tokens = entry
            .unpriced_tokens
            .saturating_add(record.usage.unpriced_tokens);
    } else if !record.usage.pricing_available {
        // Compatibility with rows written by the first provenance format,
        // which had only a record-level boolean. Rows older than that omit the
        // boolean too and deserialize as priced by the existing default.
        entry.unpriced_tokens = entry
            .unpriced_tokens
            .saturating_add(record.usage.total_tokens);
    }
    entry.request_count = entry.request_count.saturating_add(1);
}

fn build_agent_stats(records: &[CostRecord]) -> HashMap<String, AgentCostStats> {
    let mut by_agent: HashMap<String, AgentCostStats> = HashMap::new();

    for record in records {
        add_agent_stats(&mut by_agent, record);
    }

    by_agent
}

fn add_agent_stats(by_agent: &mut HashMap<String, AgentCostStats>, record: &CostRecord) {
    let Some(alias) = record.agent_alias.as_deref() else {
        return;
    };
    if let Some(entry) = by_agent.get_mut(alias) {
        add_usage_to_agent_stats(entry, record);
        return;
    }
    let entry = by_agent
        .entry(alias.to_string())
        .or_insert_with(|| AgentCostStats {
            agent_alias: alias.to_string(),
            cost_usd: 0.0,
            total_tokens: 0,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            request_count: 0,
        });
    add_usage_to_agent_stats(entry, record);
}

fn add_usage_to_agent_stats(entry: &mut AgentCostStats, record: &CostRecord) {
    entry.cost_usd += record.usage.cost_usd;
    add_token_counts(
        &record.usage,
        &mut entry.total_tokens,
        &mut entry.input_tokens,
        &mut entry.output_tokens,
        &mut entry.cached_input_tokens,
    );
    entry.request_count = entry.request_count.saturating_add(1);
}

#[derive(Default)]
struct CostSummaryAccumulator {
    /// Aggregated USD cost for the scanned records.
    total_cost: f64,
    /// Aggregated USD cost for records on the cached UTC day.
    daily_cost: f64,
    /// Aggregated USD cost for records in the cached UTC month.
    monthly_cost: f64,
    /// Aggregated token count for the scanned records.
    total_tokens: u64,
    /// Number of scanned usage records.
    request_count: usize,
    /// Ledger lines the scan could not read as complete records.
    rejected_records: usize,
    /// Per-model rollup keyed by model id.
    by_model: HashMap<String, ModelStats>,
    /// Per-agent rollup keyed by agent alias.
    by_agent: HashMap<String, AgentCostStats>,
}

impl CostSummaryAccumulator {
    fn record(&mut self, record: &CostRecord, period: ReportingPeriod) {
        self.total_cost += record.usage.cost_usd;
        if period.contains_day(record.usage.timestamp) {
            self.daily_cost += record.usage.cost_usd;
        }
        if period.contains_month(record.usage.timestamp) {
            self.monthly_cost += record.usage.cost_usd;
        }
        self.total_tokens = self.total_tokens.saturating_add(record.usage.total_tokens);
        self.request_count = self.request_count.saturating_add(1);
        add_model_stats(&mut self.by_model, record);
        add_agent_stats(&mut self.by_agent, record);
    }

    fn finish(self) -> CostSummary {
        CostSummary {
            session_cost_usd: self.total_cost,
            daily_cost_usd: self.daily_cost,
            monthly_cost_usd: self.monthly_cost,
            total_tokens: self.total_tokens,
            request_count: self.request_count,
            rejected_records: self.rejected_records,
            by_model: self.by_model,
            by_agent: self.by_agent,
        }
    }
}

/// Free, local, and unpriced usage never enters the per-model buckets.
fn add_model_spend(buckets: &mut HashMap<String, f64>, model: &str, cost_usd: f64) {
    if cost_usd.is_finite() && cost_usd > 0.0 {
        *buckets.entry(model.to_string()).or_insert(0.0) += cost_usd;
    }
}

fn sorted_model_spend(buckets: &HashMap<String, f64>) -> Vec<ModelSpend> {
    let mut spend: Vec<ModelSpend> = buckets
        .iter()
        .filter(|(_, cost_usd)| cost_usd.is_finite() && **cost_usd > 0.0)
        .map(|(model, &cost_usd)| ModelSpend {
            model: model.clone(),
            cost_usd,
        })
        .collect();
    spend.sort_by(|a, b| {
        b.cost_usd
            .total_cmp(&a.cost_usd)
            .then_with(|| a.model.cmp(&b.model))
    });
    spend
}

struct CostStorage {
    /// JSONL ledger path.
    path: PathBuf,
    /// Cached total for the current UTC day.
    daily_cost_usd: f64,
    /// Cached total for the current UTC month.
    monthly_cost_usd: f64,
    /// Cached per-alias spend for the current UTC day. Records with an
    /// unassigned alias count toward `daily_cost_usd` only. Maintained by
    /// the append path and rebuilt in the same pass as `daily_cost_usd`,
    /// so per-agent budget checks never rescan the ledger.
    daily_cost_by_agent: HashMap<String, f64>,
    /// Cached paid spend per model for the current UTC day and month,
    /// maintained alongside `daily_cost_usd` and `monthly_cost_usd`.
    daily_cost_by_model: HashMap<String, f64>,
    monthly_cost_by_model: HashMap<String, f64>,
    /// Day represented by `daily_cost_usd`.
    cached_day: NaiveDate,
    /// Year represented by `monthly_cost_usd`.
    cached_year: i32,
    /// Month represented by `monthly_cost_usd`.
    cached_month: u32,
    /// Whether the cached day/month aggregates reflect the current ledger.
    aggregates_current: bool,
}

enum AppendOutcome {
    Synced,
    AppendedButSyncFailed(anyhow::Error),
}

impl AppendOutcome {
    fn into_result(self) -> Result<()> {
        match self {
            Self::Synced => Ok(()),
            Self::AppendedButSyncFailed(error) => Err(error),
        }
    }
}

#[derive(Clone, Copy)]
struct ReportingPeriod {
    day: NaiveDate,
    year: i32,
    month: u32,
}

impl ReportingPeriod {
    fn current() -> Self {
        let now = Utc::now();
        Self {
            day: now.date_naive(),
            year: now.year(),
            month: now.month(),
        }
    }

    fn contains_day(self, timestamp: DateTime<Utc>) -> bool {
        timestamp.naive_utc().date() == self.day
    }

    fn contains_month(self, timestamp: DateTime<Utc>) -> bool {
        let timestamp = timestamp.naive_utc();
        timestamp.year() == self.year && timestamp.month() == self.month
    }
}

impl CostStorage {
    /// Create or open cost storage.
    fn new(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        }
        let now = Utc::now();
        Ok(Self {
            path: path.to_path_buf(),
            daily_cost_usd: 0.0,
            monthly_cost_usd: 0.0,
            daily_cost_by_agent: HashMap::new(),
            daily_cost_by_model: HashMap::new(),
            monthly_cost_by_model: HashMap::new(),
            cached_day: now.date_naive(),
            cached_year: now.year(),
            cached_month: now.month(),
            aggregates_current: false,
        })
    }

    fn recover_concatenated_records<T: serde::de::DeserializeOwned>(
        input: &str,
        mut on_record: impl FnMut(T),
    ) -> Result<(), serde_json::Error> {
        for value in serde_json::Deserializer::from_str(input).into_iter::<T>() {
            on_record(value?);
        }
        Ok(())
    }

    /// Scan every non-empty ledger line, handing each complete record to
    /// `on_record`. Returns the number of lines that could not be read as
    /// complete records: a line whose single parse fails and whose
    /// concatenated-record recovery also fails leaves unreadable bytes
    /// behind. Callers use that count to report the ledger as incomplete;
    /// the raw lines are never rewritten.
    fn for_each_record(&self, on_record: impl FnMut(CostRecord)) -> Result<usize> {
        self.for_each_row(on_record)
    }

    fn for_each_row<T: serde::de::DeserializeOwned>(
        &self,
        mut on_record: impl FnMut(T),
    ) -> Result<usize> {
        if !self.path.exists() {
            return Ok(0);
        }

        let file = File::open(&self.path)
            .with_context(|| format!("Failed to read cost storage from {}", self.path.display()))?;
        let reader = BufReader::new(file);

        let mut rejected_records = 0_usize;
        for (line_number, line) in reader.lines().enumerate() {
            let raw_line = line.with_context(|| {
                format!(
                    "Failed to read line {} from cost storage {}",
                    line_number + 1,
                    self.path.display()
                )
            })?;

            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }

            match serde_json::from_str::<T>(trimmed) {
                Ok(record) => on_record(record),
                Err(parse_error) => {
                    if let Err(recovery_error) =
                        Self::recover_concatenated_records(trimmed, &mut on_record)
                    {
                        rejected_records += 1;
                        ::zeroclaw_log::record!(
                            WARN,
                            ::zeroclaw_log::Event::new(
                                module_path!(),
                                ::zeroclaw_log::Action::Note
                            )
                            .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                            .with_attrs(::serde_json::json!({
                                "path": self.path.display().to_string(),
                                "line": line_number + 1,
                                "parse_error": parse_error.to_string(),
                                "recovery_error": recovery_error.to_string(),
                            })),
                            "skipping malformed cost record"
                        );
                    }
                }
            }
        }

        Ok(rejected_records)
    }

    fn for_each_record_strict<F>(&self, mut on_record: F) -> Result<()>
    where
        F: FnMut(CostRecord) -> Result<()>,
    {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&self.path) {
                    Err(metadata_error)
                        if metadata_error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        return Ok(());
                    }
                    _ => {
                        return Err(error).with_context(|| {
                            format!("Failed to read cost storage from {}", self.path.display())
                        });
                    }
                }
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("Failed to read cost storage from {}", self.path.display())
                });
            }
        };
        for (line_number, line) in BufReader::new(file).lines().enumerate() {
            let raw_line = line.with_context(|| {
                format!(
                    "Failed to read line {} from cost storage {}",
                    line_number + 1,
                    self.path.display()
                )
            })?;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            for record in serde_json::Deserializer::from_str(trimmed).into_iter::<CostRecord>() {
                let record = record.with_context(|| {
                    format!(
                        "Invalid cost record at line {} in {}",
                        line_number + 1,
                        self.path.display()
                    )
                })?;
                on_record(record)?;
            }
        }
        Ok(())
    }

    fn rebuild_aggregates(&mut self, day: NaiveDate, year: i32, month: u32) -> Result<()> {
        let mut daily_cost = 0.0;
        let mut monthly_cost = 0.0;
        let mut daily_by_agent: HashMap<String, f64> = HashMap::new();
        let mut daily_by_model: HashMap<String, f64> = HashMap::new();
        let mut monthly_by_model: HashMap<String, f64> = HashMap::new();

        self.for_each_record(|record| {
            let timestamp = record.usage.timestamp.naive_utc();

            if timestamp.date() == day {
                daily_cost += record.usage.cost_usd;
                add_model_spend(
                    &mut daily_by_model,
                    &record.usage.model,
                    record.usage.cost_usd,
                );
                if let Some(agent_alias) = &record.agent_alias {
                    *daily_by_agent.entry(agent_alias.clone()).or_insert(0.0) +=
                        record.usage.cost_usd;
                }
            }

            if timestamp.year() == year && timestamp.month() == month {
                monthly_cost += record.usage.cost_usd;
                add_model_spend(
                    &mut monthly_by_model,
                    &record.usage.model,
                    record.usage.cost_usd,
                );
            }
        })?;

        self.daily_cost_usd = daily_cost;
        self.monthly_cost_usd = monthly_cost;
        self.daily_cost_by_agent = daily_by_agent;
        self.daily_cost_by_model = daily_by_model;
        self.monthly_cost_by_model = monthly_by_model;
        self.cached_day = day;
        self.cached_year = year;
        self.cached_month = month;
        self.aggregates_current = true;

        Ok(())
    }

    fn ensure_period_cache_current(&mut self) -> Result<()> {
        self.ensure_period_cache_current_at(ReportingPeriod::current())
    }

    fn ensure_period_cache_current_at(&mut self, period: ReportingPeriod) -> Result<()> {
        if !self.aggregates_current
            || period.day != self.cached_day
            || period.year != self.cached_year
            || period.month != self.cached_month
        {
            self.rebuild_aggregates(period.day, period.year, period.month)?;
        }

        Ok(())
    }

    fn add_record_with_sync(
        &mut self,
        record: CostRecord,
        cached_input_tokens_reported: Option<bool>,
        sync_file: fn(&File) -> std::io::Result<()>,
    ) -> Result<AppendOutcome> {
        self.ensure_period_cache_current()?;

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("Failed to open cost storage at {}", self.path.display()))?;

        let mut line = serde_json::to_string(&LedgerRow {
            record: &record,
            cached_input_tokens_reported,
        })?;
        line.push('\n');
        file.write_all(line.as_bytes())
            .with_context(|| format!("Failed to write cost record to {}", self.path.display()))?;

        self.fold_appended_record(&record);

        let sync_result = sync_file(&file)
            .with_context(|| format!("Failed to sync cost storage at {}", self.path.display()));

        Ok(match sync_result {
            Ok(()) => AppendOutcome::Synced,
            Err(error) => AppendOutcome::AppendedButSyncFailed(error),
        })
    }

    /// Fold each record from either append path so its derived totals match a
    /// rebuild from the ledger.
    fn fold_appended_record(&mut self, record: &CostRecord) {
        let timestamp = record.usage.timestamp.naive_utc();
        if timestamp.date() == self.cached_day {
            self.daily_cost_usd += record.usage.cost_usd;
            add_model_spend(
                &mut self.daily_cost_by_model,
                &record.usage.model,
                record.usage.cost_usd,
            );
            if let Some(agent_alias) = &record.agent_alias {
                *self
                    .daily_cost_by_agent
                    .entry(agent_alias.clone())
                    .or_insert(0.0) += record.usage.cost_usd;
            }
        } else {
            // A record for a prior day landed outside its day's cache: the
            // per-alias day buckets would go stale, so drop the whole cache
            // and let the next check rebuild it.
            self.aggregates_current = false;
        }
        if timestamp.year() == self.cached_year && timestamp.month() == self.cached_month {
            self.monthly_cost_usd += record.usage.cost_usd;
            add_model_spend(
                &mut self.monthly_cost_by_model,
                &record.usage.model,
                record.usage.cost_usd,
            );
        }
    }

    /// Sync the ledger's name in `state/`, then `state/` in the data directory.
    /// Startup, ordinary appends, or migration may have created either name
    /// without syncing it. The control plane shares the data directory, so
    /// losing the data directory itself also loses the task state.
    fn sync_ledger_entries(&self, sync_directory: fn(&Path) -> Result<()>) -> Result<()> {
        let state_dir = containing_directory(&self.path);
        sync_directory(state_dir)
            .and_then(|()| sync_directory(containing_directory(state_dir)))
            .with_context(|| {
                format!(
                    "Failed to sync directory entries for cost storage at {}",
                    self.path.display()
                )
            })
    }

    fn add_records_with_sync(
        &mut self,
        records: Vec<(CostRecord, Option<bool>)>,
        sync_file: fn(&File) -> std::io::Result<()>,
        sync_directory: fn(&Path) -> Result<()>,
    ) -> Result<AppendOutcome> {
        self.ensure_period_cache_current()?;
        let mut encoded = Vec::new();
        for (record, reported) in &records {
            serde_json::to_writer(
                &mut encoded,
                &LedgerRow {
                    record,
                    cached_input_tokens_reported: *reported,
                },
            )?;
            encoded.push(b'\n');
        }

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("Failed to open cost storage at {}", self.path.display()))?;
        if let Err(error) = file.write_all(&encoded) {
            // A short append may have reached the file but is not represented
            // by process-local aggregates. Rebuild before any later summary
            // rather than treating those aggregates as authoritative.
            self.aggregates_current = false;
            return Err(error).with_context(|| {
                format!("Failed to write cost records to {}", self.path.display())
            });
        }

        for (record, _) in &records {
            self.fold_appended_record(record);
        }

        let sync_result = sync_file(&file)
            .with_context(|| format!("Failed to sync cost storage at {}", self.path.display()))
            .and_then(|()| self.sync_ledger_entries(sync_directory));

        Ok(match sync_result {
            Ok(()) => AppendOutcome::Synced,
            Err(error) => AppendOutcome::AppendedButSyncFailed(error),
        })
    }

    /// Get aggregated costs for current day and month.
    fn get_aggregated_costs(&mut self) -> Result<(f64, f64)> {
        self.get_aggregated_costs_at_period(ReportingPeriod::current())
    }

    /// Get aggregated costs for the given reporting period's day and
    /// month, rebuilding the caches first when the period moved.
    fn get_aggregated_costs_at_period(&mut self, period: ReportingPeriod) -> Result<(f64, f64)> {
        self.ensure_period_cache_current_at(period)?;
        Ok((self.daily_cost_usd, self.monthly_cost_usd))
    }

    /// Per-alias spend for the cached current day. Reads only the in-memory
    /// bucket maintained by both append paths / rebuild, so per-agent budget
    /// checks never rescan the ledger.
    fn get_daily_cost_for_agent(&self, agent_alias: &str) -> f64 {
        self.daily_cost_by_agent
            .get(agent_alias)
            .copied()
            .unwrap_or(0.0)
    }

    fn reporting_period(&self) -> ReportingPeriod {
        ReportingPeriod {
            day: self.cached_day,
            year: self.cached_year,
            month: self.cached_month,
        }
    }

    /// Snapshot every record whose timestamp falls within the current
    /// calendar month. Used to build per-agent rollups without folding a
    /// new aggregate table into the JSONL file.
    fn current_month_records(&self, period: ReportingPeriod) -> Result<(Vec<CostRecord>, usize)> {
        let mut out = Vec::new();
        let rejected_records = self.for_each_record(|record| {
            if period.contains_month(record.usage.timestamp) {
                out.push(record);
            }
        })?;
        Ok((out, rejected_records))
    }

    fn records_in_bounds(
        &mut self,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
    ) -> Result<(Vec<CostRecord>, usize)> {
        let mut out = Vec::new();
        let rejected_records = self.for_each_record(|record| {
            let ts = record.usage.timestamp;
            if from.is_some_and(|f| ts < f) {
                return;
            }
            if to.is_some_and(|t| ts >= t) {
                return;
            }
            out.push(record);
        })?;
        Ok((out, rejected_records))
    }

    fn summary_for_task(&mut self, task_id: &str, period: ReportingPeriod) -> Result<CostSummary> {
        self.ensure_period_cache_current_at(period)?;
        let period = self.reporting_period();
        let mut summary = CostSummaryAccumulator::default();
        let rejected_records = self.for_each_record(|record| {
            if record.task_id.as_deref() == Some(task_id) {
                summary.record(&record, period);
            }
        })?;
        summary.rejected_records = rejected_records;
        Ok(summary.finish())
    }

    fn usage_totals_for_task(&mut self, task_id: &str) -> Result<(u64, f64)> {
        let (total_tokens, cost_usd, _pricing_available) =
            self.usage_totals_for_task_with_pricing(task_id)?;
        Ok((total_tokens, cost_usd))
    }

    fn usage_totals_for_task_with_pricing(&mut self, task_id: &str) -> Result<(u64, f64, bool)> {
        let mut total_tokens = 0_u64;
        let mut cost_usd = 0.0_f64;
        let mut pricing_available = true;
        self.for_each_record(|record| {
            if record.task_id.as_deref() == Some(task_id) {
                total_tokens = total_tokens.saturating_add(record.usage.total_tokens);
                cost_usd += record.usage.cost_usd;
                if !record.usage.pricing_available {
                    pricing_available = false;
                }
            }
        })?;
        Ok((total_tokens, cost_usd, pricing_available))
    }

    fn strict_usage_totals_for_task_with_pricing(&self, task_id: &str) -> Result<(u64, f64, bool)> {
        let mut total_tokens = 0_u64;
        let mut cost_usd = 0.0_f64;
        let mut pricing_available = true;
        self.for_each_record_strict(|record| {
            if record.task_id.as_deref() != Some(task_id) {
                return Ok(());
            }

            let expected_total = record
                .usage
                .input_tokens
                .checked_add(record.usage.output_tokens)
                .context("task usage token total overflow")?;
            anyhow::ensure!(
                record.usage.total_tokens == expected_total && expected_total > 0,
                "task usage total is missing, zero, or inconsistent"
            );
            anyhow::ensure!(
                record.usage.cached_input_tokens <= record.usage.input_tokens,
                "task usage cached input exceeds input tokens"
            );
            anyhow::ensure!(
                record.usage.cache_creation_input_tokens
                    <= record
                        .usage
                        .input_tokens
                        .saturating_sub(record.usage.cached_input_tokens),
                "task usage cache-write input exceeds uncached input tokens"
            );
            anyhow::ensure!(
                record.usage.cost_usd.is_finite() && record.usage.cost_usd >= 0.0,
                "task usage cost is not finite and non-negative"
            );
            total_tokens = total_tokens
                .checked_add(record.usage.total_tokens)
                .context("task usage total overflow while aggregating ledger records")?;
            cost_usd += record.usage.cost_usd;
            anyhow::ensure!(cost_usd.is_finite(), "task usage cost total is not finite");
            if !record.usage.pricing_available || record.usage.unpriced_tokens > 0 {
                pricing_available = false;
            }
            Ok(())
        })?;
        Ok((total_tokens, cost_usd, pricing_available))
    }

    /// Get cost for a specific date.
    fn get_cost_for_date(&self, date: NaiveDate) -> Result<f64> {
        let mut cost = 0.0;

        self.for_each_record(|record| {
            if record.usage.timestamp.naive_utc().date() == date {
                cost += record.usage.cost_usd;
            }
        })?;

        Ok(cost)
    }

    /// Get cost for a specific month.
    fn get_cost_for_month(&self, year: i32, month: u32) -> Result<f64> {
        let mut cost = 0.0;

        self.for_each_record(|record| {
            let timestamp = record.usage.timestamp.naive_utc();
            if timestamp.year() == year && timestamp.month() == month {
                cost += record.usage.cost_usd;
            }
        })?;

        Ok(cost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    fn enabled_config() -> CostConfig {
        CostConfig {
            enabled: true,
            ..Default::default()
        }
    }

    #[cfg(unix)]
    fn with_unsyncable_cost_directory<T>(path: &Path, body: impl FnOnce() -> T) -> Option<T> {
        use std::os::unix::fs::PermissionsExt;

        struct RestoreMode<'a>(&'a Path, u32);

        impl Drop for RestoreMode<'_> {
            fn drop(&mut self) {
                let _ = fs::set_permissions(self.0, fs::Permissions::from_mode(self.1));
            }
        }

        let original = fs::metadata(path).unwrap().permissions().mode();
        let guard = RestoreMode(path, original);
        fs::set_permissions(path, fs::Permissions::from_mode(0o300)).unwrap();
        if File::open(path).is_ok() {
            eprintln!("skipping directory-sync permission fault: directory can still be opened");
            return None;
        }
        let outcome = body();
        fs::set_permissions(path, fs::Permissions::from_mode(original)).unwrap();
        drop(guard);
        Some(outcome)
    }

    fn record_at(
        model: &str,
        cost_usd: f64,
        timestamp: DateTime<Utc>,
        task_id: Option<&str>,
    ) -> CostRecord {
        let usage = TokenUsage {
            model: model.to_string(),
            input_tokens: 10,
            output_tokens: 10,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            total_tokens: 20,
            reasoning_tokens: None,
            provider_total_tokens: None,
            provider_cost_usd: None,
            cost_usd,
            pricing_available: true,
            unpriced_tokens: 0,
            timestamp,
        };
        CostRecord::with_attribution(
            "fixture-session",
            Some("fixture-agent".to_string()),
            task_id.map(str::to_string),
            usage,
        )
    }

    fn unpriced_record_at(
        model: &str,
        unpriced_tokens: u64,
        timestamp: DateTime<Utc>,
    ) -> CostRecord {
        let usage = TokenUsage {
            model: model.to_string(),
            input_tokens: unpriced_tokens,
            output_tokens: 0,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            total_tokens: unpriced_tokens,
            reasoning_tokens: None,
            provider_total_tokens: None,
            provider_cost_usd: None,
            cost_usd: 0.0,
            pricing_available: false,
            unpriced_tokens,
            timestamp,
        };
        CostRecord::with_attribution(
            "fixture-session",
            Some("fixture-agent".to_string()),
            None,
            usage,
        )
    }

    /// A `TokenUsage` priced at exactly `cost_usd` and stamped with the
    /// given timestamp, for routing a timestamped record through a
    /// tracker's record path (the record path takes `TokenUsage`, so the
    /// `record_at` fixture's `CostRecord` cannot ride it directly).
    fn usage_costing_at(cost_usd: f64, timestamp: DateTime<Utc>) -> TokenUsage {
        let tokens = (cost_usd * 1_000_000.0).round() as u64;
        let mut usage = TokenUsage::new("test/model", tokens, 0, 0, 1.0, 1.0, 0.0);
        usage.timestamp = timestamp;
        usage
    }

    fn write_records(path: &Path, records: &[CostRecord]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for record in records {
            writeln!(file, "{}", serde_json::to_string(record).unwrap()).unwrap();
        }
        file.sync_all().unwrap();
    }

    fn spend(model: &str, cost_usd: f64) -> ModelSpend {
        ModelSpend {
            model: model.to_string(),
            cost_usd,
        }
    }

    fn period_on(year: i32, month: u32, day: u32) -> ReportingPeriod {
        ReportingPeriod {
            day: NaiveDate::from_ymd_opt(year, month, day).unwrap(),
            year,
            month,
        }
    }

    #[test]
    fn period_model_costs_list_only_paid_models_costliest_first() {
        let tmp = TempDir::new().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 3, 15, 12, 0, 0).unwrap();
        write_records(
            &resolve_storage_path(tmp.path()).unwrap(),
            &[
                record_at("model/b", 1.0, now, None),
                record_at("model/c", 2.0, now, None),
                record_at("model/a", 0.5, now, None),
                record_at("model/a", 0.5, now, None),
                record_at("local/free", 0.0, now, None),
                unpriced_record_at("local/unpriced", 30, now),
            ],
        );
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

        let costs = tracker
            .get_period_model_costs_at_period(period_on(2026, 3, 15))
            .unwrap();

        let expected = vec![
            spend("model/c", 2.0),
            spend("model/a", 1.0),
            spend("model/b", 1.0),
        ];
        assert_eq!(costs.daily, expected);
        assert_eq!(costs.monthly, expected);
    }

    #[test]
    fn period_model_costs_follow_utc_day_and_month_boundaries() {
        let tmp = TempDir::new().unwrap();
        let at = |month, day| Utc.with_ymd_and_hms(2026, month, day, 12, 0, 0).unwrap();
        write_records(
            &resolve_storage_path(tmp.path()).unwrap(),
            &[
                record_at("model/today", 3.0, at(3, 15), None),
                record_at("model/yesterday", 2.0, at(3, 14), None),
                record_at("model/last-month", 1.0, at(2, 15), None),
            ],
        );
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let on = |month, day| {
            tracker
                .get_period_model_costs_at_period(period_on(2026, month, day))
                .unwrap()
        };
        let month = vec![spend("model/today", 3.0), spend("model/yesterday", 2.0)];

        let today = on(3, 15);
        assert_eq!(today.daily, vec![spend("model/today", 3.0)]);
        assert_eq!(today.monthly, month);

        let next_day = on(3, 16);
        assert!(next_day.daily.is_empty());
        assert_eq!(next_day.monthly, month);

        assert_eq!(on(4, 1), PeriodModelCosts::default());
    }

    #[test]
    fn period_model_costs_appends_match_a_fresh_ledger_scan() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        // Prime the cache so the records below take the incremental path.
        assert_eq!(
            tracker.get_period_model_costs().unwrap(),
            PeriodModelCosts::default()
        );

        for (model, price) in [("model/a", 1.0), ("model/b", 4.0), ("model/a", 1.0)] {
            tracker
                .record_usage(TokenUsage::new(model, 1_000_000, 0, 0, price, 0.0, 0.0))
                .unwrap();
        }
        tracker
            .record_usage(TokenUsage::new("local/free", 1000, 0, 0, 0.0, 0.0, 0.0))
            .unwrap();

        let appended = tracker.get_period_model_costs().unwrap();
        let expected = vec![spend("model/b", 4.0), spend("model/a", 2.0)];
        assert_eq!(appended.daily, expected);
        assert_eq!(appended.monthly, expected);
        let fresh = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert_eq!(fresh.get_period_model_costs().unwrap(), appended);
    }

    #[test]
    fn token_rollups_cap_session_totals_without_losing_rows_or_spend() {
        for split in [false, true] {
            let tmp = TempDir::new().unwrap();
            let config = CostConfig {
                track_per_agent: true,
                daily_limit_usd: 1.0,
                ..enabled_config()
            };
            let tracker = CostTracker::new(config.clone(), tmp.path()).unwrap();
            let amounts = [7, u64::MAX - 7, 7, 1];
            for (index, amount) in amounts.into_iter().enumerate() {
                let mut row = record_at("model", 0.25, Utc::now(), None).usage;
                row.input_tokens = amount;
                row.output_tokens = 0;
                row.total_tokens = amount;
                let alias = if split && index >= 2 {
                    "second"
                } else {
                    "first"
                };
                tracker
                    .record_usage_attributed(
                        row,
                        Some(alias),
                        Some("task".into()),
                        Some("chat".into()),
                    )
                    .unwrap();
                let summary = tracker.get_summary().unwrap();
                assert_eq!(summary.total_tokens, if index == 0 { 7 } else { u64::MAX });
                assert_eq!(summary.request_count, index + 1);
            }
            let summary = tracker.get_summary().unwrap();
            assert_eq!(summary.session_cost_usd, 1.0);
            assert_eq!(summary.by_agent["first"].total_tokens, u64::MAX);
            assert_eq!(summary.by_model["model"].total_tokens, u64::MAX);
            if split {
                assert_eq!(
                    tracker
                        .get_summary_for_agent("second")
                        .unwrap()
                        .total_tokens,
                    8
                );
            }
            assert!(matches!(
                tracker.check_budget(0.01).unwrap(),
                BudgetCheck::Exceeded { .. }
            ));
            drop(tracker);
            let reopened = CostTracker::new(config, tmp.path()).unwrap();
            assert_eq!(reopened.get_summary().unwrap().total_tokens, 0);
            let task = reopened.get_summary_for_task("task").unwrap();
            assert_eq!(task.total_tokens, u64::MAX);
            assert_eq!(task.request_count, 4);
            assert_eq!(task.session_cost_usd, 1.0);
            let records =
                std::fs::read_to_string(resolve_storage_path(tmp.path()).unwrap()).unwrap();
            assert_eq!(
                records
                    .lines()
                    .map(|line| serde_json::from_str::<CostRecord>(line)
                        .unwrap()
                        .usage
                        .total_tokens)
                    .collect::<Vec<_>>(),
                amounts
            );
        }
    }

    #[test]
    fn token_rollups_bound_each_persisted_dimension_independently() {
        let tmp = TempDir::new().unwrap();
        let now = Utc::now();
        let rows = [u64::MAX, 7]
            .into_iter()
            .flat_map(|n| {
                [(n, 0, n, 0), (n, 0, 0, n), (0, n, 0, 0)].map(|(input, output, read, write)| {
                    let mut row = record_at("model", 0.25, now, Some("task"))
                        .with_conversation_id(Some("chat".into()));
                    row.usage.input_tokens = input;
                    row.usage.output_tokens = output;
                    row.usage.cached_input_tokens = read;
                    row.usage.cache_creation_input_tokens = write;
                    row.usage.total_tokens = n;
                    row.usage.reasoning_tokens = (read > 0).then_some(n);
                    row
                })
            })
            .chain([record_at("other", 0.5, now, Some("other"))])
            .collect::<Vec<_>>();
        write_records(&resolve_storage_path(tmp.path()).unwrap(), &rows);
        let tracker = CostTracker::new(
            CostConfig {
                track_per_agent: true,
                ..enabled_config()
            },
            tmp.path(),
        )
        .unwrap();
        let report = tracker.get_conversation_usage(&["chat"]).unwrap();
        assert_eq!(report.cache_reported_input_tokens, u64::MAX);
        assert_eq!(report.reasoning_tokens, Some(u64::MAX));
        assert_eq!(report.reasoning_request_count, 2);
        let chat = report.stats;
        assert_eq!(chat.request_count, 6);
        assert_eq!(chat.cost_usd, 1.5);
        assert_eq!(
            [
                chat.input_tokens,
                chat.output_tokens,
                chat.cached_input_tokens,
                chat.cache_creation_input_tokens,
                chat.total_tokens
            ],
            [u64::MAX; 5]
        );
        let summary = tracker.get_summary_in_bounds(None, None).unwrap();
        assert_eq!(summary.request_count, 7);
        assert_eq!(summary.session_cost_usd, 2.0);
        assert_eq!(summary.total_tokens, u64::MAX);
        let agent = &summary.by_agent["fixture-agent"];
        assert_eq!(
            [
                agent.input_tokens,
                agent.output_tokens,
                agent.cached_input_tokens,
                agent.total_tokens
            ],
            [u64::MAX; 4]
        );
        let monthly = tracker.get_current_month_model_stats().unwrap();
        for model in [
            &monthly["model"],
            &summary.by_model["model"],
            &chat.by_model["model"],
        ] {
            assert_eq!(
                [
                    model.input_tokens,
                    model.output_tokens,
                    model.cached_input_tokens,
                    model.total_tokens
                ],
                [u64::MAX; 4]
            );
        }
        assert_eq!(
            tracker.get_summary_for_task("other").unwrap().total_tokens,
            20
        );
    }

    #[test]
    fn conversation_stats_total_only_the_requested_conversation() {
        let tmp = TempDir::new().unwrap();
        let now = Utc::now();
        let attributed = |model: &str, conversation: Option<&str>| {
            let mut record = record_at(model, 0.5, now, None)
                .with_conversation_id(conversation.map(str::to_string));
            record.usage.cached_input_tokens = 4;
            record.usage.cache_creation_input_tokens = 2;
            record
        };
        let mut unpriced = unpriced_record_at("local/model", 30, now);
        unpriced.conversation_id = Some("chat-1".into());
        write_records(
            &resolve_storage_path(tmp.path()).unwrap(),
            &[
                attributed("model/a", Some("gw_chat-1")),
                attributed("model/b", Some("chat-1")),
                attributed("model/a", Some("gw_chat-2")),
                attributed("model/a", None),
                unpriced,
            ],
        );

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let stats = tracker
            .get_conversation_stats(&["gw_chat-1", "chat-1"])
            .unwrap();

        assert!((stats.cost_usd - 1.0).abs() < 1e-9);
        assert_eq!(stats.input_tokens, 50);
        assert_eq!(stats.output_tokens, 20);
        assert_eq!(stats.cached_input_tokens, 8);
        assert_eq!(stats.cache_creation_input_tokens, 4);
        assert_eq!(stats.total_tokens, 70);
        assert_eq!(stats.unpriced_tokens, 30);
        assert_eq!(stats.request_count, 3);
        assert_eq!(stats.by_model.len(), 3);
        assert_eq!(stats.by_model["model/a"].request_count, 1);
        assert_eq!(
            tracker
                .get_conversation_stats(&["absent"])
                .unwrap()
                .request_count,
            0
        );
    }

    #[test]
    fn conversation_coverage_distinguishes_zero_missing_and_legacy_after_recovery() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        let row = |chat: &str, input, cached, reported: Option<bool>, reasoning| {
            let mut usage = TokenUsage::new("fixture", input, 10, cached, 0., 0., 0.);
            usage.reasoning_tokens = reasoning;
            let record = CostRecord::new("fixture", usage).with_conversation_id(Some(chat.into()));
            let mut value = serde_json::to_value(record).unwrap();
            if let Some(flag) = reported {
                value["cached_input_tokens_reported"] = flag.into();
            }
            value.to_string()
        };
        let content = format!(
            "{}{}\n{}\n{}\n{}\n{}\n",
            row("gw_a", 30, 0, Some(true), Some(0)),
            row("a", 70, 20, None, Some(8)),
            row("a", 100, 0, Some(false), None),
            row("a", 200, 0, None, None),
            row("b", 500, 300, Some(true), Some(100)),
            row("c", 1, 0, None, None)
        );
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        std::fs::write(&path, &content).unwrap();
        let report = tracker.get_conversation_usage(&["gw_a", "a"]).unwrap();
        assert_eq!(report.stats.request_count, 4);
        assert_eq!(report.stats.input_tokens, 400);
        assert_eq!(report.stats.cached_input_tokens, 20);
        assert_eq!(report.cache_reported_input_tokens, 100);
        assert_eq!(report.reasoning_tokens, Some(8));
        assert_eq!(report.reasoning_request_count, 2);
        assert_eq!(report.stats.output_tokens, 40);
        assert_eq!(report.stats.total_tokens, 440);
        let unknown = tracker.get_conversation_usage(&["c"]).unwrap();
        assert_eq!(unknown.cache_reported_input_tokens, 0);
        assert_eq!(unknown.reasoning_tokens, None);
        assert_eq!(unknown.reasoning_request_count, 0);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn conversation_report_keeps_valid_prefix_and_ignores_non_boolean_markers() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        let mut usage = TokenUsage::new("fixture", 10, 3, 0, 0., 0., 0.);
        usage.reasoning_tokens = Some(2);
        let record = CostRecord::new("fixture", usage).with_conversation_id(Some("a".into()));
        let mut row = serde_json::to_value(record).unwrap();
        let mut content = String::new();
        for marker in serde_json::json!(["true", 1, {}, null, true])
            .as_array()
            .unwrap()
        {
            row["cached_input_tokens_reported"] = marker.clone();
            content.push_str(&row.to_string());
        }
        content.push_str("{bad tail\n");
        std::fs::write(&path, &content).unwrap();
        let report = tracker.get_conversation_usage(&["a"]).unwrap();
        assert_eq!(report.stats.request_count, 5);
        assert_eq!(report.stats.input_tokens, 50);
        assert_eq!(report.cache_reported_input_tokens, 10);
        assert_eq!(report.reasoning_tokens, Some(10));
        assert_eq!(report.reasoning_request_count, 5);
        let storage = tracker.lock_storage();
        assert_eq!(storage.for_each_row(|_: ConversationRow| {}).unwrap(), 1);
        assert_eq!(storage.for_each_record(|_| {}).unwrap(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    }

    #[test]
    fn recovers_concatenated_records_from_legacy_ledger() {
        let tmp = TempDir::new().unwrap();
        // Write two real, valid records through the normal (now-atomic) path.
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        tracker
            .record_usage(TokenUsage::new("test/model", 1000, 500, 0, 1.0, 2.0, 0.0))
            .unwrap();
        tracker
            .record_usage(TokenUsage::new("test/model", 2000, 800, 0, 1.0, 2.0, 0.0))
            .unwrap();

        // Simulate the legacy interleaved-write artifact: collapse the two
        // newline-separated records into one concatenated `{..}{..}` line.
        let path = resolve_storage_path(tmp.path()).unwrap();
        let joined: String = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .collect::<Vec<_>>()
            .join("");
        std::fs::write(&path, format!("{joined}\n")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().lines().count(),
            1,
            "ledger should now be a single concatenated line"
        );

        // A fresh storage over the corrupted ledger still recovers both records.
        let storage = CostStorage::new(&path).unwrap();
        let mut count = 0usize;
        storage.for_each_record(|_| count += 1).unwrap();
        assert_eq!(count, 2, "both concatenated records should be recovered");
    }

    #[test]
    fn recovery_helper_accepts_clean_concatenated_records() {
        let first = record_at("test/model-a", 1.0, Utc::now(), Some("task-a"));
        let second = record_at("test/model-b", 2.0, Utc::now(), Some("task-b"));
        let input = format!(
            "{}{}",
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
        let mut recovered = Vec::new();

        let result = CostStorage::recover_concatenated_records::<CostRecord>(&input, |record| {
            recovered.push(record)
        });

        assert!(result.is_ok());
        assert_eq!(recovered.len(), 2);
        assert_eq!(recovered[0].id, first.id);
        assert_eq!(recovered[1].id, second.id);
    }

    #[test]
    fn recovery_helper_returns_error_after_recovering_valid_prefix() {
        let record = record_at("test/model", 1.0, Utc::now(), Some("task-a"));
        let input = format!("{}{{malformed", serde_json::to_string(&record).unwrap());
        let mut recovered = Vec::new();

        let result = CostStorage::recover_concatenated_records::<CostRecord>(&input, |record| {
            recovered.push(record)
        });

        assert!(result.is_err());
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, record.id);
    }

    #[test]
    fn recovery_helper_returns_error_without_recovering_wholly_malformed_input() {
        let mut recovered = Vec::new();

        let result =
            CostStorage::recover_concatenated_records::<CostRecord>("not-json", |record| {
                recovered.push(record)
            });

        assert!(result.is_err());
        assert!(recovered.is_empty());
    }

    #[test]
    fn normalized_usage_keeps_the_original_ledger_shape() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        tracker
            .record_usage_attributed(
                TokenUsage::new("fixture", 10, 2, 0, 1.0, 1.0, 1.0),
                Some("fixture"),
                Some("job".into()),
                Some("conversation".into()),
            )
            .unwrap();
        let line = std::fs::read_to_string(tmp.path().join("state/costs.jsonl")).unwrap();
        let record: CostRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(record.conversation_id.as_deref(), Some("conversation"));
        assert_eq!(record.task_id.as_deref(), Some("job"));
        assert_eq!(line.trim_end(), serde_json::to_string(&record).unwrap());
        assert!(
            serde_json::to_value(record)
                .unwrap()
                .get("cached_input_tokens_reported")
                .is_none()
        );
    }

    #[test]
    fn ledger_cache_marker_preserves_recovery_and_positive_counts() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        for cached in [0, 4] {
            let usage = TokenUsage::new("fixture", 10, 2, cached, 1.0, 1.0, 1.0);
            tracker
                .record_provider_usage_attributed(usage, None, None, None, false)
                .unwrap();
        }
        drop(tracker);
        let path = resolve_storage_path(tmp.path()).unwrap();
        let original = std::fs::read_to_string(&path).unwrap();
        let flags: Vec<_> = original.lines().map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["cached_input_tokens_reported"].as_bool()
        }).collect();
        assert_eq!(flags, [Some(false), Some(true)]);
        let storage = CostStorage::new(&path).unwrap();
        let mut counts = Vec::new();
        assert_eq!(
            storage
                .for_each_record(|r| counts.push(r.usage.cached_input_tokens))
                .unwrap(),
            0
        );
        assert_eq!(counts, [0, 4]);
        let mut recovered = Vec::new();
        CostStorage::recover_concatenated_records::<CostRecord>(&original.replace('\n', ""), |r| {
            recovered.push(r.usage.cached_input_tokens)
        })
        .unwrap();
        assert_eq!(recovered, counts);
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn sync_failure_keeps_all_process_visible_totals_consistent() {
        fn fail_sync(_: &File) -> std::io::Result<()> {
            Err(std::io::Error::other("forced sync failure"))
        }

        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let usage = TokenUsage {
            model: "test/model".to_string(),
            input_tokens: 10,
            output_tokens: 10,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            total_tokens: 20,
            reasoning_tokens: None,
            provider_total_tokens: None,
            provider_cost_usd: None,
            cost_usd: 1.0,
            pricing_available: true,
            unpriced_tokens: 0,
            timestamp: Utc::now(),
        };

        let error = tracker
            .record_usage_with_owned_task_attribution_inner_with_sync(
                usage,
                None,
                Some("task-a".to_string()),
                LedgerContext::default(),
                true,
                fail_sync,
            )
            .unwrap_err();

        assert!(error.to_string().contains("Failed to sync cost storage"));
        let summary = tracker.get_summary().unwrap();
        assert!((summary.session_cost_usd - 1.0).abs() < f64::EPSILON);
        assert!((summary.daily_cost_usd - 1.0).abs() < f64::EPSILON);
        assert!((summary.monthly_cost_usd - 1.0).abs() < f64::EPSILON);
        assert_eq!(summary.total_tokens, 20);
        assert_eq!(summary.request_count, 1);

        let model = summary.by_model.get("test/model").unwrap();
        assert!((model.cost_usd - 1.0).abs() < f64::EPSILON);
        assert_eq!(model.total_tokens, 20);
        assert_eq!(model.request_count, 1);
    }

    #[test]
    fn cost_tracker_initialization() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert!(!tracker.session_id().is_empty());
    }

    #[test]
    fn budget_check_when_disabled() {
        let tmp = TempDir::new().unwrap();
        let config = CostConfig {
            enabled: false,
            ..Default::default()
        };

        let tracker = CostTracker::new(config, tmp.path()).unwrap();
        let check = tracker.check_budget(1000.0).unwrap();
        assert!(matches!(check, BudgetCheck::Allowed));
    }

    #[test]
    fn record_usage_and_get_summary() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

        let usage = TokenUsage::new("test/model", 1000, 500, 0, 1.0, 2.0, 0.0);
        tracker.record_usage(usage).unwrap();

        let summary = tracker.get_summary().unwrap();
        assert_eq!(summary.request_count, 1);
        assert!(summary.session_cost_usd > 0.0);
        assert_eq!(summary.by_model.len(), 1);
    }

    #[test]
    fn model_summary_counts_only_explicitly_unpriced_tokens() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let configured_free = TokenUsage::new("test/model", 100, 50, 0, 0.0, 0.0, 0.0);
        let mut unpriced = TokenUsage::new("test/model", 200, 75, 0, 0.0, 0.0, 0.0);
        unpriced.pricing_available = false;

        tracker.record_usage(configured_free).unwrap();
        tracker.record_usage(unpriced).unwrap();

        let summary = tracker.get_summary().unwrap();
        let model = summary.by_model.get("test/model").unwrap();
        assert_eq!(model.total_tokens, 425);
        assert_eq!(model.unpriced_tokens, 275);
        assert_eq!(model.cost_usd, 0.0);
    }

    #[test]
    fn model_summary_prefers_dimension_level_unpriced_count() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let mut partial = TokenUsage::new("test/model", 100, 20, 0, 2.0, 0.0, 0.0);
        partial.unpriced_tokens = 20;
        partial.pricing_available = false;

        tracker.record_usage(partial).unwrap();

        let summary = tracker.get_summary().unwrap();
        let model = summary.by_model.get("test/model").unwrap();
        assert_eq!(model.total_tokens, 120);
        assert_eq!(model.unpriced_tokens, 20);
    }

    #[test]
    fn first_record_after_lazy_init_is_counted_once() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

        let usage = TokenUsage::new("test/model", 1000, 500, 0, 1.0, 2.0, 0.0);
        let expected_cost = usage.cost_usd;
        tracker.record_usage(usage).unwrap();

        let summary = tracker.get_summary().unwrap();
        assert!((summary.daily_cost_usd - expected_cost).abs() < 1e-9);
        assert!((summary.monthly_cost_usd - expected_cost).abs() < 1e-9);
    }

    #[test]
    fn record_usage_with_task_attribution_summarizes_from_ledger() {
        let tmp = TempDir::new().unwrap();
        let mut config = enabled_config();
        config.track_per_agent = true;
        let tracker = CostTracker::new(config, tmp.path()).unwrap();

        tracker
            .record_usage_with_task_attribution(
                TokenUsage::new("test/model", 1000, 500, 0, 1.0, 2.0, 0.0),
                Some("agent-a"),
                Some("goal-a"),
            )
            .unwrap();
        tracker
            .record_usage_with_task_attribution(
                TokenUsage::new("test/model", 2000, 500, 0, 1.0, 2.0, 0.0),
                Some("agent-a"),
                Some("goal-b"),
            )
            .unwrap();

        let summary = tracker.get_summary_for_task("goal-a").unwrap();

        assert_eq!(summary.request_count, 1);
        assert_eq!(summary.total_tokens, 1500);
        assert!(summary.session_cost_usd > 0.0);
        assert_eq!(
            summary
                .by_agent
                .get("agent-a")
                .map(|stats| stats.request_count),
            Some(1)
        );
    }

    #[test]
    fn task_usage_totals_report_pricing_reliability_from_ledger() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let mut unpriced = TokenUsage::new("test/unpriced", 1000, 500, 0, 0.0, 0.0, 0.0);
        unpriced.pricing_available = false;

        tracker
            .record_usage_with_task_attribution(unpriced, Some("agent-a"), Some("goal-a"))
            .unwrap();
        tracker
            .record_usage_with_task_attribution(
                TokenUsage::new("test/priced", 500, 250, 0, 1.0, 2.0, 0.0),
                Some("agent-a"),
                Some("goal-a"),
            )
            .unwrap();

        let (tokens, cost, pricing_available) = tracker
            .get_usage_totals_for_task_with_pricing("goal-a")
            .unwrap();

        assert_eq!(tokens, 2_250);
        assert!(cost > 0.0);
        assert!(!pricing_available);
    }

    #[test]
    fn strict_task_usage_totals_reject_malformed_task_ledger_rows() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{not-json}\n").unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .is_err(),
            "Goal admission must fail closed rather than treating malformed JSONL as no usage"
        );
    }

    #[cfg(unix)]
    #[test]
    fn strict_task_usage_totals_reject_inaccessible_ledger() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        tracker
            .record_usage_with_task_attribution(
                TokenUsage::new("test/model", 2, 1, 0, 1.0, 1.0, 0.0),
                Some("agent-a"),
                Some("goal-a"),
            )
            .unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(path.file_name().unwrap(), &path).unwrap();

        assert!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .is_err(),
            "an unreadable ledger must not be treated as an empty ledger"
        );
    }

    #[cfg(unix)]
    #[test]
    fn strict_task_usage_totals_reject_dangling_ledger_link() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("missing-ledger", &path).unwrap();
        assert!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .is_err()
        );
    }

    #[test]
    fn strict_task_usage_totals_mark_unpriced_tokens_without_flag_as_incomplete() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut usage = TokenUsage::new("test/model", 2, 1, 0, 0.0, 0.0, 0.0);
        usage.unpriced_tokens = 3;
        let record = CostRecord::with_attribution(
            "session-a",
            Some("agent-a".into()),
            Some("goal-a".into()),
            usage,
        );
        let row = serde_json::to_value(record).unwrap();
        for omit_flag in [false, true] {
            let mut row = row.clone();
            if omit_flag {
                row["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove("pricing_available");
            }
            fs::write(&path, format!("{row}\n")).unwrap();
            let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

            assert_eq!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing("goal-a")
                    .unwrap(),
                (3, 0.0, false),
                "explicit unpriced tokens must override the compatibility pricing flag"
            );
        }
    }

    #[test]
    fn strict_task_usage_totals_accept_a_pristine_absent_ledger() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .unwrap(),
            (0, 0.0, true)
        );
    }

    #[test]
    fn strict_task_usage_totals_preserve_legacy_pricing_defaults() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let record = CostRecord::with_attribution(
            "session-a",
            Some("agent-a".into()),
            Some("goal-a".into()),
            TokenUsage::new("test/model", 2, 1, 0, 0.0, 0.0, 0.0),
        );
        let mut row = serde_json::to_value(record).unwrap();
        let usage = row["usage"].as_object_mut().unwrap();
        usage.remove("unpriced_tokens");
        usage.remove("pricing_available");
        fs::write(&path, format!("{row}\n")).unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .unwrap(),
            (3, 0.0, true)
        );
    }

    #[test]
    fn strict_task_usage_totals_accept_recoverable_ledger_formatting() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let first = CostRecord::with_attribution(
            "session-a",
            Some("agent-a".into()),
            Some("goal-a".into()),
            TokenUsage::new("test/model", 2, 1, 0, 0.0, 0.0, 0.0),
        );
        let other = CostRecord::with_attribution(
            "session-b",
            Some("agent-b".into()),
            Some("goal-b".into()),
            TokenUsage::new("test/model", 8, 2, 0, 0.0, 0.0, 0.0),
        );
        let mut unpriced = TokenUsage::new("test/model", 3, 1, 0, 0.0, 0.0, 0.0);
        unpriced.pricing_available = false;
        let last = CostRecord::with_attribution(
            "session-a",
            Some("agent-a".into()),
            Some("goal-a".into()),
            unpriced,
        );
        fs::write(
            &path,
            format!(
                " \n{}{}\n\t\n{}\n",
                serde_json::to_string(&first).unwrap(),
                serde_json::to_string(&other).unwrap(),
                serde_json::to_string(&last).unwrap()
            ),
        )
        .unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .unwrap(),
            (7, 0.0, false)
        );
    }

    #[test]
    fn strict_task_usage_totals_reject_a_torn_concatenated_record() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let first = CostRecord::with_attribution(
            "session-a",
            Some("agent-a".into()),
            Some("goal-a".into()),
            TokenUsage::new("test/model", 2, 1, 0, 0.0, 0.0, 0.0),
        );
        fs::write(
            &path,
            format!("{}{{\"usage\":", serde_json::to_string(&first).unwrap()),
        )
        .unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .is_err(),
            "a readable prefix must not make a torn ledger complete"
        );
    }

    #[test]
    fn strict_task_usage_totals_reject_inconsistent_task_usage() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut usage = TokenUsage::new("test/model", 2, 1, 0, 1.0, 1.0, 0.0);
        usage.total_tokens = 2;
        let record = CostRecord::with_attribution(
            "session-a",
            Some("agent-a".into()),
            Some("goal-a".into()),
            usage,
        );
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&record).unwrap()),
        )
        .unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .is_err(),
            "Goal admission must reject a task ledger row whose total disagrees with its components"
        );
    }

    #[test]
    fn strict_task_usage_totals_reject_cache_writes_outside_uncached_input() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut usage =
            TokenUsage::new_with_cache_write("test/model", 5, 4, 0, 1, 1.0, 1.0, 1.0, 1.0);
        usage.cache_creation_input_tokens = 2;
        let record = CostRecord::with_attribution(
            "session-a",
            Some("agent-a".into()),
            Some("goal-a".into()),
            usage,
        );
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&record).unwrap()),
        )
        .unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        assert!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .is_err(),
            "Goal admission must reject a cache-write band outside the uncached input band"
        );
    }

    #[test]
    fn strict_task_usage_totals_accept_nonzero_usage_with_explicit_zero_cost() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        tracker
            .record_usage_with_task_attribution(
                TokenUsage::new("test/free-model", 2, 1, 0, 0.0, 0.0, 0.0),
                Some("agent-a"),
                Some("goal-a"),
            )
            .unwrap();

        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .unwrap(),
            (3, 0.0, true),
            "a resolved zero-dollar route remains complete when its token usage is nonzero"
        );
    }

    #[test]
    fn required_global_tracker_opens_the_canonical_ledger_while_disabled() {
        let tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());
        let tracker = CostTracker::resolve_global_required(
            &trackers,
            CostConfig {
                enabled: false,
                ..Default::default()
            },
            tmp.path(),
        )
        .expect("Goal accounting requires a tracker even when ordinary tracking is disabled");

        tracker
            .record_scoped_usage_with_owned_task_attribution(
                TokenUsage::new("test/model", 1, 1, 0, 1.0, 1.0, 0.0),
                Some("agent-a"),
                Some("goal-a".into()),
            )
            .unwrap();

        assert_eq!(
            tracker
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .unwrap()
                .0,
            2
        );
    }

    #[test]
    fn normalized_single_event_batch_retains_route_without_claiming_cache_presence() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(
            CostConfig {
                enabled: false,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        tracker
            .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                vec![(
                    TokenUsage::new("served-model", 2, 1, 0, 0.0, 0.0, 0.0),
                    "openai.fallback".into(),
                )],
                Some("agent-a"),
                Some("goal-a".into()),
                None,
            )
            .unwrap();

        let path = resolve_storage_path(tmp.path()).unwrap();
        let line = fs::read_to_string(path).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert!(raw.get("cached_input_tokens_reported").is_none());
        let record: CostRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(record.task_id.as_deref(), Some("goal-a"));
        assert_eq!(record.provider_ref.as_deref(), Some("openai.fallback"));
    }

    #[test]
    fn scoped_task_usage_batch_retains_event_order_and_actual_routes() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(
            CostConfig {
                enabled: false,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        tracker
            .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                vec![
                    (
                        TokenUsage::new("first-model", 2, 1, 0, 0.0, 0.0, 0.0),
                        "openai.primary".to_owned(),
                    ),
                    (
                        TokenUsage::new("second-model", 3, 2, 0, 0.0, 0.0, 0.0),
                        "openai.fallback".to_owned(),
                    ),
                ],
                Some("agent-a"),
                Some("goal-a".to_owned()),
                None,
            )
            .unwrap();

        let path = resolve_storage_path(tmp.path()).unwrap();
        let records: Vec<CostRecord> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].usage.model, "first-model");
        assert_eq!(records[0].provider_ref.as_deref(), Some("openai.primary"));
        assert_eq!(records[1].usage.model, "second-model");
        assert_eq!(records[1].provider_ref.as_deref(), Some("openai.fallback"));
        assert_eq!(tracker.get_summary().unwrap().request_count, 2);
    }

    #[test]
    fn conversation_reader_preserves_scoped_routes_and_cache_evidence_after_reopen() {
        let tmp = TempDir::new().unwrap();
        let config = CostConfig {
            track_per_agent: true,
            ..enabled_config()
        };
        let tracker = CostTracker::new(config.clone(), tmp.path()).unwrap();
        let mut first = TokenUsage::new("model", 10, 2, 0, 2.0, 3.0, 1.0);
        first.reasoning_tokens = Some(0);
        let second = TokenUsage::new("model", 10, 2, 0, 2.0, 3.0, 1.0);
        let mut ordinary = TokenUsage::new("model", 20, 3, 5, 2.0, 3.0, 1.0);
        ordinary.reasoning_tokens = Some(7);
        let expected_cost = first.cost_usd + second.cost_usd + ordinary.cost_usd;

        tracker
            .record_scoped_provider_usage_batch(
                vec![
                    (first, "primary".to_owned(), true),
                    (second, "fallback".to_owned(), false),
                ],
                Some("agent"),
                Some("goal".to_owned()),
                Some("conversation".to_owned()),
            )
            .unwrap();
        tracker
            .record_usage_attributed(
                ordinary,
                Some("agent"),
                None,
                Some("conversation".to_owned()),
            )
            .unwrap();

        let path = resolve_storage_path(tmp.path()).unwrap();
        let content = fs::read_to_string(&path).unwrap();
        let rows: Vec<serde_json::Value> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["cached_input_tokens_reported"], true);
        assert_eq!(rows[1]["cached_input_tokens_reported"], false);
        assert!(rows[2].get("cached_input_tokens_reported").is_none());
        for (row, route) in rows.iter().zip([Some("primary"), Some("fallback"), None]) {
            let direct: CostRecord = serde_json::from_value(row.clone()).unwrap();
            let converted = serde_json::from_value::<ConversationRow>(row.clone())
                .unwrap()
                .into_record();
            assert_eq!(direct.provider_ref.as_deref(), route);
            assert_eq!(
                serde_json::to_value(converted).unwrap(),
                serde_json::to_value(direct).unwrap()
            );
        }

        let mut legacy = rows[2].clone();
        legacy["task_id"] = serde_json::json!("legacy-goal");
        let direct: CostRecord = serde_json::from_value(legacy.clone()).unwrap();
        let converted = serde_json::from_value::<ConversationRow>(legacy)
            .unwrap()
            .into_record();
        assert_eq!(converted.task_id.as_deref(), Some("legacy-goal"));
        assert_eq!(
            serde_json::to_value(converted).unwrap(),
            serde_json::to_value(direct).unwrap()
        );
        let mut invalid = rows[0].clone();
        invalid["provider_ref"] = serde_json::json!(42);
        assert!(serde_json::from_value::<CostRecord>(invalid.clone()).is_err());
        assert!(serde_json::from_value::<ConversationRow>(invalid).is_err());

        drop(tracker);
        let reopened = CostTracker::new(config, tmp.path()).unwrap();
        let report = reopened.get_conversation_usage(&["conversation"]).unwrap();
        assert_eq!(report.stats.request_count, 3);
        assert_eq!(report.stats.input_tokens, 40);
        assert_eq!(report.stats.output_tokens, 7);
        assert_eq!(report.stats.total_tokens, 47);
        assert_eq!(report.stats.cached_input_tokens, 5);
        assert_eq!(report.cache_reported_input_tokens, 30);
        assert_eq!(report.reasoning_tokens, Some(7));
        assert_eq!(report.reasoning_request_count, 2);
        assert!((report.stats.cost_usd - expected_cost).abs() < f64::EPSILON);
        assert_eq!(report.stats.by_model.len(), 1);
        let stats = reopened.get_conversation_stats(&["conversation"]).unwrap();
        assert_eq!(
            serde_json::to_value(stats).unwrap(),
            serde_json::to_value(report.stats).unwrap()
        );
        assert_eq!(
            reopened
                .get_strict_usage_totals_for_task_with_pricing("goal")
                .unwrap()
                .0,
            24
        );
        assert_eq!(fs::read_to_string(path).unwrap(), content);
    }

    #[test]
    fn conversation_cache_coverage_preserves_reported_zero_when_unpriced() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        for (conversation, reported) in [("reported", true), ("missing", false)] {
            let mut usage = TokenUsage::new("model", 42, 2, 0, 0.0, 0.0, 0.0);
            usage.pricing_available = false;
            usage.unpriced_tokens = 44;
            tracker
                .record_scoped_provider_usage_batch(
                    vec![(usage, "route".to_owned(), reported)],
                    None,
                    Some("goal".to_owned()),
                    Some(conversation.to_owned()),
                )
                .unwrap();
        }
        let reported = tracker.get_conversation_usage(&["reported"]).unwrap();
        let missing = tracker.get_conversation_usage(&["missing"]).unwrap();
        assert_eq!(reported.stats.unpriced_tokens, 44);
        assert_eq!(missing.stats.unpriced_tokens, 44);
        assert_eq!(reported.cache_reported_input_tokens, 42);
        assert_eq!(missing.cache_reported_input_tokens, 0);
    }

    #[test]
    fn scoped_task_usage_batch_preserves_conversation_and_omits_absent_id() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let event = |provider: &str| {
            (
                TokenUsage::new("model", 2, 1, 0, 0.0, 0.0, 0.0),
                provider.to_owned(),
            )
        };
        tracker
            .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                vec![event("primary"), event("fallback")],
                Some("agent"),
                Some("goal".to_owned()),
                Some("conversation".to_owned()),
            )
            .unwrap();
        tracker
            .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                vec![event("unbound")],
                Some("agent"),
                Some("goal".to_owned()),
                None,
            )
            .unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        let rows: Vec<serde_json::Value> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["provider_ref"], "primary");
        assert_eq!(rows[1]["provider_ref"], "fallback");
        assert_eq!(rows[0]["conversation_id"], "conversation");
        assert_eq!(rows[1]["conversation_id"], "conversation");
        assert!(rows[2].get("conversation_id").is_none());
    }

    #[test]
    fn scoped_task_usage_batch_syncs_once_after_every_event_is_appended() {
        static SYNC_CALLS: AtomicUsize = AtomicUsize::new(0);

        fn count_sync(_: &File) -> std::io::Result<()> {
            SYNC_CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        SYNC_CALLS.store(0, Ordering::SeqCst);
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        tracker
            .record_scoped_usage_batch_with_owned_task_and_provider_attribution_with_sync(
                vec![
                    (
                        TokenUsage::new("first-model", 2, 1, 0, 0.0, 0.0, 0.0),
                        "openai.primary".to_owned(),
                    ),
                    (
                        TokenUsage::new("second-model", 3, 2, 0, 0.0, 0.0, 0.0),
                        "openai.fallback".to_owned(),
                    ),
                ],
                Some("agent-a"),
                Some("goal-a".to_owned()),
                None,
                count_sync,
                crate::migration::sync_directory,
            )
            .unwrap();

        assert_eq!(SYNC_CALLS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn scoped_batch_syncs_file_then_state_then_data_directory() {
        use std::cell::RefCell;

        #[derive(Debug, PartialEq, Eq)]
        enum SyncStep {
            File,
            Directory(PathBuf),
        }

        thread_local! {
            static STEPS: RefCell<Vec<SyncStep>> = const { RefCell::new(Vec::new()) };
        }

        fn record_file(_: &File) -> std::io::Result<()> {
            STEPS.with_borrow_mut(|steps| steps.push(SyncStep::File));
            Ok(())
        }

        fn fail_file(file: &File) -> std::io::Result<()> {
            record_file(file)?;
            Err(std::io::Error::other("fixture file sync failure"))
        }

        fn record_directory(path: &Path) -> Result<()> {
            STEPS.with_borrow_mut(|steps| steps.push(SyncStep::Directory(path.to_path_buf())));
            Ok(())
        }

        fn fail_directory(path: &Path) -> Result<()> {
            record_directory(path)?;
            anyhow::bail!("fixture directory sync failure");
        }

        // Existing names need the same ordering, whether an ordinary append
        // or the legacy migration created them before this batch.
        for (existing, legacy, file_failure, directory_failure) in [
            (false, false, false, false),
            (true, false, false, false),
            (true, true, false, false),
            (false, false, true, false),
            (false, false, false, true),
        ] {
            let temp = TempDir::new().unwrap();
            if legacy {
                let path = temp.path().join(".zeroclaw").join("costs.db");
                fs::create_dir(path.parent().unwrap()).unwrap();
                let mut wire =
                    serde_json::to_string(&record_at("legacy", 0.0, Utc::now(), None)).unwrap();
                wire.push('\n');
                fs::write(&path, wire).unwrap();
            }
            let tracker = CostTracker::new(enabled_config(), temp.path()).unwrap();
            if existing && !legacy {
                tracker
                    .record_usage(TokenUsage::new("ordinary", 1, 1, 0, 0.0, 0.0, 0.0))
                    .unwrap();
            }
            let state = temp.path().join("state");
            assert_eq!(state.join("costs.jsonl").exists(), existing);
            STEPS.with_borrow_mut(Vec::clear);
            let result = tracker
                .record_scoped_usage_batch_with_owned_task_and_provider_attribution_with_sync(
                    vec![(
                        TokenUsage::new("goal-model", 3, 2, 0, 0.0, 0.0, 0.0),
                        "provider".to_owned(),
                    )],
                    Some("agent"),
                    Some("goal".to_owned()),
                    None,
                    if file_failure { fail_file } else { record_file },
                    if directory_failure {
                        fail_directory
                    } else {
                        record_directory
                    },
                );
            assert_eq!(result.is_err(), file_failure || directory_failure);
            let mut expected = vec![SyncStep::File];
            if !file_failure {
                expected.push(SyncStep::Directory(state));
                if !directory_failure {
                    expected.push(SyncStep::Directory(temp.path().to_path_buf()));
                }
            }
            assert_eq!(STEPS.with_borrow_mut(std::mem::take), expected);
        }
    }

    #[test]
    fn containing_directory_resolves_bare_relative_names() {
        let state = containing_directory(Path::new("state/costs.jsonl"));
        assert_eq!(state, Path::new("state"));
        assert_eq!(containing_directory(state), Path::new("."));
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_append_does_not_require_directory_sync() {
        let temp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), temp.path()).unwrap();
        let state = temp.path().join("state");
        if let Some(result) = with_unsyncable_cost_directory(&state, || {
            tracker.record_usage(TokenUsage::new("ordinary", 1, 1, 0, 0.0, 0.0, 0.0))
        }) {
            result.unwrap();
            assert_eq!(
                fs::read_to_string(state.join("costs.jsonl"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn scoped_batch_reports_directory_sync_failure_after_append() {
        for existing_ledger in [false, true] {
            for lock_state_directory in [false, true] {
                let temp = TempDir::new().unwrap();
                let tracker = CostTracker::new(enabled_config(), temp.path()).unwrap();
                if existing_ledger {
                    tracker
                        .record_usage(TokenUsage::new("ordinary", 1, 1, 0, 0.0, 0.0, 0.0))
                        .unwrap();
                }
                let state = temp.path().join("state");
                let locked_dir = if lock_state_directory {
                    state.as_path()
                } else {
                    temp.path()
                };
                let append = |model, input| {
                    tracker.record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                        vec![(
                            TokenUsage::new(model, input, 2, 0, 0.0, 0.0, 0.0),
                            "provider".to_owned(),
                        )],
                        Some("agent"),
                        Some("goal".to_owned()),
                        None,
                    )
                };

                let Some(first) = with_unsyncable_cost_directory(locked_dir, || append("first", 4))
                else {
                    return;
                };
                let error = first.expect_err("a failed directory sync must not report settlement");
                assert!(format!("{error:#}").contains("sync directory entries for cost storage"));
                assert_eq!(
                    tracker
                        .get_strict_usage_totals_for_task_with_pricing("goal")
                        .unwrap()
                        .0,
                    6
                );

                append("second", 7).unwrap();
                assert_eq!(
                    tracker
                        .get_strict_usage_totals_for_task_with_pricing("goal")
                        .unwrap()
                        .0,
                    15
                );
                let raw = fs::read_to_string(state.join("costs.jsonl")).unwrap();
                let goal_rows: Vec<_> = raw
                    .lines()
                    .map(|line| serde_json::from_str::<CostRecord>(line).unwrap())
                    .filter(|record| record.task_id.as_deref() == Some("goal"))
                    .map(|record| record.usage.model)
                    .collect();
                assert_eq!(goal_rows, ["first", "second"]);
            }
        }
    }

    #[test]
    fn scoped_batch_overflow_preserves_rows_and_saturates_reporting() {
        for prepopulate in [false, true] {
            let tmp = TempDir::new().unwrap();
            let mut config = enabled_config();
            config.track_per_agent = true;
            let tracker = CostTracker::new(config, tmp.path()).unwrap();
            let usage = |tokens| TokenUsage::new("model", tokens, 0, 0, 0.0, 0.0, 0.0);
            if prepopulate {
                tracker
                    .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                        vec![(usage(1), "provider".into())],
                        Some("agent"),
                        Some("goal".into()),
                        None,
                    )
                    .unwrap();
            }
            tracker
                .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                    vec![
                        (usage(u64::MAX), "provider".into()),
                        (usage(1), "provider".into()),
                    ],
                    Some("agent"),
                    Some("goal".into()),
                    None,
                )
                .unwrap();

            let count = if prepopulate { 3 } else { 2 };
            let summary = tracker.get_summary().unwrap();
            assert_eq!(summary.total_tokens, u64::MAX);
            assert_eq!(summary.request_count, count);
            assert_eq!(summary.by_model["model"].total_tokens, u64::MAX);
            assert_eq!(summary.by_agent["agent"].total_tokens, u64::MAX);
            assert_eq!(
                tracker
                    .get_summary_in_bounds(None, None)
                    .unwrap()
                    .total_tokens,
                u64::MAX
            );
            assert_eq!(
                tracker.get_summary_for_task("goal").unwrap().total_tokens,
                u64::MAX
            );
            assert!(
                tracker
                    .get_strict_usage_totals_for_task_with_pricing("goal")
                    .is_err()
            );
            let path = resolve_storage_path(tmp.path()).unwrap();
            assert_eq!(fs::read_to_string(path).unwrap().lines().count(), count);
        }
    }

    #[test]
    fn scoped_task_usage_batch_counts_toward_agent_daily_ceiling() {
        // A scoped batch must count against the attributed agent's ceiling.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let now = Utc::now();
        base.record_scoped_usage_batch_with_owned_task_and_provider_attribution(
            vec![
                (usage_costing_at(1.25, now), "provider.primary".to_owned()),
                (usage_costing_at(0.75, now), "provider.fallback".to_owned()),
            ],
            Some("main"),
            Some("goal-a".to_owned()),
            None,
        )
        .unwrap();

        match base
            .derived_for_agent("main", 1.0)
            .check_budget(0.0)
            .unwrap()
        {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert_eq!(agent_alias.as_deref(), Some("main"));
                assert!((current_usd - 2.0).abs() < 1e-9);
            }
            other => panic!("expected main's $1 ceiling to be exceeded, got {other:?}"),
        }
        assert!(!matches!(
            base.derived_for_agent("other", 1.0)
                .check_budget(0.0)
                .unwrap(),
            BudgetCheck::Exceeded { .. }
        ));
        assert!((base.get_summary().unwrap().daily_cost_usd - 2.0).abs() < 1e-9);
    }

    #[test]
    fn scoped_task_usage_batch_per_agent_cache_matches_ledger_and_rebuild() {
        // Batch, single, and unattributed appends must agree with the ledger oracle.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let now = Utc::now();
        base.record_scoped_usage_batch_with_owned_task_and_provider_attribution(
            vec![(usage_costing_at(1.0, now), "provider.batch".to_owned())],
            Some("main"),
            Some("goal-a".to_owned()),
            None,
        )
        .unwrap();
        base.record_usage_with_agent(usage_costing_at(2.0, now), Some("other"))
            .unwrap();
        base.record_scoped_usage_batch_with_owned_task_and_provider_attribution(
            vec![(usage_costing_at(3.0, now), "provider.unassigned".to_owned())],
            None,
            Some("goal-a".to_owned()),
            None,
        )
        .unwrap();

        let path = resolve_storage_path(tmp.path()).unwrap();
        let mut storage = base.lock_storage();
        assert!(storage.aggregates_current);
        assert_eq!(storage.daily_cost_by_agent, ledger_daily_by_agent(&path));
        let before_rebuild = storage.daily_cost_by_agent.clone();
        let period = ReportingPeriod::current();
        storage
            .rebuild_aggregates(period.day, period.year, period.month)
            .unwrap();
        assert_eq!(storage.daily_cost_by_agent, before_rebuild);
    }

    #[test]
    fn scoped_task_usage_batch_prior_day_record_invalidates_day_cache() {
        // An off-day batch row invalidates the day cache before later reads.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let now = Utc::now();
        let today_cost = 0.75;
        base.record_scoped_usage_batch_with_owned_task_and_provider_attribution(
            vec![
                (
                    usage_costing_at(1.25, now - Duration::days(2)),
                    "provider.prior".to_owned(),
                ),
                (
                    usage_costing_at(today_cost, now),
                    "provider.today".to_owned(),
                ),
            ],
            Some("main"),
            Some("goal-a".to_owned()),
            None,
        )
        .unwrap();

        {
            let storage = base.lock_storage();
            assert!(!storage.aggregates_current);
        }
        let expected = HashMap::from([("main".to_owned(), today_cost)]);
        let mut storage = base.lock_storage();
        storage.ensure_period_cache_current().unwrap();
        assert_eq!(
            storage.daily_cost_by_agent,
            ledger_daily_by_agent(&storage.path)
        );
        assert_eq!(storage.daily_cost_by_agent, expected);
        assert!((storage.daily_cost_usd - today_cost).abs() < 1e-9);
    }

    #[test]
    fn scoped_task_usage_batch_without_per_agent_tracking_stays_unattributed() {
        // A disabled per-agent mode must discard the supplied batch alias.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: false,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let now = Utc::now();
        base.record_scoped_usage_batch_with_owned_task_and_provider_attribution(
            vec![
                (usage_costing_at(1.25, now), "provider.one".to_owned()),
                (usage_costing_at(0.75, now), "provider.two".to_owned()),
            ],
            Some("main"),
            Some("goal-a".to_owned()),
            None,
        )
        .unwrap();

        let path = resolve_storage_path(tmp.path()).unwrap();
        let records: Vec<CostRecord> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(records.iter().all(|record| record.agent_alias.is_none()));
        let storage = base.lock_storage();
        assert!(storage.daily_cost_by_agent.is_empty());
        assert!((storage.daily_cost_usd - 2.0).abs() < 1e-9);
    }

    #[test]
    fn scoped_task_usage_batch_sync_failure_keeps_per_agent_totals_consistent() {
        // An appended batch remains visible to every total when sync fails.
        fn fail_sync(_: &File) -> std::io::Result<()> {
            Err(std::io::Error::other("forced sync failure"))
        }

        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let now = Utc::now();
        let error = base
            .record_scoped_usage_batch_with_owned_task_and_provider_attribution_with_sync(
                vec![
                    (usage_costing_at(1.0, now), "provider.one".to_owned()),
                    (usage_costing_at(1.0, now), "provider.two".to_owned()),
                ],
                Some("main"),
                Some("goal-a".to_owned()),
                None,
                fail_sync,
                crate::migration::sync_directory,
            )
            .unwrap_err();

        assert!(error.to_string().contains("Failed to sync cost storage"));
        let path = resolve_storage_path(tmp.path()).unwrap();
        let records: Vec<CostRecord> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert!(
            records
                .iter()
                .all(|record| record.agent_alias.as_deref() == Some("main"))
        );
        let storage = base.lock_storage();
        assert_eq!(storage.daily_cost_by_agent, ledger_daily_by_agent(&path));
        assert!((storage.daily_cost_by_agent["main"] - 2.0).abs() < 1e-9);
        drop(storage);
        match base
            .derived_for_agent("main", 1.0)
            .check_budget(0.0)
            .unwrap()
        {
            BudgetCheck::Exceeded { current_usd, .. } => {
                assert!((current_usd - 2.0).abs() < 1e-9);
            }
            other => panic!("expected main's $1 ceiling to be exceeded, got {other:?}"),
        }
    }

    #[test]
    fn scoped_task_usage_batch_on_frozen_chain_scope_matches_single_writer() {
        // A frozen descendant mode must credit ancestors for every batch event.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let now = Utc::now();
        base.record_usage_with_agent(usage_costing_at(6.0, now), Some("parent"))
            .unwrap();
        let parent_scope = base.derived_for_agent("parent", 5.0);
        let child = base.derived_for_agent_in_chain(
            "child",
            8.0,
            parent_scope.subtree_chain_for_children(),
        );

        let mut reloaded = base.config();
        reloaded.track_per_agent = false;
        base.update_config(reloaded);
        child
            .record_scoped_usage_batch_with_owned_task_and_provider_attribution(
                vec![
                    (usage_costing_at(0.5, now), "provider.one".to_owned()),
                    (usage_costing_at(0.5, now), "provider.two".to_owned()),
                ],
                Some("child"),
                Some("goal-a".to_owned()),
                None,
            )
            .unwrap();

        assert!((base.get_summary_for_agent("child").unwrap().daily_cost_usd - 1.0).abs() < 1e-9);
        for tracker in [&parent_scope, &child] {
            match tracker.check_budget(0.0).unwrap() {
                BudgetCheck::Exceeded {
                    current_usd,
                    agent_alias,
                    ..
                } => {
                    assert_eq!(agent_alias.as_deref(), Some("parent"));
                    assert!((current_usd - 7.0).abs() < 1e-9);
                }
                other => panic!("expected parent's $5 ceiling to be exceeded, got {other:?}"),
            }
        }
    }

    #[test]
    fn required_global_tracker_binds_each_ledger_to_its_own_tracker() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());

        let tracker_a =
            CostTracker::resolve_global_required(&trackers, enabled_config(), first.path())
                .expect("first required tracker opens its canonical ledger");
        let tracker_b =
            CostTracker::resolve_global_required(&trackers, enabled_config(), second.path())
                .expect("second required tracker opens its own canonical ledger");

        assert!(!Arc::ptr_eq(&tracker_a, &tracker_b));

        tracker_b
            .record_scoped_usage_with_owned_task_attribution(
                TokenUsage::new("test/model", 1, 1, 0, 1.0, 1.0, 0.0),
                Some("agent-b"),
                Some("goal-b".into()),
            )
            .unwrap();

        assert_eq!(
            tracker_b
                .get_strict_usage_totals_for_task_with_pricing("goal-b")
                .unwrap()
                .0,
            2
        );
        assert_eq!(
            tracker_a
                .get_strict_usage_totals_for_task_with_pricing("goal-b")
                .unwrap()
                .0,
            0
        );

        let tracker_a_again =
            CostTracker::resolve_global_required(&trackers, enabled_config(), first.path())
                .expect("re-resolving ledger A returns its existing tracker");
        assert!(Arc::ptr_eq(&tracker_a, &tracker_a_again));
    }

    #[test]
    fn ordinary_and_required_resolution_share_one_tracker_per_ledger() {
        let tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());
        let disabled = CostConfig {
            enabled: false,
            ..Default::default()
        };

        let required =
            CostTracker::resolve_global_required(&trackers, disabled.clone(), tmp.path())
                .expect("required resolution opens the ledger while ordinary tracking is disabled");
        let ordinary = CostTracker::resolve_global(&trackers, disabled, tmp.path())
            .expect("ordinary resolution reuses the resident tracker");

        assert!(Arc::ptr_eq(&required, &ordinary));
        assert!(matches!(
            required.check_budget(1.0).unwrap(),
            BudgetCheck::Allowed
        ));

        required
            .record_scoped_usage_with_owned_task_attribution(
                TokenUsage::new("test/model", 1, 1, 0, 1.0, 1.0, 0.0),
                Some("agent-a"),
                Some("goal-a".into()),
            )
            .unwrap();
        assert_eq!(
            required
                .get_strict_usage_totals_for_task_with_pricing("goal-a")
                .unwrap()
                .0,
            2,
            "required accounting persists task usage while ordinary budgeting stays disabled"
        );
    }

    #[test]
    fn task_usage_totals_include_appended_records() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

        let empty = tracker.get_summary_for_task("goal-a").unwrap();
        assert_eq!(empty.request_count, 0);

        tracker
            .record_usage_with_task_attribution(
                TokenUsage::new("test/priced", 1000, 500, 0, 1.0, 2.0, 0.0),
                Some("agent-a"),
                Some("goal-a"),
            )
            .unwrap();
        let (tokens, cost, pricing_available) = tracker
            .get_usage_totals_for_task_with_pricing("goal-a")
            .unwrap();
        assert_eq!(tokens, 1_500);
        assert!(cost > 0.0);
        assert!(pricing_available);

        let mut unpriced = TokenUsage::new("test/unpriced", 500, 250, 0, 0.0, 0.0, 0.0);
        unpriced.pricing_available = false;
        tracker
            .record_usage_with_task_attribution(unpriced, Some("agent-a"), Some("goal-a"))
            .unwrap();

        let summary = tracker.get_summary_for_task("goal-a").unwrap();
        assert_eq!(summary.request_count, 2);
        assert_eq!(summary.total_tokens, 2_250);
        assert_eq!(
            summary
                .by_agent
                .get("agent-a")
                .map(|stats| stats.request_count),
            Some(2)
        );
        let (tokens, _cost, pricing_available) = tracker
            .get_usage_totals_for_task_with_pricing("goal-a")
            .unwrap();
        assert_eq!(tokens, 2_250);
        assert!(
            !pricing_available,
            "one unpriced row must make task cost-budget enforcement fail closed"
        );
    }

    #[test]
    fn task_usage_totals_read_legacy_recovered_records() {
        let tmp = TempDir::new().unwrap();
        let path = resolve_storage_path(tmp.path()).unwrap();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        let first = CostRecord::with_attribution(
            "legacy-session",
            Some("agent-a".into()),
            Some("goal-a".into()),
            TokenUsage::new("test/model-a", 1000, 500, 0, 1.0, 2.0, 0.0),
        );
        let second = CostRecord::with_attribution(
            "legacy-session",
            Some("agent-a".into()),
            Some("goal-a".into()),
            TokenUsage::new("test/model-b", 2000, 250, 0, 1.0, 2.0, 0.0),
        );
        let joined = format!(
            "{}{}\n",
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
        std::fs::write(&path, joined).unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let summary = tracker.get_summary_for_task("goal-a").unwrap();
        assert_eq!(summary.request_count, 2);
        assert_eq!(summary.total_tokens, 3_750);
        assert_eq!(summary.by_model.len(), 2);
        assert_eq!(
            summary
                .by_agent
                .get("agent-a")
                .map(|stats| stats.request_count),
            Some(2)
        );
    }

    #[test]
    fn budget_exceeded_daily_limit() {
        let tmp = TempDir::new().unwrap();
        let config = CostConfig {
            enabled: true,
            daily_limit_usd: 0.01, // Very low limit
            ..Default::default()
        };

        let tracker = CostTracker::new(config, tmp.path()).unwrap();

        // Record a usage that exceeds the limit
        let usage = TokenUsage::new("test/model", 10000, 5000, 0, 1.0, 2.0, 0.0); // ~0.02 USD
        tracker.record_usage(usage).unwrap();

        let check = tracker.check_budget(0.01).unwrap();
        assert!(matches!(check, BudgetCheck::Exceeded { .. }));
    }

    #[test]
    fn summary_by_model_is_daily_scoped() {
        let tmp = TempDir::new().unwrap();
        let storage_path = resolve_storage_path(tmp.path()).unwrap();
        if let Some(parent) = storage_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        let prior_today = CostRecord::new(
            "prior-session",
            TokenUsage::new("prior/model", 500, 500, 0, 1.0, 1.0, 0.0),
        );
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(storage_path)
            .unwrap();
        writeln!(file, "{}", serde_json::to_string(&prior_today).unwrap()).unwrap();
        file.sync_all().unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        tracker
            .record_usage(TokenUsage::new(
                "session/model",
                1000,
                1000,
                0,
                1.0,
                1.0,
                0.0,
            ))
            .unwrap();

        let summary = tracker.get_summary().unwrap();
        assert_eq!(
            summary.by_model.len(),
            2,
            "by_model must include every model that recorded today, \
             regardless of which session wrote the record"
        );
        assert!(summary.by_model.contains_key("session/model"));
        assert!(summary.by_model.contains_key("prior/model"));
    }

    #[test]
    fn summaries_use_one_cached_period_for_task_and_model_rollups() {
        let tmp = TempDir::new().unwrap();
        let storage_path = resolve_storage_path(tmp.path()).unwrap();
        let period = ReportingPeriod {
            day: NaiveDate::from_ymd_opt(2025, 6, 15).unwrap(),
            year: 2025,
            month: 6,
        };
        let month_start = period.day.with_day(1).unwrap();
        let other_current_month = month_start;
        let prior_month = month_start - Duration::days(1);
        write_records(
            &storage_path,
            &[
                record_at(
                    "today/model",
                    1.0,
                    Utc.from_utc_datetime(&period.day.and_hms_opt(12, 0, 0).unwrap()),
                    Some("task-periods"),
                ),
                record_at(
                    "earlier-month/model",
                    2.0,
                    Utc.from_utc_datetime(&other_current_month.and_hms_opt(0, 0, 0).unwrap()),
                    Some("task-periods"),
                ),
                record_at(
                    "prior-month/model",
                    4.0,
                    Utc.from_utc_datetime(&prior_month.and_hms_opt(0, 0, 0).unwrap()),
                    Some("task-periods"),
                ),
            ],
        );

        let mut config = enabled_config();
        config.track_per_agent = true;
        let tracker = CostTracker::new(config, tmp.path()).unwrap();

        let task = tracker
            .get_summary_for_task_at_period("task-periods", period)
            .unwrap();
        assert_eq!(task.request_count, 3);
        assert!((task.session_cost_usd - 7.0).abs() < f64::EPSILON);
        assert!((task.monthly_cost_usd - 3.0).abs() < f64::EPSILON);
        assert!((task.daily_cost_usd - 1.0).abs() < f64::EPSILON);
        assert!(task.by_model.contains_key("prior-month/model"));

        let summary = tracker
            .get_summary_filtered_at_period(None, period)
            .unwrap();
        assert_eq!(summary.by_model.len(), 1);
        assert!(summary.by_model.contains_key("today/model"));
        assert!(!summary.by_model.contains_key("earlier-month/model"));
        assert!(!summary.by_model.contains_key("prior-month/model"));
        assert_eq!(
            summary
                .by_agent
                .get("fixture-agent")
                .map(|stats| stats.request_count),
            Some(2),
            "per-agent aggregation retains current-month rows"
        );

        let filtered = tracker
            .get_summary_filtered_at_period(Some("fixture-agent"), period)
            .unwrap();
        assert!((filtered.daily_cost_usd - 1.0).abs() < f64::EPSILON);
        assert!((filtered.monthly_cost_usd - 3.0).abs() < f64::EPSILON);
        assert_eq!(filtered.by_model.len(), 1);
        assert!(filtered.by_model.contains_key("today/model"));
        assert!(!filtered.by_model.contains_key("earlier-month/model"));
        assert!(!filtered.by_model.contains_key("prior-month/model"));
    }

    #[test]
    fn current_month_model_stats_keep_earlier_month_unpriced_usage_visible() {
        let tmp = TempDir::new().unwrap();
        let storage_path = resolve_storage_path(tmp.path()).unwrap();
        let period = ReportingPeriod {
            day: NaiveDate::from_ymd_opt(2025, 6, 15).unwrap(),
            year: 2025,
            month: 6,
        };
        let month_start = period.day.with_day(1).unwrap();
        let prior_month = month_start - Duration::days(1);
        write_records(
            &storage_path,
            &[
                record_at(
                    "today/model",
                    1.0,
                    Utc.from_utc_datetime(&period.day.and_hms_opt(12, 0, 0).unwrap()),
                    None,
                ),
                unpriced_record_at(
                    "earlier-month/model",
                    150,
                    Utc.from_utc_datetime(&month_start.and_hms_opt(0, 0, 0).unwrap()),
                ),
                unpriced_record_at(
                    "prior-month/model",
                    75,
                    Utc.from_utc_datetime(&prior_month.and_hms_opt(23, 59, 59).unwrap()),
                ),
            ],
        );

        // A fresh tracker reloads the ledger from disk the same way the
        // status command does after a restart.
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

        let summary = tracker
            .get_summary_filtered_at_period(None, period)
            .unwrap();
        assert_eq!(
            summary.by_model.len(),
            1,
            "the daily by_model contract for other consumers is unchanged"
        );
        assert!(summary.by_model.contains_key("today/model"));
        assert!((summary.monthly_cost_usd - 1.0).abs() < f64::EPSILON);

        let month = tracker
            .get_current_month_model_stats_at_period(period)
            .unwrap();
        assert_eq!(month.len(), 2);
        assert_eq!(month["today/model"].unpriced_tokens, 0);
        assert!((month["today/model"].cost_usd - 1.0).abs() < f64::EPSILON);
        assert_eq!(
            month["earlier-month/model"].unpriced_tokens, 150,
            "earlier-this-month unpriced usage must stay visible after day rollover"
        );
        assert!(
            !month.contains_key("prior-month/model"),
            "previous-month rows are outside the monthly cap window"
        );
    }

    #[test]
    fn malformed_lines_are_ignored_while_loading() {
        let tmp = TempDir::new().unwrap();
        let storage_path = resolve_storage_path(tmp.path()).unwrap();
        if let Some(parent) = storage_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        let valid_usage = TokenUsage::new("test/model", 1000, 0, 0, 1.0, 1.0, 0.0);
        let valid_record = CostRecord::new("session-a", valid_usage.clone());

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(storage_path)
            .unwrap();
        writeln!(file, "{}", serde_json::to_string(&valid_record).unwrap()).unwrap();
        writeln!(file, "not-a-json-line").unwrap();
        writeln!(file).unwrap();
        file.sync_all().unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let today_cost = tracker.get_daily_cost(Utc::now().date_naive()).unwrap();
        assert!((today_cost - valid_usage.cost_usd).abs() < f64::EPSILON);
    }

    #[test]
    fn per_agent_aggregation_buckets_by_alias() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000, 1_000, 0, 1.0, 1.0, 0.0),
                Some("scout"),
            )
            .unwrap();
        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 2_000, 0, 0, 1.0, 1.0, 0.0),
                Some("scout"),
            )
            .unwrap();
        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 500, 500, 0, 1.0, 1.0, 0.0),
                Some("scribe"),
            )
            .unwrap();

        let summary = tracker.get_summary().unwrap();
        assert_eq!(summary.by_agent.len(), 2);
        let scout = summary.by_agent.get("scout").unwrap();
        assert_eq!(scout.request_count, 2);
        assert_eq!(scout.total_tokens, 4_000);
        let scribe = summary.by_agent.get("scribe").unwrap();
        assert_eq!(scribe.request_count, 1);
        assert_eq!(scribe.total_tokens, 1_000);

        let scoped = tracker.get_summary_for_agent("scout").unwrap();
        assert_eq!(scoped.request_count, 2);
        assert!(
            scoped.by_agent.is_empty(),
            "per-agent view doesn't re-bucket"
        );
        assert!(
            (scoped.daily_cost_usd - scout.cost_usd).abs() < 1e-9,
            "daily filtered to alias must match by_agent bucket"
        );
    }

    #[test]
    fn track_per_agent_disabled_strips_alias() {
        let tmp = TempDir::new().unwrap();
        let config = CostConfig {
            enabled: true,
            track_per_agent: false,
            ..Default::default()
        };
        let tracker = CostTracker::new(config, tmp.path()).unwrap();

        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000, 1_000, 0, 1.0, 1.0, 0.0),
                Some("scout"),
            )
            .unwrap();

        let summary = tracker.get_summary().unwrap();
        assert_eq!(summary.request_count, 1);
        assert!(
            summary.by_agent.is_empty(),
            "track_per_agent=false must not surface per-agent rollups"
        );
    }

    #[test]
    fn invalid_budget_estimate_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();

        let err = tracker.check_budget(f64::NAN).unwrap_err();
        assert!(
            err.to_string()
                .contains("Estimated cost must be a finite, non-negative value")
        );
    }

    #[test]
    fn record_usage_reads_one_config_generation() {
        let tmp = TempDir::new().unwrap();

        let tracker = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                ..Default::default()
            },
            tmp.path(),
        )
        .expect("boot tracker");

        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000, 1_000, 0, 1.0, 1.0, 0.0),
                Some("agent-a"),
            )
            .expect("record under enabled+track_per_agent");

        let summary = tracker.get_summary().expect("summary");
        assert!(
            summary.by_agent.contains_key("agent-a"),
            "with enabled+track_per_agent both read from one snapshot, the alias must be attributed"
        );
    }

    #[test]
    fn scoped_usage_persists_after_tracking_is_disabled_for_future_turns() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                ..Default::default()
            },
            tmp.path(),
        )
        .expect("boot tracker");

        tracker.update_config(CostConfig {
            enabled: false,
            track_per_agent: true,
            ..Default::default()
        });

        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000, 500, 0, 1.0, 2.0, 0.0),
                Some("future-turn"),
            )
            .expect("disabled future turn should skip without error");
        tracker
            .record_scoped_usage_with_owned_task_attribution(
                TokenUsage::new("test/model", 2_000, 500, 0, 1.0, 2.0, 0.0),
                Some("in-flight"),
                Some("goal-a".into()),
            )
            .expect("in-flight scoped turn should persist");

        let skipped = tracker.get_summary_for_agent("future-turn").unwrap();
        assert_eq!(skipped.request_count, 0);
        let scoped = tracker.get_summary_for_task("goal-a").unwrap();
        assert_eq!(scoped.request_count, 1);
        assert_eq!(scoped.total_tokens, 2_500);
        assert_eq!(
            scoped
                .by_agent
                .get("in-flight")
                .map(|stats| stats.request_count),
            Some(1)
        );
    }

    #[test]
    fn cost_reload_applies_new_daily_limit() {
        let tmp = TempDir::new().unwrap();

        let boot = CostConfig {
            enabled: true,
            daily_limit_usd: 10.0,
            ..Default::default()
        };
        let tracker = CostTracker::new(boot, tmp.path()).expect("boot tracker");
        assert_eq!(tracker.config().daily_limit_usd, 10.0);

        tracker.update_config(CostConfig {
            enabled: true,
            daily_limit_usd: 14000.0,
            ..Default::default()
        });

        assert_eq!(
            tracker.config().daily_limit_usd,
            14000.0,
            "reload must apply the new daily limit through the RwLock"
        );
    }

    #[test]
    fn get_or_init_global_applies_reloaded_config_to_existing_tracker() {
        let tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());

        let boot = CostConfig {
            enabled: true,
            daily_limit_usd: 10.0,
            ..Default::default()
        };
        let first = CostTracker::resolve_global(&trackers, boot, tmp.path())
            .expect("first init yields a tracker");

        let reloaded = CostConfig {
            enabled: true,
            daily_limit_usd: 14000.0,
            ..Default::default()
        };
        let after = CostTracker::resolve_global(&trackers, reloaded, tmp.path())
            .expect("reload yields a tracker");

        assert_eq!(
            after.config().daily_limit_usd,
            14000.0,
            "the process-global tracker must adopt the reloaded daily limit"
        );
        assert!(
            Arc::ptr_eq(&first, &after),
            "reload must reuse the same global Arc, not construct a second tracker"
        );
    }

    #[test]
    fn get_or_init_global_replaces_tracker_when_data_dir_changes() {
        let first_tmp = TempDir::new().unwrap();
        let second_tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());

        let first = CostTracker::resolve_global(&trackers, enabled_config(), first_tmp.path())
            .expect("first init yields a tracker");
        let after = CostTracker::resolve_global(&trackers, enabled_config(), second_tmp.path())
            .expect("data-dir change yields a tracker");

        assert!(
            !Arc::ptr_eq(&first, &after),
            "a process-global tracker must not keep a stale ledger path when config.data_dir changes"
        );

        after
            .record_usage(TokenUsage::new("test/model", 10, 5, 0, 1.0, 2.0, 0.0))
            .unwrap();
        assert!(
            resolve_storage_path(second_tmp.path()).unwrap().exists(),
            "usage after data-dir change must land in the new canonical ledger"
        );
    }

    #[test]
    fn get_or_init_global_constructs_tracker_when_enabled_after_disabled_boot() {
        let tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());

        let disabled_boot = CostConfig {
            enabled: false,
            daily_limit_usd: 10.0,
            ..Default::default()
        };
        assert!(
            CostTracker::resolve_global(&trackers, disabled_boot, tmp.path()).is_none(),
            "disabled boot must not construct a tracker"
        );

        let enable = CostConfig {
            enabled: true,
            daily_limit_usd: 14000.0,
            ..Default::default()
        };
        let constructed = CostTracker::resolve_global(&trackers, enable, tmp.path())
            .expect("reload enabling cost tracking must construct the tracker");
        assert_eq!(
            constructed.config().daily_limit_usd,
            14000.0,
            "the on-demand tracker must adopt the reloaded daily limit"
        );

        let again = CostTracker::resolve_global(
            &trackers,
            CostConfig {
                enabled: true,
                daily_limit_usd: 14000.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .expect("subsequent call yields a tracker");
        assert!(
            Arc::ptr_eq(&constructed, &again),
            "once constructed the tracker must be reused, not rebuilt"
        );
    }

    #[test]
    fn get_or_init_global_leaves_tracker_resident_when_disabled_on_reload() {
        let tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());

        let enabled_boot = CostConfig {
            enabled: true,
            daily_limit_usd: 14000.0,
            ..Default::default()
        };
        let tracker = CostTracker::resolve_global(&trackers, enabled_boot, tmp.path())
            .expect("enabled boot yields a tracker");

        let disable = CostConfig {
            enabled: false,
            daily_limit_usd: 14000.0,
            ..Default::default()
        };
        let after = CostTracker::resolve_global(&trackers, disable, tmp.path())
            .expect("disable reload leaves the tracker resident");
        assert!(
            Arc::ptr_eq(&tracker, &after),
            "disabling on reload must not tear down the resident tracker"
        );
        assert!(
            !after.config().enabled,
            "the resident tracker must adopt the disabled config so enforcement is neutralised"
        );
        assert!(
            matches!(after.check_budget(0.0).unwrap(), BudgetCheck::Allowed),
            "a disabled resident tracker must short-circuit enforcement"
        );
    }

    /// One process can resolve several ledgers. Resolving another ledger must
    /// not evict this ledger's tracker: the next resolution would build a
    /// second tracker over the same ledger, whose session totals never see
    /// what the first one recorded.
    #[test]
    fn get_or_init_global_keeps_each_ledgers_tracker_when_another_resolves() {
        let first_tmp = TempDir::new().unwrap();
        let second_tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());

        let first = CostTracker::resolve_global(&trackers, enabled_config(), first_tmp.path())
            .expect("first ledger yields a tracker");
        first
            .record_usage(TokenUsage::new("test/model", 10, 5, 0, 1.0, 2.0, 0.0))
            .unwrap();
        CostTracker::resolve_global(&trackers, enabled_config(), second_tmp.path())
            .expect("second ledger yields a tracker");

        let again = CostTracker::resolve_global(&trackers, enabled_config(), first_tmp.path())
            .expect("first ledger still yields a tracker");
        assert!(
            Arc::ptr_eq(&first, &again),
            "resolving another ledger must not replace this ledger's tracker"
        );
        assert_eq!(
            again.get_summary().unwrap().request_count,
            1,
            "the tracker resolved again must still carry this ledger's session totals"
        );
    }

    /// A disabled resolution reconfigures only its own ledger's tracker.
    #[test]
    fn get_or_init_global_disabled_resolution_leaves_other_ledgers_enabled() {
        let first_tmp = TempDir::new().unwrap();
        let second_tmp = TempDir::new().unwrap();
        let trackers = RwLock::new(HashMap::new());

        let first = CostTracker::resolve_global(&trackers, enabled_config(), first_tmp.path())
            .expect("first ledger yields a tracker");
        let disabled = CostConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(
            CostTracker::resolve_global(&trackers, disabled, second_tmp.path()).is_none(),
            "a disabled ledger without a tracker must not construct one or borrow another's"
        );
        assert!(
            first.config().enabled,
            "a disabled resolution for another ledger must not disable this one"
        );
        first
            .record_usage(TokenUsage::new("test/model", 10, 5, 0, 1.0, 2.0, 0.0))
            .unwrap();
        assert_eq!(
            first.get_summary().unwrap().request_count,
            1,
            "this ledger's tracker must keep recording"
        );
    }

    #[test]
    fn shared_capped_derived_tracker_enforces_cap_over_shared_ledger() {
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        // The derived tracker shares the base's live config (the global
        // limits stay the base's) and tightens only the shared daily check
        // to the $0.50 per-hop cap.
        let derived = base.derived_shared_capped(0.5);
        assert_eq!(derived.session_id(), base.session_id());
        assert!(
            matches!(derived.check_budget(0.0).unwrap(), BudgetCheck::Allowed),
            "an empty ledger must pass the capped shared check"
        );

        // Spend recorded through the base tracker is immediately visible to
        // the derived tracker's budget check (shared storage, no stale fork).
        base.record_usage(TokenUsage::new(
            "test/model",
            2_000_000,
            0,
            0,
            3.0,
            3.0,
            0.0,
        ))
        .unwrap();
        assert!(
            matches!(
                derived.check_budget(0.0).unwrap(),
                BudgetCheck::Exceeded {
                    limit_usd,
                    agent_alias: None,
                    ..
                } if (limit_usd - 0.5).abs() < 1e-9
            ),
            "the derived tracker must see shared-ledger spend against its cap"
        );
        assert!(
            matches!(base.check_budget(0.0).unwrap(), BudgetCheck::Allowed),
            "the base tracker must still enforce its own (looser) limit"
        );

        // Spend recorded through the derived tracker lands on the same
        // durable ledger the base tracker reads.
        derived
            .record_usage(TokenUsage::new("test/model", 1000, 500, 0, 1.0, 2.0, 0.0))
            .unwrap();
        let day = Utc::now().date_naive();
        let daily = base.get_daily_cost(day).unwrap();
        assert!(
            daily > 0.0,
            "usage recorded through the derived tracker must reach the shared ledger"
        );
        assert!(
            (derived.get_daily_cost(day).unwrap() - daily).abs() < f64::EPSILON,
            "both trackers must read the same ledger file"
        );
    }

    #[test]
    fn check_ceilings_reads_only_the_ceilings_behind_an_exceeded_shared_limit() {
        // $6 of agent spend against $1 shared limits: `check_budget` always
        // reports the shared limit first, so only `check_ceilings` can say
        // whether a per-agent or per-hop ceiling binds as well.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 1.0,
                monthly_limit_usd: 1.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        base.record_usage_with_agent(
            TokenUsage::new("test/model", 6_000_000, 0, 0, 1.0, 1.0, 0.0),
            Some("target"),
        )
        .unwrap();
        let shared_first = |tracker: &CostTracker| {
            matches!(
                tracker.check_budget(0.0).unwrap(),
                BudgetCheck::Exceeded {
                    agent_alias: None,
                    period: UsagePeriod::Day,
                    ..
                }
            )
        };

        // No ceiling to bind on the global tracker or its shared derivation.
        assert!(shared_first(&base));
        assert!(matches!(
            base.check_ceilings().unwrap(),
            BudgetCheck::Allowed
        ));
        assert!(matches!(
            base.derived_shared().check_ceilings().unwrap(),
            BudgetCheck::Allowed
        ));

        // A per-agent ceiling above the agent's spend holds; one below it
        // binds and names the agent.
        let roomy = base.derived_for_agent("target", 10.0);
        assert!(shared_first(&roomy));
        assert!(matches!(
            roomy.check_ceilings().unwrap(),
            BudgetCheck::Allowed
        ));
        let tight = base.derived_for_agent("target", 5.0);
        assert!(shared_first(&tight));
        match tight.check_ceilings().unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                limit_usd,
                period: UsagePeriod::Day,
                agent_alias: Some(alias),
            } => {
                assert_eq!(alias, "target");
                assert!((current_usd - 6.0).abs() < 1e-9, "{current_usd}");
                assert!((limit_usd - 5.0).abs() < 1e-9, "{limit_usd}");
            }
            other => panic!("expected the agent ceiling, got {other:?}"),
        }

        // A delegation ancestor's ceiling binds through the chain.
        let parent = base.derived_for_agent("parent", 0.5);
        let child =
            base.derived_for_agent_in_chain("child", 100.0, parent.subtree_chain_for_children());
        child
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("child"),
            )
            .unwrap();
        assert!(shared_first(&child));
        assert!(
            matches!(
                child.check_ceilings().unwrap(),
                BudgetCheck::Exceeded { agent_alias: Some(ref alias), .. } if alias == "parent"
            ),
            "the parent's ceiling covers what it delegated"
        );

        // Without per-agent totals the per-hop ceiling caps the shared
        // daily total: $7 breaks a $5 cap and holds under a $10 one.
        match base.derived_shared_capped(5.0).check_ceilings().unwrap() {
            BudgetCheck::Exceeded {
                limit_usd,
                agent_alias: None,
                ..
            } => assert!((limit_usd - 5.0).abs() < 1e-9, "{limit_usd}"),
            other => panic!("expected the shared cap, got {other:?}"),
        }
        assert!(matches!(
            base.derived_shared_capped(10.0).check_ceilings().unwrap(),
            BudgetCheck::Allowed
        ));

        // A tracker derived while cost tracking is off checks nothing, even
        // with the ceiling `tight` was refused by above.
        let mut disabled = base.config();
        disabled.enabled = false;
        base.update_config(disabled);
        assert!(matches!(
            base.derived_for_agent("target", 5.0)
                .check_ceilings()
                .unwrap(),
            BudgetCheck::Allowed
        ));
    }

    #[test]
    fn derived_tracker_sees_base_config_reload() {
        // Base daily $10, derived for an agent with a $5 ceiling; $1 is
        // recorded through the derived tracker, then the base's global
        // daily limit is reloaded to $0.50. The derived tracker shares the
        // base's live config handle, so its next check must refuse on the
        // SHARED Day limit (agent_alias None), not the agent ceiling.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 10.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let derived = base.derived_for_agent("opus", 5.0);
        derived
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("opus"),
            )
            .unwrap();
        assert!(
            matches!(derived.check_budget(0.1).unwrap(), BudgetCheck::Allowed),
            "under the original $10 shared limit the $1 spend must pass"
        );

        let mut reloaded = base.config();
        reloaded.daily_limit_usd = 0.5;
        base.update_config(reloaded);
        match derived.check_budget(0.1).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                limit_usd,
                period,
                agent_alias,
            } => {
                assert!((current_usd - 1.0).abs() < 1e-9);
                assert!((limit_usd - 0.5).abs() < 1e-9);
                assert_eq!(period, UsagePeriod::Day);
                assert_eq!(
                    agent_alias, None,
                    "the reload must refuse through the shared limit, not the agent ceiling"
                );
            }
            other => panic!("expected shared-limit Exceeded after reload, got {other:?}"),
        }
    }

    #[test]
    fn shared_capped_derived_tracker_reads_live_global_limit() {
        // A $2 per-hop cap over a base global daily limit of $10: the
        // effective shared limit is the cap. Reload the base's global limit
        // down to $1 and the effective limit becomes the LIVE global $1,
        // not the cap: the capped scope reads the global limit from the
        // shared config handle on every check.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: false,
                daily_limit_usd: 10.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        base.record_usage(TokenUsage::new("test/model", 800_000, 0, 0, 1.0, 1.0, 0.0))
            .unwrap();
        let derived = base.derived_shared_capped(2.0);
        assert!(
            matches!(derived.check_budget(0.5).unwrap(), BudgetCheck::Allowed),
            "ledger $0.80 against the effective min(10, 2) = $2 cap must pass"
        );

        let mut reloaded = base.config();
        reloaded.daily_limit_usd = 1.0;
        base.update_config(reloaded);
        match derived.check_budget(0.5).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                limit_usd,
                agent_alias,
                ..
            } => {
                assert!((current_usd - 0.8).abs() < 1e-9);
                assert!(
                    (limit_usd - 1.0).abs() < 1e-9,
                    "the effective limit must be the live global $1, not the $2 cap"
                );
                assert_eq!(agent_alias, None);
            }
            other => panic!("expected Exceeded on the reloaded global limit, got {other:?}"),
        }
    }

    #[test]
    fn derived_tracker_keeps_enforcing_after_global_disable() {
        // A delegation that started scoped stays scoped: the derived
        // tracker froze `enabled` at derivation, so an operator disabling
        // cost tracking mid-run stops the GLOBAL tracker's checks but
        // not the running delegate's, and the delegate's records keep
        // landing on the ledger instead of vanishing from every ceiling.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let derived = base.derived_for_agent("target", 5.0);
        derived
            .record_usage_with_agent(
                TokenUsage::new("test/model", 6_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("target"),
            )
            .unwrap();

        let mut disabled = base.config();
        disabled.enabled = false;
        base.update_config(disabled);

        match derived.check_budget(0.0).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                limit_usd,
                agent_alias,
                ..
            } => {
                assert!((current_usd - 6.0).abs() < 1e-9);
                assert!((limit_usd - 5.0).abs() < 1e-9);
                assert_eq!(
                    agent_alias.as_deref(),
                    Some("target"),
                    "the frozen mode must keep the agent ceiling enforcing"
                );
            }
            other => panic!("expected agent-scoped Exceeded after disable, got {other:?}"),
        }
        assert!(
            matches!(base.check_budget(0.0).unwrap(), BudgetCheck::Allowed),
            "the global tracker honors the live disabled flag"
        );

        // Recording through the derived tracker is gated on the frozen
        // mode too, so the delegation's later spend still lands under
        // its alias instead of disappearing.
        derived
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("target"),
            )
            .unwrap();
        let daily = base.get_summary_for_agent("target").unwrap().daily_cost_usd;
        assert!(
            (daily - 7.0).abs() < 1e-9,
            "post-disable records must keep landing under the alias: {daily}"
        );
    }

    #[test]
    fn derived_from_frozen_base_inherits_frozen_mode() {
        // The mode a nested delegation runs under is fixed at the ROOT of
        // its tree: deriving from an already-frozen tracker propagates the
        // frozen pair instead of re-reading the live config, so an
        // operator reload between a parent's provider calls cannot flip
        // the mode the parent's descendants derive with. A derivation
        // from the still-live base keeps capturing the live pair, so
        // root behaviour is unchanged.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let derived_a = base.derived_for_agent("parent", 5.0);
        assert_eq!(derived_a.enforcement_flags(), (true, true));

        let mut reloaded = base.config();
        reloaded.enabled = false;
        reloaded.track_per_agent = false;
        base.update_config(reloaded);

        // The nested hop derives from the frozen parent, not from the
        // live config the parent's base still shares.
        let derived_b = derived_a.derived_for_agent("child", 8.0);
        assert_eq!(
            derived_b.enforcement_flags(),
            (true, true),
            "a frozen base must propagate its own pair to further derivations"
        );
        // A derivation straight from the live base still captures the
        // reloaded pair.
        let derived_c = base.derived_for_agent("other", 8.0);
        assert_eq!(
            derived_c.enforcement_flags(),
            (false, false),
            "a live base keeps capturing the live pair"
        );
    }

    #[test]
    fn derived_agent_scope_keeps_attribution_after_track_per_agent_disabled() {
        // Flipping `track_per_agent` off mid-run must not reattribute a
        // per-agent-scoped delegation: the child's rows keep their own
        // alias and keep counting into the ancestor's descendant total,
        // so the ancestor's ceiling still refuses once the subtree is
        // over it.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        base.record_usage_with_agent(
            TokenUsage::new("test/model", 6_000_000, 0, 0, 1.0, 1.0, 0.0),
            Some("parent"),
        )
        .unwrap();
        let parent_scope = base.derived_for_agent("parent", 5.0);
        let child = base.derived_for_agent_in_chain(
            "child",
            8.0,
            parent_scope.subtree_chain_for_children(),
        );

        let mut reloaded = base.config();
        reloaded.track_per_agent = false;
        base.update_config(reloaded);

        child
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("child"),
            )
            .unwrap();
        let child_daily = base.get_summary_for_agent("child").unwrap().daily_cost_usd;
        assert!(
            (child_daily - 1.0).abs() < 1e-9,
            "the frozen mode must keep attributing the child's rows: {child_daily}"
        );
        let parent_daily = base.get_summary_for_agent("parent").unwrap().daily_cost_usd;
        assert!(
            (parent_daily - 6.0).abs() < 1e-9,
            "the child's row must stay attributed to the child, not the parent: {parent_daily}"
        );

        // The ancestor entry counted the post-flip record: the parent's
        // own $6 plus the descendant's $1 exceeds the $5 ceiling, and
        // both the parent's scoped tracker and the child's (through the
        // inherited chain) refuse naming the ancestor.
        match parent_scope.check_budget(0.0).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert!(
                    (current_usd - 7.0).abs() < 1e-9,
                    "the ancestor's check must count the descendant's post-flip $1: {current_usd}"
                );
                assert_eq!(agent_alias.as_deref(), Some("parent"));
            }
            other => panic!("expected ancestor-scoped Exceeded after flip, got {other:?}"),
        }
        match child.check_budget(0.0).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert!(
                    (current_usd - 7.0).abs() < 1e-9,
                    "the child's check must see the ancestor subtree total: {current_usd}"
                );
                assert_eq!(agent_alias.as_deref(), Some("parent"));
            }
            other => panic!("expected ancestor-scoped Exceeded through the child, got {other:?}"),
        }
    }

    #[test]
    fn shared_capped_scope_stays_unattributed_after_track_per_agent_enabled() {
        // The SharedCapped degrade froze `track_per_agent = false` at
        // derivation: enabling per-agent attribution mid-run must not
        // start attributing this delegation's rows halfway through, so
        // the spend stays in the unattributed bucket of the shared
        // ledger.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: false,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();
        let derived = base.derived_shared_capped(2.0);

        let mut reloaded = base.config();
        reloaded.track_per_agent = true;
        base.update_config(reloaded);

        derived
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("x"),
            )
            .unwrap();
        let attributed = base.get_summary_for_agent("x").unwrap().daily_cost_usd;
        assert!(
            attributed.abs() < 1e-9,
            "the frozen SharedCapped mode must keep dropping the alias: {attributed}"
        );
        let day = Utc::now().date_naive();
        let daily = base.get_daily_cost(day).unwrap();
        assert!(
            (daily - 1.0).abs() < 1e-9,
            "the row must still land on the shared ledger, unattributed: {daily}"
        );
    }

    /// Fold the day's per-alias spend straight from the ledger file - the
    /// oracle `daily_cost_by_agent` must match after appends, forced cache
    /// rebuilds, and day rollovers.
    fn ledger_daily_by_agent(path: &Path) -> HashMap<String, f64> {
        let mut out: HashMap<String, f64> = HashMap::new();
        if !path.exists() {
            return out;
        }
        let file = File::open(path).unwrap();
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let record: CostRecord = serde_json::from_str(trimmed).unwrap();
            if record.usage.timestamp.naive_utc().date() == Utc::now().date_naive()
                && let Some(alias) = &record.agent_alias
            {
                *out.entry(alias.clone()).or_insert(0.0) += record.usage.cost_usd;
            }
        }
        out
    }

    #[test]
    fn daily_cost_by_agent_cache_tracks_appends_rebuilds_and_rollover() {
        let tmp = TempDir::new().unwrap();
        let tracker = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        // (a) appends keep the per-alias day buckets in step with the ledger.
        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 3.0, 3.0, 0.0),
                Some("opus"),
            )
            .unwrap();
        tracker
            .record_usage_with_agent(
                TokenUsage::new("test/model", 500_000, 0, 0, 3.0, 3.0, 0.0),
                Some("sonnet"),
            )
            .unwrap();
        // Unattributed spend counts toward the shared total only.
        tracker
            .record_usage(TokenUsage::new("test/model", 250_000, 0, 0, 3.0, 3.0, 0.0))
            .unwrap();

        let mut storage = tracker.lock_storage();
        storage.ensure_period_cache_current().unwrap();
        assert_eq!(
            storage.daily_cost_by_agent,
            ledger_daily_by_agent(&storage.path),
            "per-alias day buckets must match a from-scratch ledger fold after appends"
        );
        drop(storage);

        // (b) a forced cache rebuild produces the same map.
        tracker
            .lock_storage()
            .rebuild_aggregates(
                Utc::now().date_naive(),
                Utc::now().year(),
                Utc::now().month(),
            )
            .unwrap();
        let storage = tracker.lock_storage();
        assert_eq!(
            storage.daily_cost_by_agent,
            ledger_daily_by_agent(&storage.path),
            "per-alias day buckets must match a from-scratch ledger fold after a rebuild"
        );
        assert!(
            storage.daily_cost_by_agent.contains_key("sonnet"),
            "both attributed aliases must appear after the rebuild"
        );
        drop(storage);

        // (c) a simulated day rollover clears the per-alias buckets with the
        // rest of the day cache.
        tracker
            .lock_storage()
            .rebuild_aggregates(
                Utc::now().date_naive() + Duration::days(1),
                Utc::now().year(),
                Utc::now().month(),
            )
            .unwrap();
        let storage = tracker.lock_storage();
        assert!(
            storage.daily_cost_by_agent.is_empty(),
            "day rollover must clear the per-alias day buckets"
        );
        assert!(
            storage.daily_cost_usd == 0.0,
            "day rollover clears the day total"
        );
    }

    #[test]
    fn agent_scoped_derived_tracker_enforces_alias_own_spend() {
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        // opus spent $6 today; the shared daily total is the same $6.
        base.record_usage_with_agent(
            TokenUsage::new("test/model", 6_000_000, 0, 0, 1.0, 1.0, 0.0),
            Some("opus"),
        )
        .unwrap();

        // opus's own $6 already trips a $5 ceiling...
        let opus_derived = base.derived_for_agent("opus", 5.0);
        let check = opus_derived.check_budget(0.0).unwrap();
        match check {
            BudgetCheck::Exceeded {
                current_usd,
                limit_usd,
                period,
                agent_alias,
            } => {
                assert!((current_usd - 6.0).abs() < 1e-9);
                assert!((limit_usd - 5.0).abs() < 1e-9);
                assert_eq!(period, UsagePeriod::Day);
                assert_eq!(agent_alias.as_deref(), Some("opus"));
            }
            other => panic!("expected agent-scoped Exceeded, got {other:?}"),
        }

        // ...but sonnet's own $0 does not, even though the shared total is $6.
        let sonnet_derived = base.derived_for_agent("sonnet", 5.0);
        assert!(
            matches!(
                sonnet_derived.check_budget(0.0).unwrap(),
                BudgetCheck::Allowed
            ),
            "the per-agent ceiling must compare the agent's OWN daily spend, \
             not the shared process-wide total"
        );
    }

    #[test]
    fn chain_revisiting_an_alias_counts_its_spend_once() {
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        // A -> B -> A, threaded the way delegation plumbing builds it:
        // each hop derives with its parent's chain-for-children.
        let a1 = base.derived_for_agent("alpha", 1.0);
        let b = base.derived_for_agent_in_chain("beta", 1.0, a1.subtree_chain_for_children());
        let a2 = base.derived_for_agent_in_chain("alpha", 1.0, b.subtree_chain_for_children());

        a1.record_usage_with_agent(
            TokenUsage::new("test/model", 100_000, 0, 0, 1.0, 1.0, 0.0),
            Some("alpha"),
        )
        .unwrap();
        b.record_usage_with_agent(
            TokenUsage::new("test/model", 100_000, 0, 0, 1.0, 1.0, 0.0),
            Some("beta"),
        )
        .unwrap();
        a2.record_usage_with_agent(
            TokenUsage::new("test/model", 350_000, 0, 0, 1.0, 1.0, 0.0),
            Some("alpha"),
        )
        .unwrap();

        // Actual spend is $0.55. The outer alpha's check must see that,
        // not $0.90 (its own $0.45 ledger total plus the inner alpha's
        // $0.35 again through the accumulator plus beta's $0.10).
        match a1.check_budget(0.5).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert!(
                    (current_usd - 0.55).abs() < 1e-9,
                    "outer alpha must count the subtree once: {current_usd}"
                );
                assert_eq!(agent_alias.as_deref(), Some("alpha"));
            }
            other => panic!("expected alpha-scoped Exceeded at $0.55 + $0.50, got {other:?}"),
        }

        // With $0.45 of headroom the outer alpha still admits $0.40, which
        // the double count ($0.90 + $0.40) would have refused.
        assert!(
            !matches!(a1.check_budget(0.4).unwrap(), BudgetCheck::Exceeded { .. }),
            "a revisited alias must not exhaust the outer ceiling early"
        );

        // A different alias below the revisit still counts once against
        // every ancestor: gamma's $0.10 reaches beta and the outer alpha.
        let c = base.derived_for_agent_in_chain("gamma", 1.0, a2.subtree_chain_for_children());
        c.record_usage_with_agent(
            TokenUsage::new("test/model", 100_000, 0, 0, 1.0, 1.0, 0.0),
            Some("gamma"),
        )
        .unwrap();
        match a1.check_budget(0.4).unwrap() {
            BudgetCheck::Exceeded { current_usd, .. } => {
                assert!(
                    (current_usd - 0.65).abs() < 1e-9,
                    "outer alpha must count gamma's spend once: {current_usd}"
                );
            }
            other => panic!("expected alpha-scoped Exceeded at $0.65 + $0.40, got {other:?}"),
        }
        match b.check_budget(0.0).unwrap() {
            BudgetCheck::Allowed | BudgetCheck::Warning { .. } => {}
            other => panic!("beta ($0.55 subtree) must still admit, got {other:?}"),
        }
    }

    #[test]
    fn derived_for_agent_in_chain_checks_ancestor_ceiling() {
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        // The ancestor spent $6 of its own today under its own alias.
        base.record_usage_with_agent(
            TokenUsage::new("test/model", 6_000_000, 0, 0, 1.0, 1.0, 0.0),
            Some("parent"),
        )
        .unwrap();

        // The parent's own scoped tracker, then the child's tracker derived
        // with the parent's chain-for-children (own entry plus ancestors,
        // exactly as delegation plumbing threads it).
        let parent_scope = base.derived_for_agent("parent", 5.0);
        let chain = parent_scope.subtree_chain_for_children();
        let child = base.derived_for_agent_in_chain("child", 8.0, chain);

        // The child's own $0 passes its own $8 ceiling, but the ancestor's
        // own $6 already exceeds its $5 ceiling, so the child is refused
        // with the ANCESTOR named and the ancestor's limit.
        match child.check_budget(0.0).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                limit_usd,
                period,
                agent_alias,
            } => {
                assert!((current_usd - 6.0).abs() < 1e-9);
                assert!((limit_usd - 5.0).abs() < 1e-9);
                assert_eq!(period, UsagePeriod::Day);
                assert_eq!(agent_alias.as_deref(), Some("parent"));
            }
            other => panic!("expected ancestor-scoped Exceeded, got {other:?}"),
        }

        // A descendant's $1 recorded through the child accumulates into the
        // ancestor entry while staying attributed to the child's own alias.
        child
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("child"),
            )
            .unwrap();
        match child.check_budget(0.0).unwrap() {
            BudgetCheck::Exceeded { current_usd, .. } => {
                assert!(
                    (current_usd - 7.0).abs() < 1e-9,
                    "ancestor current must count its own $6 plus the \
                     descendant's $1: {current_usd}"
                );
            }
            other => panic!("expected ancestor-scoped Exceeded, got {other:?}"),
        }

        // Attribution stays per alias: the ancestor's own ledger total is
        // still $6, and the child's own total is $1.
        let parent_daily = base.get_summary_for_agent("parent").unwrap().daily_cost_usd;
        assert!((parent_daily - 6.0).abs() < 1e-9);
        let child_daily = base.get_summary_for_agent("child").unwrap().daily_cost_usd;
        assert!((child_daily - 1.0).abs() < 1e-9);

        // With headroom everywhere the chain admits: a fresh ancestor
        // ledger at $1 against a $5 ceiling plus a $1 descendant is fine.
        let tmp2 = TempDir::new().unwrap();
        let base2 = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp2.path(),
        )
        .unwrap();
        base2
            .record_usage_with_agent(
                TokenUsage::new("test/model", 1_000_000, 0, 0, 1.0, 1.0, 0.0),
                Some("parent"),
            )
            .unwrap();
        let parent_scope2 = base2.derived_for_agent("parent", 5.0);
        let child2 = base2.derived_for_agent_in_chain(
            "child",
            8.0,
            parent_scope2.subtree_chain_for_children(),
        );
        assert!(
            matches!(child2.check_budget(0.0).unwrap(), BudgetCheck::Allowed),
            "headroom on every ceiling must admit the chained tracker"
        );
    }

    #[test]
    fn subtree_descendant_spend_resets_on_utc_day_rollover() {
        // A descendant record counts against the ancestor's ceiling only
        // on the UTC day the record was stamped with: the accumulator
        // must roll over with the ledger's daily totals, so a chain alive
        // across UTC midnight does not carry yesterday's descendant spend
        // into today's ceiling check.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        let day_d = NaiveDate::from_ymd_opt(2026, 9, 20).unwrap();
        let day_d1 = NaiveDate::from_ymd_opt(2026, 9, 21).unwrap();
        let period = |day: NaiveDate| ReportingPeriod {
            day,
            year: day.year(),
            month: day.month(),
        };
        let usage_on = |cost_usd: f64, day: NaiveDate| {
            usage_costing_at(
                cost_usd,
                Utc.from_utc_datetime(&day.and_hms_opt(12, 0, 0).unwrap()),
            )
        };

        let parent_scope = base.derived_for_agent("parent", 1.0);
        let child = base.derived_for_agent_in_chain(
            "child",
            10.0,
            parent_scope.subtree_chain_for_children(),
        );

        // $0.80 of descendant spend recorded through the child on day D.
        child
            .record_usage_with_agent(usage_on(0.80, day_d), Some("child"))
            .unwrap();

        // Same-day accounting is intact: the ancestor's day-D check counts
        // the descendant's $0.80 against its $1.00 ceiling.
        match parent_scope
            .check_budget_at_period(0.30, period(day_d))
            .unwrap()
        {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert!(
                    (current_usd - 0.80).abs() < 1e-9,
                    "day D must count the descendant's $0.80: {current_usd}"
                );
                assert_eq!(agent_alias.as_deref(), Some("parent"));
            }
            other => panic!("expected ancestor-scoped Exceeded on day D, got {other:?}"),
        }

        // Day D+1 starts from zero: the same check one day later must not
        // carry day D's descendant spend into the fresh day's ceiling.
        assert!(
            matches!(
                parent_scope
                    .check_budget_at_period(0.30, period(day_d1))
                    .unwrap(),
                BudgetCheck::Allowed
            ),
            "day D+1 must not count day D's descendant spend against the ancestor ceiling"
        );

        // The rollover is a reset-then-add, not a read-side zero: new
        // descendant spend on day D+1 lands in the fresh slot, so the
        // ancestor's day-D+1 ceiling sees only day D+1's $0.10.
        child
            .record_usage_with_agent(usage_on(0.10, day_d1), Some("child"))
            .unwrap();
        match parent_scope
            .check_budget_at_period(0.95, period(day_d1))
            .unwrap()
        {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert!(
                    (current_usd - 0.10).abs() < 1e-9,
                    "day D+1 must count only day D+1's descendant $0.10, not the \
                     carried-over $0.90: {current_usd}"
                );
                assert_eq!(agent_alias.as_deref(), Some("parent"));
            }
            other => panic!("expected ancestor-scoped Exceeded on day D+1, got {other:?}"),
        }
    }

    #[test]
    fn subtree_descendant_spend_same_day_accumulates() {
        // Two records on the same UTC day through the same chain add into
        // one day total: the ancestor's check on that day sees the sum.
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        let day = NaiveDate::from_ymd_opt(2026, 9, 20).unwrap();
        let period = ReportingPeriod {
            day,
            year: day.year(),
            month: day.month(),
        };

        let parent_scope = base.derived_for_agent("parent", 2.0);
        let child = base.derived_for_agent_in_chain(
            "child",
            10.0,
            parent_scope.subtree_chain_for_children(),
        );
        child
            .record_usage_with_agent(
                usage_costing_at(
                    0.80,
                    Utc.from_utc_datetime(&day.and_hms_opt(12, 0, 0).unwrap()),
                ),
                Some("child"),
            )
            .unwrap();
        child
            .record_usage_with_agent(
                usage_costing_at(
                    0.70,
                    Utc.from_utc_datetime(&day.and_hms_opt(13, 0, 0).unwrap()),
                ),
                Some("child"),
            )
            .unwrap();

        // $0.80 plus $0.70 of same-day descendant spend with the $0.60
        // estimate exceeds the $2.00 ceiling, and the refusal's current is
        // the full same-day sum.
        match parent_scope.check_budget_at_period(0.60, period).unwrap() {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert!(
                    (current_usd - 1.50).abs() < 1e-9,
                    "same-day descendant records must add into one day total: {current_usd}"
                );
                assert_eq!(agent_alias.as_deref(), Some("parent"));
            }
            other => panic!("expected ancestor-scoped Exceeded, got {other:?}"),
        }
    }

    #[test]
    fn subtree_descendant_spend_ignores_record_from_earlier_day() {
        // A record stamped on an EARLIER day than the accumulator's
        // stored slot (a usage recorded just before UTC midnight,
        // persisted just after another record already opened the new day)
        // must not reset the slot back to the older day: the new day's
        // accumulated spend survives, and the older day reads zero
        // because its record was dropped from the accumulator (its
        // ledger row still lands on its own day).
        let tmp = TempDir::new().unwrap();
        let base = CostTracker::new(
            CostConfig {
                enabled: true,
                track_per_agent: true,
                daily_limit_usd: 100.0,
                monthly_limit_usd: 500.0,
                ..Default::default()
            },
            tmp.path(),
        )
        .unwrap();

        let day_d = NaiveDate::from_ymd_opt(2026, 9, 20).unwrap();
        let day_d1 = NaiveDate::from_ymd_opt(2026, 9, 21).unwrap();
        let period = |day: NaiveDate| ReportingPeriod {
            day,
            year: day.year(),
            month: day.month(),
        };
        let usage_on = |cost_usd: f64, day: NaiveDate| {
            usage_costing_at(
                cost_usd,
                Utc.from_utc_datetime(&day.and_hms_opt(12, 0, 0).unwrap()),
            )
        };

        let parent_scope = base.derived_for_agent("parent", 1.0);
        let child = base.derived_for_agent_in_chain(
            "child",
            10.0,
            parent_scope.subtree_chain_for_children(),
        );

        // Day D+1's slot opens with $0.50 of descendant spend, then a
        // day-D record arrives late (out-of-order persistence around UTC
        // midnight) with $0.80.
        child
            .record_usage_with_agent(usage_on(0.50, day_d1), Some("child"))
            .unwrap();
        child
            .record_usage_with_agent(usage_on(0.80, day_d), Some("child"))
            .unwrap();

        // Day D+1's total is unchanged: the ancestor's day-D+1 check
        // still counts exactly the $0.50 that landed on day D+1, so the
        // $0.60 estimate is refused with the $0.50 current.
        match parent_scope
            .check_budget_at_period(0.60, period(day_d1))
            .unwrap()
        {
            BudgetCheck::Exceeded {
                current_usd,
                agent_alias,
                ..
            } => {
                assert!(
                    (current_usd - 0.50).abs() < 1e-9,
                    "day D+1 must keep its own $0.50 total: {current_usd}"
                );
                assert_eq!(agent_alias.as_deref(), Some("parent"));
            }
            other => panic!("expected ancestor-scoped Exceeded on day D+1, got {other:?}"),
        }

        // Day D reads zero: the late day-D record was dropped from the
        // accumulator, so the same estimate passes the ancestor's day-D
        // check instead of seeing the stale $0.80.
        assert!(
            matches!(
                parent_scope
                    .check_budget_at_period(0.60, period(day_d))
                    .unwrap(),
                BudgetCheck::Allowed
            ),
            "day D must read zero descendant spend: the older record was dropped"
        );
    }

    #[test]
    fn torn_trailing_line_is_reported_as_rejected() {
        let tmp = TempDir::new().unwrap();
        let storage_path = resolve_storage_path(tmp.path()).unwrap();
        if let Some(parent) = storage_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        let valid_usage = TokenUsage::new("test/model", 1000, 0, 0, 1.0, 1.0, 0.0);
        let valid_record = CostRecord::new("session-a", valid_usage.clone());

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&storage_path)
            .unwrap();
        writeln!(file, "{}", serde_json::to_string(&valid_record).unwrap()).unwrap();
        // A daemon killed mid-append leaves a truncated object at EOF.
        writeln!(
            file,
            "{{\"usage\":{{\"timestamp\":\"2026-10-01T12:00:00Z\",\"cost_usd\":0.5"
        )
        .unwrap();
        file.sync_all().unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let summary = tracker.get_summary_in_bounds(None, None).unwrap();

        assert_eq!(summary.request_count, 1, "the intact record still counts");
        assert!((summary.session_cost_usd - valid_usage.cost_usd).abs() < f64::EPSILON);
        // `/api/cost` serializes `CostSummary` directly, so the wire field is
        // what tells a consumer the totals above are incomplete.
        let wire = serde_json::to_value(&summary).unwrap();
        assert_eq!(wire["rejected_records"], serde_json::json!(1));

        // The torn bytes stay on disk: the reader never rewrites the ledger.
        let raw = fs::read_to_string(&storage_path).unwrap();
        assert!(raw.contains("\"cost_usd\":0.5"));
    }

    #[test]
    fn torn_tail_after_a_complete_record_is_reported_as_rejected() {
        let tmp = TempDir::new().unwrap();
        let storage_path = resolve_storage_path(tmp.path()).unwrap();
        if let Some(parent) = storage_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        let valid_usage = TokenUsage::new("test/model", 1000, 0, 0, 1.0, 1.0, 0.0);
        let valid_record = CostRecord::new("session-a", valid_usage);

        // Concatenated-record recovery keeps the complete prefix, but the
        // unreadable tail still makes the line incomplete.
        let mut line = serde_json::to_string(&valid_record).unwrap();
        line.push_str("{\"usage\":{\"timestamp\":\"2026-10-01T12:00:00Z\",\"cost_usd\":0.5");

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&storage_path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
        file.sync_all().unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let summary = tracker.get_summary_in_bounds(None, None).unwrap();

        assert_eq!(summary.request_count, 1, "recovery keeps the prefix");
        let wire = serde_json::to_value(&summary).unwrap();
        assert_eq!(wire["rejected_records"], serde_json::json!(1));
    }

    #[test]
    fn fully_recovered_concatenated_records_are_not_rejected() {
        let tmp = TempDir::new().unwrap();
        let storage_path = resolve_storage_path(tmp.path()).unwrap();
        if let Some(parent) = storage_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        let first = CostRecord::new(
            "session-a",
            TokenUsage::new("test/model", 1000, 0, 0, 1.0, 1.0, 0.0),
        );
        let second = CostRecord::new(
            "session-b",
            TokenUsage::new("test/model", 2000, 0, 0, 1.0, 1.0, 0.0),
        );

        let mut line = serde_json::to_string(&first).unwrap();
        line.push_str(&serde_json::to_string(&second).unwrap());

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&storage_path)
            .unwrap();
        writeln!(file, "{line}").unwrap();
        file.sync_all().unwrap();

        let tracker = CostTracker::new(enabled_config(), tmp.path()).unwrap();
        let summary = tracker.get_summary_in_bounds(None, None).unwrap();

        assert_eq!(summary.request_count, 2, "both complete records count");
        let wire = serde_json::to_value(&summary).unwrap();
        assert_eq!(wire["rejected_records"], serde_json::json!(0));
    }
}

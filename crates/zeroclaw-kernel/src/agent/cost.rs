use crate::cost::CostTracker;
use crate::cost::types::{BudgetCheck, TokenUsage as CostTokenUsage};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use zeroclaw_config::schema::Config;
use zeroclaw_providers::pricing::ModelRates;

// ── Cost tracking via task-local ──

pub type ModelProviderPricing = HashMap<String, HashMap<String, f64>>;

/// Per-scope token/cost accumulator derived from the usage events emitted
/// during a single task-local runtime invocation.
///
/// `input_tokens`/`output_tokens`/`cost_usd` accumulate every usage-bearing
/// attempt (accepted + rejected) for budgets, persistence, and peer scopes.
/// `last_input_tokens` is the accepted-only context-window fill: only the
/// accepted attempt may set it (see `settle_provider_attempts` and the
/// accepted-response record paths). It is a separate fact from the totals —
/// do not derive one from the other.
#[derive(Default, Clone, Copy, Debug)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub last_input_tokens: u64,
    /// Token subset that could not be priced. When non-zero, `cost_usd` is
    /// an incomplete total and must not be published as a complete cost.
    pub unpriced_tokens: u64,
}

impl TurnUsage {
    /// True when no tokens were billed and no cost was recorded. Used to
    /// skip emitting empty `AgentEnd` annotations when the turn produced
    /// no observable usage (e.g. a turn that returned early on error).
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0 && self.cost_usd == 0.0
    }

    /// The turn's cost, or `None` when any token-bearing usage could not be
    /// priced and `cost_usd` is therefore an incomplete total. Preserves
    /// `Some(0.0)` for fully priced, genuinely free usage.
    pub fn complete_cost(&self) -> Option<f64> {
        (self.unpriced_tokens == 0).then_some(self.cost_usd)
    }
}

pub fn build_model_provider_pricing(config: &Config) -> ModelProviderPricing {
    let mut pricing: ModelProviderPricing = HashMap::new();

    for (type_k, alias_k, profile) in config.providers.models.iter_entries() {
        let mut slot = profile.pricing.clone();
        apply_rate_sheet_pricing(config, type_k, &mut slot);
        if !slot.is_empty() {
            pricing.insert(format!("{type_k}.{alias_k}"), slot);
        }
    }

    pricing
}

pub fn tool_loop_cost_tracking_context_for_agent(
    config: &Config,
    agent_alias: &str,
) -> Option<ToolLoopCostTrackingContext> {
    CostTracker::get_or_init_global(config.cost.clone(), &config.data_dir)
        .map(|tracker| tool_loop_cost_tracking_context_from_tracker(config, agent_alias, tracker))
}

pub fn tool_loop_cost_tracking_context_from_tracker(
    config: &Config,
    agent_alias: &str,
    tracker: Arc<CostTracker>,
) -> ToolLoopCostTrackingContext {
    ToolLoopCostTrackingContext::new(tracker, Arc::new(build_model_provider_pricing(config)))
        .with_agent_alias(agent_alias)
}

pub fn build_type_level_model_provider_pricing(config: &Config) -> ModelProviderPricing {
    let mut pricing: ModelProviderPricing = HashMap::new();

    for (type_k, _alias_k, profile) in config.providers.models.iter_entries() {
        if profile.pricing.is_empty() {
            continue;
        }
        let slot = pricing.entry(type_k.to_string()).or_default();
        merge_pricing(slot, &profile.pricing);
    }

    for (provider_type, _model_id, _rates) in config.cost.rates.providers.models.iter_entries() {
        let slot = pricing.entry(provider_type.to_string()).or_default();
        apply_rate_sheet_pricing(config, provider_type, slot);
    }

    pricing
}

pub fn provider_pricing<'a>(
    pricing: &'a ModelProviderPricing,
    model_provider_name: &str,
) -> Option<&'a HashMap<String, f64>> {
    if let Some(slot) = pricing.get(model_provider_name) {
        return Some(slot);
    }

    // Type-keyed maps are still used in the channels path; when the lookup
    // arrives as `<type>.<alias>`, fall back to the bare provider family.
    if let Some((provider_type, _alias)) = model_provider_name.split_once('.')
        && let Some(slot) = pricing.get(provider_type)
    {
        return Some(slot);
    }

    // Some call sites surface only the bare provider type while the
    // pricing view is keyed by `<type>.<alias>`. Fall back only when the
    // type resolves to exactly one alias entry so pricing stays deterministic.
    let prefix = format!("{model_provider_name}.");
    let mut matches = pricing
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(_, slot)| slot);
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first)
    } else {
        None
    }
}

fn apply_rate_sheet_pricing(config: &Config, provider_type: &str, slot: &mut HashMap<String, f64>) {
    for (rate_provider_type, model_id, rates) in config.cost.rates.providers.models.iter_entries() {
        if rate_provider_type != provider_type {
            continue;
        }
        if let Some(input) = rates.input_per_mtok {
            slot.insert(format!("{model_id}.input"), input);
        }
        if let Some(output) = rates.output_per_mtok {
            slot.insert(format!("{model_id}.output"), output);
        }
        if let Some(cached) = rates.cached_input_per_mtok {
            slot.insert(format!("{model_id}.cached_input"), cached);
        }
        if let Some(write) = rates.cache_write_per_mtok {
            slot.insert(format!("{model_id}.cache_write"), write);
        }
    }
}

fn merge_pricing(slot: &mut HashMap<String, f64>, pricing: &HashMap<String, f64>) {
    for (key, value) in pricing {
        slot.insert(key.clone(), *value);
    }
}

/// Context for cost tracking within the tool call loop.
/// Scoped via `tokio::task_local!` at call sites (channels, gateway).
#[derive(Clone)]
pub struct ToolLoopCostTrackingContext {
    /// Shared cost tracker. `None` for usage-only contexts that accumulate
    /// per-turn token totals without persisting cost records or enforcing
    /// budgets (see [`Self::usage_only`]).
    pub tracker: Option<Arc<CostTracker>>,
    pub model_provider_pricing: Arc<ModelProviderPricing>,
    /// Per-scope usage accumulator so wrapping code can read token/cost
    /// totals after the scoped future exits (without racing concurrent
    /// traffic sharing the same tracker).
    pub turn_usage: Arc<Mutex<TurnUsage>>,
    /// Alias of the agent driving this turn. Stamped onto persisted
    /// `CostRecord`s so `/api/cost?agent=<alias>` can attribute spend.
    pub agent_alias: Option<String>,
}

impl ToolLoopCostTrackingContext {
    pub fn new(
        tracker: Arc<CostTracker>,
        model_provider_pricing: Arc<ModelProviderPricing>,
    ) -> Self {
        Self {
            tracker: Some(tracker),
            model_provider_pricing,
            turn_usage: Arc::new(Mutex::new(TurnUsage::default())),
            agent_alias: None,
        }
    }

    pub fn usage_only() -> Self {
        Self {
            tracker: None,
            model_provider_pricing: Arc::new(ModelProviderPricing::new()),
            turn_usage: Arc::new(Mutex::new(TurnUsage::default())),
            agent_alias: None,
        }
    }

    /// Attach an agent alias to this context so subsequent
    /// `record_tool_loop_cost_usage` calls stamp records with it.
    #[must_use]
    pub fn with_agent_alias(mut self, agent_alias: impl Into<String>) -> Self {
        self.agent_alias = Some(agent_alias.into());
        self
    }

    pub fn snapshot_turn_usage(&self) -> TurnUsage {
        TOOL_LOOP_TURN_USAGE
            .try_with(|turn_usage| turn_usage.as_ref().map(|u| *u.lock()).unwrap_or_default())
            .unwrap_or_else(|_| *self.turn_usage.lock())
    }
}

tokio::task_local! {
    pub static TOOL_LOOP_COST_TRACKING_CONTEXT: Option<ToolLoopCostTrackingContext>;
}

tokio::task_local! {
    pub static TOOL_LOOP_TURN_USAGE: Option<Arc<Mutex<TurnUsage>>>;
}

fn resolve_rates_opt(pricing: &HashMap<String, f64>, model: &str) -> ModelRates {
    let try_lookup = |key: &str| -> ModelRates {
        let input = pricing.get(&format!("{key}.input")).copied();
        let output = pricing.get(&format!("{key}.output")).copied();
        let cached = pricing.get(&format!("{key}.cached_input")).copied();
        let write = pricing.get(&format!("{key}.cache_write")).copied();
        let flat = pricing.get(key).copied();
        ModelRates {
            input_per_mtok: input.or(flat),
            output_per_mtok: output.or(flat),
            cached_input_per_mtok: cached,
            cache_write_per_mtok: write,
        }
    };

    // Merge candidates from most-specific to least-specific. A model-key
    // entry may contain only the write rate while the suffix entry carries
    // the other dimensions; stopping at the first non-empty entry would lose
    // those fallback rates.
    zeroclaw_providers::pricing::model_id_candidates(model)
        .map(try_lookup)
        .fold(ModelRates::default(), |resolved, candidate| {
            resolved.or(candidate)
        })
}

fn live_pricing_for(model_provider_name: &str, model: &str) -> Option<ModelRates> {
    let snapshot = zeroclaw_providers::pricing::current_snapshot();
    zeroclaw_providers::pricing::lookup(&snapshot, model_provider_name, model).copied()
}

/// Merge configured rates with the live-price fallback without discarding
/// whether each dimension was present. Config wins per dimension
/// ([`ModelRates::or`]); live only fills dimensions config left unset.
fn merge_config_and_live_rates(config_rates: ModelRates, live: Option<ModelRates>) -> ModelRates {
    config_rates.or(live.unwrap_or_default())
}

fn normalized_rates(rates: ModelRates) -> ModelRates {
    let valid =
        |rate: Option<f64>| rate.filter(|value| zeroclaw_config::cost::is_sane_usd_rate(*value));
    ModelRates {
        input_per_mtok: valid(rates.input_per_mtok),
        output_per_mtok: valid(rates.output_per_mtok),
        cached_input_per_mtok: valid(rates.cached_input_per_mtok),
        cache_write_per_mtok: valid(rates.cache_write_per_mtok),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct UnpricedUsage {
    tokens: u64,
    dimensions: Vec<&'static str>,
}

fn unpriced_usage(
    rates: ModelRates,
    input_tokens: u64,
    cached_input_tokens: u64,
    cache_creation_input_tokens: u64,
    output_tokens: u64,
) -> UnpricedUsage {
    let cached_input_tokens = cached_input_tokens.min(input_tokens);
    let cache_creation_input_tokens =
        cache_creation_input_tokens.min(input_tokens.saturating_sub(cached_input_tokens));
    let write_rate_applies = rates.cache_write_per_mtok.is_some_and(|rate| rate > 0.0);
    let uncached_input_tokens = input_tokens.saturating_sub(cached_input_tokens);
    let ordinary_input_tokens = uncached_input_tokens.saturating_sub(if write_rate_applies {
        cache_creation_input_tokens
    } else {
        0
    });
    let mut unpriced = UnpricedUsage::default();
    if rates.input_per_mtok.is_none() {
        unpriced.tokens = unpriced.tokens.saturating_add(ordinary_input_tokens);
        if ordinary_input_tokens > 0 {
            unpriced.dimensions.push("input");
        }
    }
    if rates.cached_input_per_mtok.is_none() && rates.input_per_mtok.is_none() {
        unpriced.tokens = unpriced.tokens.saturating_add(cached_input_tokens);
        if cached_input_tokens > 0 {
            unpriced.dimensions.push("cached_input");
        }
    }
    if rates.output_per_mtok.is_none() {
        unpriced.tokens = unpriced.tokens.saturating_add(output_tokens);
        if output_tokens > 0 {
            unpriced.dimensions.push("output");
        }
    }
    unpriced
}

#[cfg(test)]
fn unpriced_tokens_for_usage(
    rates: ModelRates,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
) -> u64 {
    unpriced_usage(rates, input_tokens, cached_input_tokens, 0, output_tokens).tokens
}

/// A model with token usage whose ledger records explicitly report that one
/// or more token-bearing pricing dimensions were unavailable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpricedModel {
    pub model: String,
    pub unpriced_tokens: u64,
}

/// Return per-model unpriced token subsets from the ledger-derived summary,
/// sorted by model id for stable output.
pub fn unpriced_models_in_summary(
    by_model: &HashMap<String, zeroclaw_config::cost::ModelStats>,
) -> Vec<UnpricedModel> {
    let mut out: Vec<UnpricedModel> = by_model
        .values()
        .filter(|m| m.unpriced_tokens > 0)
        .map(|m| UnpricedModel {
            model: m.model.clone(),
            unpriced_tokens: m.unpriced_tokens,
        })
        .collect();
    out.sort_by(|a, b| a.model.cmp(&b.model));
    out
}

/// Record usage from a rejected provider attempt without replacing the accepted
/// response's context-window fill.
pub fn record_rejected_tool_loop_cost_usage(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
) -> Option<(u64, f64)> {
    record_tool_loop_cost_usage_inner(model_provider_name, model, usage, false)
}

/// Record token usage from an accepted LLM response via the task-local cost
/// tracker. Returns `(total_tokens, cost_usd)` on success, `None` when not
/// scoped or no usage.
pub fn record_tool_loop_cost_usage(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
) -> Option<(u64, f64)> {
    record_tool_loop_cost_usage_inner(model_provider_name, model, usage, true)
}

/// Compute cost_usd for a provider/model/usage triple using the task-local
/// pricing context but WITHOUT updating any accumulators. For emitting
/// Usage events for rejected attempts where the cost is already accounted
/// via settle_provider_attempts. Prices the usage exactly like the
/// settlement path, including the cache-write band, so the projected
/// rejected cost and the settled record agree.
pub fn compute_cost_usd(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
) -> Option<f64> {
    price_usage(model_provider_name, model, usage, None).map(|(cost_usage, _)| cost_usage.cost_usd)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AttemptPricing {
    RateSheet,
    Unattributed,
    ChargeUnknown,
    NotBilled,
}

impl AttemptPricing {
    fn for_attempt(attempt: Option<&zeroclaw_providers::dispatch::AccountedAttempt>) -> Self {
        match attempt {
            Some(attempt) => {
                Self::from_evidence(attempt.is_model_attributed(), attempt.chargeability())
            }
            None => Self::RateSheet,
        }
    }

    fn from_evidence(
        attributed: bool,
        chargeability: zeroclaw_providers::dispatch::AttemptChargeability,
    ) -> Self {
        if !attributed {
            return Self::Unattributed;
        }
        match chargeability {
            zeroclaw_providers::dispatch::AttemptChargeability::Unknown => Self::ChargeUnknown,
            zeroclaw_providers::dispatch::AttemptChargeability::NotBilled => Self::NotBilled,
            zeroclaw_providers::dispatch::AttemptChargeability::Billable => Self::RateSheet,
        }
    }
}

/// Project an attempt's cost without assigning a price to unknown chargeability.
pub(crate) fn compute_attempt_cost_usd(
    attempt: &zeroclaw_providers::dispatch::AccountedAttempt,
    usage: &zeroclaw_providers::traits::TokenUsage,
) -> Option<f64> {
    if AttemptPricing::for_attempt(Some(attempt)) == AttemptPricing::ChargeUnknown {
        return None;
    }
    price_usage_with_attribution(
        attempt.provider_ref(),
        attempt.model(),
        usage,
        None,
        AttemptPricing::for_attempt(Some(attempt)),
    )
    .map(|(cost_usage, _)| cost_usage.cost_usd)
}

/// Record accepted usage with the actual attempt's pricing authority, when known.
pub(crate) fn record_accepted_attempt_cost_usage(
    provider: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
    attempt: Option<&zeroclaw_providers::dispatch::AccountedAttempt>,
) -> Option<(u64, f64)> {
    let (provider, model) = attempt
        .map(|attempt| (attempt.provider_ref(), attempt.model()))
        .unwrap_or((provider, model));
    record_tool_loop_cost_usage_with_attribution(
        provider,
        model,
        usage,
        true,
        None,
        AttemptPricing::for_attempt(attempt),
    )
}

/// Resolve the effective rate sheet for one attempt from the task-local
/// pricing context and price its usage, without touching any accumulator or
/// tracker. Shared by the settlement path and the rejected-attempt projection
/// so both derive the same cost from the same usage. Returns `None` when no
/// cost-tracking context is scoped or the usage carries no input/output
/// tokens.
fn price_usage(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
    live_override: Option<ModelRates>,
) -> Option<(CostTokenUsage, UnpricedUsage)> {
    price_usage_with_attribution(
        model_provider_name,
        model,
        usage,
        live_override,
        AttemptPricing::RateSheet,
    )
}

fn price_usage_with_attribution(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
    live_override: Option<ModelRates>,
    disposition: AttemptPricing,
) -> Option<(CostTokenUsage, UnpricedUsage)> {
    let input_tokens = usage.input_tokens.unwrap_or(0);
    let output_tokens = usage.output_tokens.unwrap_or(0);
    let cached_input_tokens = usage.cached_input_tokens.unwrap_or(0);
    let total_tokens = input_tokens.saturating_add(output_tokens);
    if total_tokens == 0 {
        return None;
    }

    let ctx = TOOL_LOOP_COST_TRACKING_CONTEXT
        .try_with(Clone::clone)
        .ok()
        .flatten()?;
    if disposition != AttemptPricing::RateSheet {
        let cache_creation_input_tokens = usage
            .cache_creation_input_tokens
            .unwrap_or(0)
            .min(input_tokens.saturating_sub(cached_input_tokens));
        let mut cost_usage = CostTokenUsage::new_with_cache_write(
            model,
            input_tokens,
            cached_input_tokens,
            cache_creation_input_tokens,
            output_tokens,
            0.0,
            0.0,
            0.0,
            0.0,
        );
        cost_usage.reasoning_tokens = usage.reasoning_tokens;
        cost_usage.provider_total_tokens = usage.provider_total_tokens;
        cost_usage.provider_cost_usd = usage.provider_cost_usd;
        return Some((
            cost_usage,
            UnpricedUsage {
                tokens: if disposition == AttemptPricing::NotBilled {
                    0
                } else {
                    total_tokens
                },
                dimensions: Vec::new(),
            },
        ));
    }
    let pricing = provider_pricing(&ctx.model_provider_pricing, model_provider_name);
    let config_rates = normalized_rates(
        pricing
            .map(|map| resolve_rates_opt(map, model))
            .unwrap_or_default(),
    );

    // Live-price FALLBACK fills only the dimensions config left unset; never
    // fetches on this path (reads a cached snapshot, empty unless a provider
    // opted into `live_pricing`). Cache writes are optional for completeness
    // because they fall back to the ordinary input rate, but a cached live
    // write rate must still be allowed to fill that absent dimension.
    let live = if let Some(live) = live_override {
        (!config_rates.is_complete() || config_rates.cache_write_per_mtok.is_none()).then_some(live)
    } else {
        (!config_rates.is_complete() || config_rates.cache_write_per_mtok.is_none())
            .then(|| live_pricing_for(model_provider_name, model))
            .flatten()
    };
    let mut rates = normalized_rates(merge_config_and_live_rates(config_rates, live));

    // The catalog is the final per-dimension fallback, not an all-or-nothing
    // replacement. Preserve every configured/live value (including an
    // explicit free 0.0) and fill only the dimensions still absent.
    if let Some((cat_in, cat_out, cat_cached)) =
        crate::agent::pricing_catalog::global_pricing_rates(model)
    {
        rates = rates.or(ModelRates {
            input_per_mtok: (cat_in > 0.0).then_some(cat_in),
            output_per_mtok: (cat_out > 0.0).then_some(cat_out),
            cached_input_per_mtok: (cat_cached > 0.0).then_some(cat_cached),
            cache_write_per_mtok: None,
        });
    }

    rates = normalized_rates(rates);
    let cache_creation_input_tokens = usage
        .cache_creation_input_tokens
        .unwrap_or(0)
        .min(input_tokens.saturating_sub(cached_input_tokens));
    let unpriced = unpriced_usage(
        rates,
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        output_tokens,
    );
    let mut cost_usage = CostTokenUsage::new_with_cache_write(
        model,
        input_tokens,
        cached_input_tokens,
        cache_creation_input_tokens,
        output_tokens,
        rates.input_per_mtok.unwrap_or(0.0),
        rates.cached_input_per_mtok.unwrap_or(0.0),
        rates.cache_write_per_mtok.unwrap_or(0.0),
        rates.output_per_mtok.unwrap_or(0.0),
    );
    // Preserve provider-reported totals without changing rate-sheet pricing or
    // the recomputed `total_tokens = input + output` contract.
    cost_usage.reasoning_tokens = usage.reasoning_tokens;
    cost_usage.provider_total_tokens = usage.provider_total_tokens;
    cost_usage.provider_cost_usd = usage.provider_cost_usd;
    Some((cost_usage, unpriced))
}

/// Settle the immutable physical-attempt report exactly once.  Only complete
/// usage (or a valid lower-bound observation preserved after interruption) is
/// recorded, regardless of chargeability. Accepted context-window fill remains
/// a property of the selected final leaf rather than the aggregate.
pub(crate) struct BillableProviderAttempt<'a> {
    pub index: usize,
    pub attempt: &'a zeroclaw_providers::dispatch::AccountedAttempt,
    pub usage: &'a zeroclaw_providers::traits::TokenUsage,
}

/// Pure, ordered projection for current BestEffort settlement and the future
/// task-attributed persistence caller. An interrupted lower bound needs both
/// reported counts and a representable total to enter this view.
pub(crate) fn billable_provider_attempts(
    attempts: &[zeroclaw_providers::dispatch::AccountedAttempt],
) -> impl Iterator<Item = BillableProviderAttempt<'_>> {
    use zeroclaw_providers::dispatch::AttemptUsageOutcome;

    attempts.iter().enumerate().filter_map(|(index, attempt)| {
        let usage = match attempt.outcome() {
            AttemptUsageOutcome::Complete(usage) => Some(usage),
            AttemptUsageOutcome::OutcomeUnknown {
                observed: Some(usage),
            } => usage
                .input_tokens
                .zip(usage.output_tokens)
                .and_then(|(input, output)| input.checked_add(output))
                .map(|_| usage),
            AttemptUsageOutcome::Missing
            | AttemptUsageOutcome::Invalid { .. }
            | AttemptUsageOutcome::OutcomeUnknown { observed: None } => None,
        };
        usage.map(|usage| BillableProviderAttempt {
            index,
            attempt,
            usage,
        })
    })
}

pub(crate) fn settle_provider_attempts(
    attempts: &[zeroclaw_providers::dispatch::AccountedAttempt],
    accepted_attempt: Option<usize>,
) {
    for event in billable_provider_attempts(attempts) {
        let updates_context_window_fill = accepted_attempt == Some(event.index);
        let _ = record_tool_loop_cost_usage_with_attribution(
            event.attempt.provider_ref(),
            event.attempt.model(),
            event.usage,
            updates_context_window_fill,
            None,
            AttemptPricing::for_attempt(Some(event.attempt)),
        );
    }
}

/// Settles the attempts a provider call had already finished when the call is
/// dropped before its owner settles them: a caller's timeout or an aborted task
/// drops the call first, and the scope's report must be taken even then. The
/// owner disarms it once it takes the report itself. Settling reads the cost
/// task-local, which tokio keeps set while it drops a future scoped under it,
/// so a timeout outside that scope still bills. Only the ledger and the turn's
/// totals see these attempts: the owner's caller is gone, so no per-attempt
/// usage summary or usage event reports them.
pub(crate) struct SettleIfDropped<'a>(Option<&'a zeroclaw_providers::dispatch::AccountedChatScope>);

impl<'a> SettleIfDropped<'a> {
    pub(crate) fn new(scope: &'a zeroclaw_providers::dispatch::AccountedChatScope) -> Self {
        Self(Some(scope))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for SettleIfDropped<'_> {
    fn drop(&mut self) {
        if let Some(scope) = self.0.take() {
            // An attempt still in flight closes as unknown and is billed only for
            // usage already observed.
            settle_provider_attempts(scope.take().attempts(), None);
        }
    }
}

fn record_tool_loop_cost_usage_inner(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
    updates_context_window_fill: bool,
) -> Option<(u64, f64)> {
    record_tool_loop_cost_usage_inner_with_live(
        model_provider_name,
        model,
        usage,
        updates_context_window_fill,
        None,
    )
}

fn record_tool_loop_cost_usage_inner_with_live(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
    updates_context_window_fill: bool,
    live_override: Option<ModelRates>,
) -> Option<(u64, f64)> {
    record_tool_loop_cost_usage_with_attribution(
        model_provider_name,
        model,
        usage,
        updates_context_window_fill,
        live_override,
        AttemptPricing::RateSheet,
    )
}

fn record_tool_loop_cost_usage_with_attribution(
    model_provider_name: &str,
    model: &str,
    usage: &zeroclaw_providers::traits::TokenUsage,
    updates_context_window_fill: bool,
    live_override: Option<ModelRates>,
    disposition: AttemptPricing,
) -> Option<(u64, f64)> {
    let input_tokens = usage.input_tokens.unwrap_or(0);
    let output_tokens = usage.output_tokens.unwrap_or(0);
    let (mut cost_usage, unpriced) = price_usage_with_attribution(
        model_provider_name,
        model,
        usage,
        live_override,
        disposition,
    )?;
    let ctx = TOOL_LOOP_COST_TRACKING_CONTEXT
        .try_with(Clone::clone)
        .ok()
        .flatten()?;

    cost_usage.unpriced_tokens = unpriced.tokens;
    cost_usage.pricing_available = unpriced.tokens == 0;

    if disposition == AttemptPricing::RateSheet && ctx.tracker.is_some() && unpriced.tokens > 0 {
        warn_once_missing_pricing(model_provider_name, model, &unpriced.dimensions);
    }

    // Accumulate turn usage: prefer the caller-scoped TOOL_LOOP_TURN_USAGE
    // task-local (ws.rs gateway path), fall back to the context's own
    // turn_usage field (Agent::turn_streamed path, where the task-local is
    // not set up).
    let accumulated = TOOL_LOOP_TURN_USAGE.try_with(|turn_usage| {
        if let Some(turn_usage) = turn_usage {
            let mut usage = turn_usage.lock();
            usage.input_tokens = usage.input_tokens.saturating_add(input_tokens);
            usage.output_tokens = usage.output_tokens.saturating_add(output_tokens);
            usage.cost_usd += cost_usage.cost_usd;
            usage.unpriced_tokens = usage.unpriced_tokens.saturating_add(unpriced.tokens);
            if updates_context_window_fill {
                // Replace (not accumulate) last_input_tokens with the absolute
                // accepted provider-reported prompt size — this is the accurate
                // "context window fill" measure (see TurnUsage doc comment).
                usage.last_input_tokens = input_tokens;
            }
            true
        } else {
            false
        }
    });
    if !accumulated.unwrap_or(false) {
        let mut turn_usage = ctx.turn_usage.lock();
        turn_usage.input_tokens = turn_usage.input_tokens.saturating_add(input_tokens);
        turn_usage.output_tokens = turn_usage.output_tokens.saturating_add(output_tokens);
        turn_usage.cost_usd += cost_usage.cost_usd;
        turn_usage.unpriced_tokens = turn_usage.unpriced_tokens.saturating_add(unpriced.tokens);
        if updates_context_window_fill {
            // Replace (not accumulate) last_input_tokens with the absolute
            // accepted provider-reported prompt size.
            turn_usage.last_input_tokens = input_tokens;
        }
    }

    // External attribution retains the caller-visible conversation ID even
    // when persistence namespaces its key. Other surfaces keep their scoped
    // key; the tracker's own id is daemon-lifetime scoped.
    let conversation_id = zeroclaw_api::TOOL_LOOP_SESSION_ID
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .or_else(|| {
            zeroclaw_api::TOOL_LOOP_SESSION_KEY
                .try_with(Clone::clone)
                .ok()
                .flatten()
        });
    if let Some(tracker) = &ctx.tracker
        && let Err(error) = tracker.record_provider_usage_attributed(
            cost_usage.clone(),
            ctx.agent_alias.as_deref(),
            None,
            conversation_id,
            usage.cached_input_tokens.is_some(),
        )
    {
        ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_category(::zeroclaw_log::EventCategory::Provider).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"model_provider": model_provider_name, "model": model, "error": format!("{}", error)})), "Failed to record cost tracking usage: ");
    }

    Some((cost_usage.total_tokens, cost_usage.cost_usd))
}

/// Insert `(model_provider, model)` into `seen`. Returns `true` on first sighting,
/// `false` thereafter. Split out from `warn_once_missing_pricing` so the
/// dedup contract can be unit-tested with a caller-owned set instead of the
/// process-static one.
fn missing_pricing_first_sighting(
    seen: &Mutex<HashSet<(String, String)>>,
    model_provider: &str,
    model: &str,
) -> bool {
    seen.lock()
        .insert((model_provider.to_string(), model.to_string()))
}

fn warn_once_missing_pricing(model_provider: &str, model: &str, missing_dimensions: &[&str]) {
    static SEEN: OnceLock<Mutex<HashSet<(String, String)>>> = OnceLock::new();
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    let missing_dimensions = missing_dimensions.join(", ");
    if missing_pricing_first_sighting(seen, model_provider, model) {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Provider)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({
                    "model_provider": model_provider,
                    "model": model,
                    "missing_dimensions": missing_dimensions,
                })),
            "Cost tracking: pricing is incomplete for {model_provider}/{model} \
             (missing token rate dimensions: {missing_dimensions}). Usage for those \
             dimensions will be recorded with zero cost, so budget enforcement cannot \
             account for it. Add the missing USD rates to `[cost.rates]` or the \
             provider's legacy `pricing` table. \
             This warning fires once per (model_provider, model) pair per process."
        );
    } else {
        ::zeroclaw_log::record!(
            DEBUG,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_category(::zeroclaw_log::EventCategory::Provider)
                .with_attrs(
                    ::serde_json::json!({"model_provider": model_provider, "model": model})
                ),
            "Cost tracking recorded token usage with incomplete pricing"
        );
    }
}

/// The tracker of the scoped cost context, when one is scoped.
fn scoped_budget_tracker() -> Option<Arc<CostTracker>> {
    TOOL_LOOP_COST_TRACKING_CONTEXT
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .and_then(|ctx| ctx.tracker)
}

/// `[cost.enforcement] mode` from the scoped tracker's live config, the
/// same config its limits come from, so a reload applies at the next
/// check. `None` when no cost tracking context is scoped.
pub(crate) fn tool_loop_enforcement_mode() -> Option<String> {
    scoped_budget_tracker().map(|tracker| tracker.config().enforcement.mode)
}

/// The scoped tracker's per-hop and per-agent ceilings on their own (see
/// [`CostTracker::check_ceilings`]). `None` when no cost tracking context
/// is scoped.
pub(crate) fn check_tool_loop_ceilings() -> Option<anyhow::Result<BudgetCheck>> {
    scoped_budget_tracker().map(|tracker| tracker.check_ceilings())
}

/// Check budget before an LLM call. Returns `None` when no cost tracking
/// context is scoped (tests, delegate, CLI without cost config).
pub fn check_tool_loop_budget() -> Option<BudgetCheck> {
    TOOL_LOOP_COST_TRACKING_CONTEXT
        .try_with(Clone::clone)
        .ok()
        .flatten()
        .and_then(|ctx| {
            ctx.tracker
                .map(|tracker| tracker.check_budget(0.0).unwrap_or(BudgetCheck::Allowed))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_api::attribution::{Attributable, ModelProviderKind, ProviderKind, Role};
    use zeroclaw_api::model_provider::{ChatMessage, ChatRequest, ChatResponse, ModelProvider};
    use zeroclaw_config::schema::{Config, DeepseekModelProviderConfig, ModelProviderConfig};
    use zeroclaw_providers::ProviderDispatch;
    use zeroclaw_providers::dispatch::{AccountedChatScope, with_exact_dispatch_route};

    #[test]
    fn turn_usage_is_zero_skips_empty_usage() {
        assert!(TurnUsage::default().is_zero());

        let token_only = TurnUsage {
            input_tokens: 1,
            ..TurnUsage::default()
        };
        assert!(!token_only.is_zero());

        let cost_only = TurnUsage {
            cost_usd: 0.001,
            ..TurnUsage::default()
        };
        assert!(!cost_only.is_zero());
    }

    #[test]
    fn turn_usage_complete_cost_preserves_pricing_completeness() {
        // Fully priced, known non-zero cost.
        let known = TurnUsage {
            cost_usd: 0.042,
            ..TurnUsage::default()
        };
        assert_eq!(known.complete_cost(), Some(0.042));

        // Fully priced but genuinely free usage stays Some(0.0).
        let free = TurnUsage::default();
        assert_eq!(free.complete_cost(), Some(0.0));

        // Missing pricing: tokens recorded but no price → None, not Some(0.0).
        let missing = TurnUsage {
            input_tokens: 100,
            unpriced_tokens: 100,
            ..TurnUsage::default()
        };
        assert_eq!(missing.complete_cost(), None);

        // Mixed/partial pricing: some tokens priced, some not → None.
        let partial = TurnUsage {
            input_tokens: 200,
            cost_usd: 0.01,
            unpriced_tokens: 100,
            ..TurnUsage::default()
        };
        assert_eq!(partial.complete_cost(), None);
    }

    #[derive(Default)]
    struct CapturingObserver {
        events: parking_lot::Mutex<Vec<zeroclaw_api::observability_traits::ObserverEvent>>,
    }

    impl zeroclaw_api::observability_traits::Observer for CapturingObserver {
        fn record_event(&self, event: &zeroclaw_api::observability_traits::ObserverEvent) {
            self.events.lock().push(event.clone());
        }
        fn record_metric(&self, _metric: &zeroclaw_api::observability_traits::ObserverMetric) {}
        fn name(&self) -> &str {
            "capturing"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn agent_end_cost_reflects_pricing_completeness() {
        // Drive usage through the production recorder, then emit AgentEnd the
        // way the runtime/channel call sites do, and assert the emitted cost.
        // Known pricing → Some(cost); fully priced free → Some(0.0); missing
        // or partial pricing → None.
        type Case = (
            &'static str,
            &'static str,
            HashMap<String, f64>,
            Option<f64>,
        );
        let cases: Vec<Case> = vec![
            (
                "known",
                "known-model",
                pricing_with_cache("known-model", 2.0, 0.0, 5.0),
                Some((100.0 * 2.0 + 20.0 * 5.0) / 1_000_000.0),
            ),
            (
                "free",
                "free-model",
                pricing_with_cache("free-model", 0.0, 0.0, 0.0),
                Some(0.0),
            ),
            ("missing", "missing-model", HashMap::new(), None),
            (
                "partial",
                "partial-model",
                HashMap::from([("partial-model.input".to_string(), 2.0)]),
                None,
            ),
        ];

        for (provider, model, pricing, expected_cost) in cases {
            let workspace = tempfile::TempDir::new().unwrap();
            let tracker = Arc::new(
                CostTracker::new(
                    zeroclaw_config::schema::CostConfig::default(),
                    workspace.path(),
                )
                .unwrap(),
            );
            let ctx = ToolLoopCostTrackingContext::new(
                Arc::clone(&tracker),
                Arc::new(HashMap::from([(provider.to_string(), pricing)])),
            );
            let usage = zeroclaw_providers::traits::TokenUsage {
                input_tokens: Some(100),
                output_tokens: Some(20),
                cached_input_tokens: Some(0),
                cache_creation_input_tokens: None,
                ..Default::default()
            };

            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(
                    TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx.clone()), async {
                        record_tool_loop_cost_usage(provider, model, &usage)
                    }),
                )
                .expect("usage recorded");

            // Emit AgentEnd exactly as the runtime/channel call sites do.
            let observer = CapturingObserver::default();
            let turn_usage = ctx.snapshot_turn_usage();
            let tokens_used = (!turn_usage.is_zero()).then_some({
                zeroclaw_api::observability_traits::TurnTokenUsage {
                    input_tokens: turn_usage.input_tokens,
                    output_tokens: turn_usage.output_tokens,
                }
            });
            let mut guard = crate::observability::AgentTurnGuard::start(
                &observer, provider, model, None, None, None,
            );
            guard.set_usage(tokens_used, turn_usage.complete_cost());
            guard.finish();

            let cost = observer.events.lock().iter().find_map(|event| match event {
                zeroclaw_api::observability_traits::ObserverEvent::AgentEnd {
                    cost_usd, ..
                } => *cost_usd,
                _ => None,
            });
            match (cost, expected_cost) {
                (Some(actual), Some(expected)) => assert!(
                    (actual - expected).abs() < 1e-12,
                    "{provider}/{model}: {actual} != {expected}"
                ),
                (None, None) => {}
                (actual, expected) => {
                    panic!("{provider}/{model}: got {actual:?}, expected {expected:?}")
                }
            }
        }
    }

    struct ResetGlobalPricingCatalog;

    impl Drop for ResetGlobalPricingCatalog {
        fn drop(&mut self) {
            crate::agent::pricing_catalog::set_global_pricing_catalog(
                crate::agent::pricing_catalog::GlobalPricingCatalog::default(),
            );
        }
    }

    fn fresh_seen() -> Mutex<HashSet<(String, String)>> {
        Mutex::new(HashSet::new())
    }

    fn model_stats(
        model: &str,
        total_tokens: u64,
        cost_usd: f64,
        unpriced_tokens: u64,
    ) -> zeroclaw_config::cost::ModelStats {
        zeroclaw_config::cost::ModelStats {
            model: model.to_string(),
            cost_usd,
            input_tokens: total_tokens,
            cached_input_tokens: 0,
            output_tokens: 0,
            total_tokens,
            unpriced_tokens,
            request_count: 1,
        }
    }

    #[test]
    fn unpriced_models_use_recorded_provenance_not_aggregate_cost() {
        let mut by_model = HashMap::new();
        by_model.insert(
            "claude-haiku-4-5-20251001".to_string(),
            model_stats("claude-haiku-4-5-20251001", 9420, 0.0, 9420),
        );
        by_model.insert(
            "configured-free".to_string(),
            model_stats("configured-free", 1000, 0.0, 0),
        );
        by_model.insert("mixed".to_string(), model_stats("mixed", 3000, 0.05, 700));

        let unpriced = unpriced_models_in_summary(&by_model);
        assert_eq!(unpriced.len(), 2);
        assert_eq!(unpriced[0].model, "claude-haiku-4-5-20251001");
        assert_eq!(unpriced[0].unpriced_tokens, 9420);
        assert_eq!(unpriced[1].model, "mixed");
        assert_eq!(unpriced[1].unpriced_tokens, 700);
    }

    /// Output is sorted by model id for stable, deterministic status output.
    #[test]
    fn unpriced_models_are_sorted_by_id() {
        let mut by_model = HashMap::new();
        by_model.insert("zeta".to_string(), model_stats("zeta", 10, 0.0, 10));
        by_model.insert("alpha".to_string(), model_stats("alpha", 20, 0.0, 20));
        by_model.insert("mike".to_string(), model_stats("mike", 30, 0.0, 30));

        let unpriced = unpriced_models_in_summary(&by_model);
        let ids: Vec<&str> = unpriced.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "mike", "zeta"]);
    }

    #[test]
    fn genuinely_free_model_does_not_warn() {
        let mut by_model = HashMap::new();
        by_model.insert(
            "configured-free".to_string(),
            model_stats("configured-free", 1000, 0.0, 0),
        );
        assert!(unpriced_models_in_summary(&by_model).is_empty());
    }

    /// Routing Anthropic through the existing global catalog
    /// (rather than a bespoke hand-maintained table) prices a direct-provider
    /// Anthropic model by its bare model id. This is the drift-free path — the
    /// same catalog that prices every other provider.
    #[test]
    fn global_catalog_prices_anthropic_model_by_id() {
        use crate::agent::pricing_catalog::{
            GLOBAL_PRICING_CATALOG_TEST_LOCK, GlobalPricingCatalog, set_global_pricing_catalog,
        };
        let _catalog_lock = GLOBAL_PRICING_CATALOG_TEST_LOCK.lock();
        let _catalog_reset = ResetGlobalPricingCatalog;
        let catalog: GlobalPricingCatalog = serde_json::from_str(
            r#"{"models":{"claude-haiku-4-5-20251001":{"input_usd_per_mtok":1.0,"output_usd_per_mtok":5.0,"cache_read_usd_per_mtok":0.1}}}"#,
        )
        .expect("catalog json parses");
        set_global_pricing_catalog(catalog);

        let rates =
            crate::agent::pricing_catalog::global_pricing_rates("claude-haiku-4-5-20251001");
        assert_eq!(
            rates,
            Some((1.0, 5.0, 0.1)),
            "catalog must price the direct Anthropic model by its bare id"
        );
    }

    #[test]
    fn global_catalog_fills_only_missing_configured_dimensions() {
        use crate::agent::pricing_catalog::{
            GLOBAL_PRICING_CATALOG_TEST_LOCK, GlobalPricingCatalog, set_global_pricing_catalog,
        };
        let _catalog_lock = GLOBAL_PRICING_CATALOG_TEST_LOCK.lock();
        let _catalog_reset = ResetGlobalPricingCatalog;
        let catalog: GlobalPricingCatalog = serde_json::from_str(
            r#"{"models":{"partial-catalog-model":{"input_usd_per_mtok":1.0,"output_usd_per_mtok":5.0}}}"#,
        )
        .expect("catalog json parses");
        set_global_pricing_catalog(catalog);

        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let context = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "configured".to_string(),
                HashMap::from([("partial-catalog-model.input".to_string(), 2.0)]),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            ..Default::default()
        };

        let (_, cost_usd) = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(context), async {
                record_tool_loop_cost_usage("configured", "partial-catalog-model", &usage)
            }))
            .expect("partially configured usage");

        let expected = (100.0 * 2.0 + 20.0 * 5.0) / 1_000_000.0;
        assert!((cost_usd - expected).abs() < 1e-12);
        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert!(record.usage.pricing_available);
        assert_eq!(record.usage.unpriced_tokens, 0);
    }

    #[tokio::test]
    async fn settlement_uses_exact_attempt_routes_models_and_record_order() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    ..Default::default()
                },
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(HashMap::from([
            (
                "provider.first".to_string(),
                HashMap::from([("model-a.input".to_string(), 1.0)]),
            ),
            (
                "provider.second".to_string(),
                HashMap::from([("model-b.input".to_string(), 3.0)]),
            ),
        ]));
        let context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
        let first = PricedLeaf {
            alias: "wrapper.first",
        };
        let second = PricedLeaf {
            alias: "wrapper.second",
        };
        let messages = vec![ChatMessage::user("hello")];
        let scope = AccountedChatScope::new();

        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(context), async {
                scope
                    .scope(async {
                        assert!(
                            with_exact_dispatch_route(
                                "provider.first".to_string(),
                                "model-a".to_string(),
                                ProviderDispatch::from_ref(&first).chat(
                                    ChatRequest {
                                        messages: &messages,
                                        tools: None,
                                        thinking_level: None,
                                        thinking: None,
                                    },
                                    "ignored",
                                    None,
                                ),
                            )
                            .await
                            .is_ok()
                        );
                        assert!(
                            with_exact_dispatch_route(
                                "provider.second".to_string(),
                                "model-b".to_string(),
                                ProviderDispatch::from_ref(&second).chat(
                                    ChatRequest {
                                        messages: &messages,
                                        tools: None,
                                        thinking_level: None,
                                        thinking: None,
                                    },
                                    "ignored",
                                    None,
                                ),
                            )
                            .await
                            .is_ok()
                        );
                    })
                    .await;
                let report = scope.take();
                settle_provider_attempts(report.attempts(), None);
            })
            .await;

        let records = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<zeroclaw_config::cost::types::CostRecord>(line).unwrap()
            })
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].usage.model, "model-a");
        assert_eq!(records[1].usage.model, "model-b");
        assert!((records[0].usage.cost_usd - 1.0).abs() < 1e-12);
        assert!((records[1].usage.cost_usd - 3.0).abs() < 1e-12);
    }

    #[tokio::test]
    async fn reliable_rejected_with_usage_then_accepted_without_usage() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    ..Default::default()
                },
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = Arc::new(HashMap::from([
            (
                "provider.first".to_string(),
                HashMap::from([("model-a.input".to_string(), 1.0)]),
            ),
            (
                "provider.second".to_string(),
                HashMap::from([("model-b.input".to_string(), 3.0)]),
            ),
        ]));
        let context = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), pricing);
        let turn_usage_arc = Arc::clone(&context.turn_usage);
        let messages = vec![ChatMessage::user("hello")];
        let scope = AccountedChatScope::new();

        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(context), async {
                scope
                    .scope(async {
                        let first = FailingWithUsageLeaf {
                            alias: "wrapper.first",
                        };
                        let _ = with_exact_dispatch_route(
                            "provider.first".to_string(),
                            "model-a".to_string(),
                            ProviderDispatch::from_ref(&first).chat(
                                ChatRequest {
                                    messages: &messages,
                                    tools: None,
                                    thinking_level: None,
                                    thinking: None,
                                },
                                "ignored",
                                None,
                            ),
                        )
                        .await;
                        let second = NoUsageLeaf {
                            alias: "wrapper.second",
                        };
                        assert!(
                            with_exact_dispatch_route(
                                "provider.second".to_string(),
                                "model-b".to_string(),
                                ProviderDispatch::from_ref(&second).chat(
                                    ChatRequest {
                                        messages: &messages,
                                        tools: None,
                                        thinking_level: None,
                                        thinking: None,
                                    },
                                    "ignored",
                                    None,
                                ),
                            )
                            .await
                            .is_ok()
                        );
                    })
                    .await;
                let report = scope.take();
                settle_provider_attempts(report.attempts(), Some(1));
            })
            .await;

        let turn_usage = *turn_usage_arc.lock();
        let cost_from_a = 1_000_000_f64 / 1_000_000.0 * 1.0;
        assert!(
            (turn_usage.cost_usd - cost_from_a).abs() < 1e-12,
            "turn cost includes rejected A"
        );
        assert_eq!(
            turn_usage.input_tokens, 1_000_000,
            "turn input_tokens includes rejected A"
        );
        assert_eq!(turn_usage.output_tokens, 0);
    }

    struct PricedLeaf {
        alias: &'static str,
    }

    impl Attributable for PricedLeaf {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            self.alias
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for PricedLeaf {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(1_000_000),
                    output_tokens: Some(0),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    struct FailingWithUsageLeaf {
        alias: &'static str,
    }

    impl Attributable for FailingWithUsageLeaf {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            self.alias
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for FailingWithUsageLeaf {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("fail".to_string()),
                tool_calls: Vec::new(),
                usage: Some(zeroclaw_providers::traits::TokenUsage {
                    input_tokens: Some(1_000_000),
                    output_tokens: Some(0),
                    cached_input_tokens: None,
                    cache_creation_input_tokens: None,
                    ..Default::default()
                }),
                reasoning_content: None,
            })
        }
    }

    struct NoUsageLeaf {
        alias: &'static str,
    }

    impl Attributable for NoUsageLeaf {
        fn role(&self) -> Role {
            Role::Provider(ProviderKind::Model(ModelProviderKind::Custom))
        }

        fn alias(&self) -> &str {
            self.alias
        }
    }

    #[async_trait::async_trait]
    impl ModelProvider for NoUsageLeaf {
        async fn chat_with_system(
            &self,
            _system_prompt: Option<&str>,
            _message: &str,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<String> {
            Ok("ok".to_string())
        }

        async fn chat(
            &self,
            _request: ChatRequest<'_>,
            _model: &str,
            _temperature: Option<f64>,
        ) -> anyhow::Result<ChatResponse> {
            Ok(ChatResponse {
                text: Some("ok".to_string()),
                tool_calls: Vec::new(),
                usage: None,
                reasoning_content: None,
            })
        }
    }

    #[test]
    fn config_rate_wins_live_fills_only_gaps() {
        // Config priced ONLY input; live prices all three. Input must stay the
        // configured value; output/cached come from live.
        let config = ModelRates {
            input_per_mtok: Some(5.0),
            ..ModelRates::default()
        };
        let live = Some(ModelRates {
            input_per_mtok: Some(99.0),
            output_per_mtok: Some(15.0),
            cached_input_per_mtok: Some(1.5),
            cache_write_per_mtok: None,
        });
        assert_eq!(
            merge_config_and_live_rates(config, live),
            ModelRates {
                input_per_mtok: Some(5.0),
                output_per_mtok: Some(15.0),
                cached_input_per_mtok: Some(1.5),
                cache_write_per_mtok: None,
            }
        );
    }

    #[test]
    fn no_live_leaves_unconfigured_dimensions_zero() {
        // Empty config + no live snapshot must reproduce today's behavior
        // exactly: all rates zero.
        assert_eq!(
            merge_config_and_live_rates(ModelRates::default(), None),
            ModelRates::default()
        );
        // A configured zero (genuinely free) is preserved, not "filled".
        assert_eq!(
            merge_config_and_live_rates(
                ModelRates {
                    input_per_mtok: Some(0.0),
                    output_per_mtok: Some(0.0),
                    cached_input_per_mtok: None,
                    cache_write_per_mtok: None,
                },
                Some(ModelRates {
                    input_per_mtok: Some(3.0),
                    output_per_mtok: Some(9.0),
                    cached_input_per_mtok: Some(0.3),
                    cache_write_per_mtok: None,
                })
            ),
            ModelRates {
                input_per_mtok: Some(0.0),
                output_per_mtok: Some(0.0),
                cached_input_per_mtok: Some(0.3),
                cache_write_per_mtok: None,
            }
        );
    }

    #[test]
    fn unpriced_count_tracks_each_token_bearing_dimension() {
        let input_only = ModelRates {
            input_per_mtok: Some(0.0),
            output_per_mtok: None,
            cached_input_per_mtok: None,
            cache_write_per_mtok: None,
        };
        assert_eq!(unpriced_tokens_for_usage(input_only, 100, 0, 0), 0);
        assert_eq!(unpriced_tokens_for_usage(input_only, 100, 0, 1), 1);
        assert_eq!(
            unpriced_usage(input_only, 100, 0, 0, 1).dimensions,
            vec!["output"]
        );
        assert_eq!(unpriced_tokens_for_usage(input_only, 100, 100, 0), 0);

        let cached_only = ModelRates {
            input_per_mtok: None,
            output_per_mtok: None,
            cached_input_per_mtok: Some(0.0),
            cache_write_per_mtok: None,
        };
        assert_eq!(unpriced_tokens_for_usage(cached_only, 100, 100, 0), 0);
        assert_eq!(unpriced_tokens_for_usage(cached_only, 100, 99, 0), 1);
        assert_eq!(
            unpriced_usage(cached_only, 100, 0, 99, 0).dimensions,
            vec!["input"]
        );

        let write_priced = ModelRates {
            input_per_mtok: None,
            output_per_mtok: Some(0.0),
            cached_input_per_mtok: Some(0.0),
            cache_write_per_mtok: Some(12.5),
        };
        assert_eq!(
            unpriced_usage(write_priced, 100, 0, 100, 0).tokens,
            0,
            "a positive write rate prices the entire creation band"
        );

        let write_falls_back_to_input = ModelRates {
            cache_write_per_mtok: Some(0.0),
            ..write_priced
        };
        assert_eq!(
            unpriced_usage(write_falls_back_to_input, 100, 0, 100, 0).tokens,
            100,
            "a zero write rate must use ordinary input pricing"
        );
    }

    #[test]
    fn invalid_rates_are_removed_without_erasing_configured_zero() {
        let normalized = normalized_rates(ModelRates {
            input_per_mtok: Some(-1.0),
            output_per_mtok: Some(f64::INFINITY),
            cached_input_per_mtok: Some(f64::MAX),
            cache_write_per_mtok: None,
        });
        assert_eq!(normalized.input_per_mtok, None);
        assert_eq!(normalized.output_per_mtok, None);
        assert_eq!(normalized.cached_input_per_mtok, None);
        assert_eq!(unpriced_tokens_for_usage(normalized, 100, 80, 20), 120);

        let configured_free = normalized_rates(ModelRates {
            input_per_mtok: Some(0.0),
            output_per_mtok: Some(0.0),
            cached_input_per_mtok: Some(0.0),
            cache_write_per_mtok: None,
        });
        assert!(configured_free.is_complete());
        assert_eq!(unpriced_tokens_for_usage(configured_free, 100, 80, 20), 0);
    }

    #[test]
    fn first_sighting_returns_true() {
        let seen = fresh_seen();
        assert!(
            missing_pricing_first_sighting(&seen, "minimax", "MiniMax-M3"),
            "first observation of a (model_provider, model) pair must report first-sighting"
        );
    }

    #[test]
    fn second_sighting_same_pair_returns_false() {
        let seen = fresh_seen();
        assert!(missing_pricing_first_sighting(
            &seen,
            "minimax",
            "MiniMax-M3"
        ));
        assert!(
            !missing_pricing_first_sighting(&seen, "minimax", "MiniMax-M3"),
            "second sighting of the same pair must NOT re-fire WARN"
        );
    }

    #[test]
    fn different_models_under_same_provider_are_independent() {
        let seen = fresh_seen();
        assert!(missing_pricing_first_sighting(
            &seen,
            "minimax",
            "MiniMax-M3"
        ));
        assert!(
            missing_pricing_first_sighting(&seen, "minimax", "MiniMax-M2.7"),
            "different model under same model_provider is a distinct pair"
        );
    }

    #[test]
    fn provider_pricing_resolves_composite_and_bare_type_keys() {
        let mut model_rates: HashMap<String, f64> = HashMap::new();
        model_rates.insert("glm-5.1.input".to_string(), 1.4);
        model_rates.insert("glm-5.1.output".to_string(), 4.4);

        // CLI / agent-loop builder keys by the composite `<type>.<alias>`.
        let mut composite_keyed: ModelProviderPricing = HashMap::new();
        composite_keyed.insert("glm.default".to_string(), model_rates.clone());
        assert!(
            provider_pricing(&composite_keyed, "glm.default").is_some(),
            "composite-keyed map must resolve via the verbatim composite lookup"
        );

        // Channel orchestrator builder keys by the bare provider `<type>`, yet
        // the lookup still arrives as the composite alias — must fall back.
        let mut type_keyed: ModelProviderPricing = HashMap::new();
        type_keyed.insert("glm".to_string(), model_rates.clone());
        assert!(
            provider_pricing(&type_keyed, "glm.default").is_some(),
            "type-keyed map must resolve the composite alias via the bare-type fallback"
        );

        // An unrelated provider must not accidentally match.
        assert!(
            provider_pricing(&type_keyed, "openai.default").is_none(),
            "fallback must not resolve a provider type absent from the map"
        );
    }

    #[test]
    fn provider_pricing_resolves_exact_alias_when_type_is_ambiguous() {
        let pricing = HashMap::from([
            (
                "openai.fast".to_string(),
                HashMap::from([
                    ("gpt-4o-mini.input".to_string(), 0.15),
                    ("gpt-4o-mini.output".to_string(), 0.60),
                ]),
            ),
            (
                "openai.smart".to_string(),
                HashMap::from([
                    ("gpt-4o.input".to_string(), 2.50),
                    ("gpt-4o.output".to_string(), 10.00),
                ]),
            ),
        ]);

        let fast = provider_pricing(&pricing, "openai.fast").unwrap();
        assert_eq!(fast.get("gpt-4o-mini.input"), Some(&0.15));
        assert!(!fast.contains_key("gpt-4o.input"));
        assert!(provider_pricing(&pricing, "openai").is_none());
    }

    #[test]
    fn build_pricing_keeps_same_type_aliases_distinct() {
        use zeroclaw_config::schema::{ModelProviderConfig, OpenAIModelProviderConfig};

        let mut config = Config::default();
        config.providers.models.openai.insert(
            "fast".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o-mini".to_string()),
                    pricing: HashMap::from([
                        ("gpt-4o-mini.input".to_string(), 0.15),
                        ("gpt-4o-mini.output".to_string(), 0.60),
                    ]),
                    ..Default::default()
                },
            },
        );
        config.providers.models.openai.insert(
            "smart".to_string(),
            OpenAIModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("gpt-4o".to_string()),
                    pricing: HashMap::from([
                        ("gpt-4o.input".to_string(), 2.50),
                        ("gpt-4o.output".to_string(), 10.00),
                    ]),
                    ..Default::default()
                },
            },
        );

        let pricing = build_model_provider_pricing(&config);
        assert_eq!(
            provider_pricing(&pricing, "openai.fast")
                .unwrap()
                .get("gpt-4o-mini.input"),
            Some(&0.15)
        );
        assert_eq!(
            provider_pricing(&pricing, "openai.smart")
                .unwrap()
                .get("gpt-4o.output"),
            Some(&10.00)
        );
        assert!(provider_pricing(&pricing, "openai").is_none());
    }

    #[test]
    fn different_providers_for_same_model_are_independent() {
        // Same model name served by two different model_providers — operator may
        // configure them at different rates, so the warn must fire for each.
        let seen = fresh_seen();
        assert!(missing_pricing_first_sighting(
            &seen,
            "openrouter",
            "anthropic/claude-sonnet-4-5"
        ));
        assert!(
            missing_pricing_first_sighting(&seen, "anthropic", "anthropic/claude-sonnet-4-5"),
            "different model_provider for the same model is a distinct pair"
        );
    }

    #[test]
    fn empty_strings_dedup_independently() {
        // Defensive: empty model_provider or model shouldn't collide with each other.
        let seen = fresh_seen();
        assert!(missing_pricing_first_sighting(&seen, "", "model"));
        assert!(missing_pricing_first_sighting(&seen, "model_provider", ""));
        assert!(missing_pricing_first_sighting(&seen, "", ""));
        assert!(!missing_pricing_first_sighting(&seen, "", ""));
    }

    fn pricing_with_cache(
        model: &str,
        input: f64,
        cached_input: f64,
        output: f64,
    ) -> HashMap<String, f64> {
        let mut map = HashMap::new();
        map.insert(format!("{model}.input"), input);
        map.insert(format!("{model}.cached_input"), cached_input);
        map.insert(format!("{model}.output"), output);
        map
    }

    #[tokio::test]
    async fn unattributed_usage_skips_rates_without_reserving_its_label() {
        let mut pricing = pricing_with_cache("(unattributed)", 7.0, 3.0, 11.0);
        pricing.extend(pricing_with_cache(
            "claude-haiku-4-5-20251001",
            7.0,
            3.0,
            11.0,
        ));
        let mut ctx = ToolLoopCostTrackingContext::usage_only();
        ctx.model_provider_pricing = Arc::new(HashMap::from([("configured".to_string(), pricing)]));
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cached_input_tokens: Some(20),
            cache_creation_input_tokens: None,
            reasoning_tokens: Some(0),
            provider_total_tokens: Some(110),
            provider_cost_usd: Some(0.0123),
        };
        let live = ModelRates {
            input_per_mtok: Some(4.0),
            output_per_mtok: Some(5.0),
            cached_input_per_mtok: Some(2.0),
            cache_write_per_mtok: None,
        };
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                for model in ["(unattributed)", "claude-haiku-4-5-20251001"] {
                    let (record, unpriced) = price_usage_with_attribution(
                        "configured",
                        model,
                        &usage,
                        Some(live),
                        AttemptPricing::Unattributed,
                    )
                    .expect("scoped usage");
                    assert_eq!(record.cost_usd, 0.0);
                    assert_eq!(record.reasoning_tokens, Some(0));
                    assert_eq!(record.provider_total_tokens, Some(110));
                    assert_eq!(record.provider_cost_usd, Some(0.0123));
                    assert_eq!(unpriced.tokens, 110);
                    assert!(unpriced.dimensions.is_empty());
                    let (priced, priced_gap) = price_usage_with_attribution(
                        "configured",
                        model,
                        &usage,
                        Some(live),
                        AttemptPricing::RateSheet,
                    )
                    .expect("attributed usage");
                    assert!(priced.cost_usd > 0.0);
                    assert_eq!(priced_gap.tokens, 0);
                }
            })
            .await;
    }

    #[tokio::test]
    async fn chargeability_without_rates_keeps_all_usage_and_cost_provenance() {
        use zeroclaw_providers::dispatch::AttemptChargeability;
        assert!(matches!(
            AttemptPricing::from_evidence(false, AttemptChargeability::NotBilled),
            AttemptPricing::Unattributed
        ));
        assert!(matches!(
            AttemptPricing::from_evidence(true, AttemptChargeability::NotBilled),
            AttemptPricing::NotBilled
        ));
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cached_input_tokens: Some(20),
            cache_creation_input_tokens: Some(30),
            ..Default::default()
        };
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ToolLoopCostTrackingContext::usage_only()), async {
                for (disposition, expected_unpriced) in [
                    (AttemptPricing::NotBilled, 0),
                    (AttemptPricing::ChargeUnknown, 110),
                    (AttemptPricing::Unattributed, 110),
                ] {
                    let (priced, gap) = price_usage_with_attribution(
                        "provider.test",
                        "uncatalogued-model",
                        &usage,
                        None,
                        disposition,
                    )
                    .expect("scoped usage");
                    assert_eq!(priced.total_tokens, 110);
                    assert_eq!(priced.cached_input_tokens, 20);
                    assert_eq!(priced.cache_creation_input_tokens, 30);
                    assert_eq!(priced.cost_usd, 0.0);
                    assert_eq!(gap.tokens, expected_unpriced);
                }
            })
            .await;
    }

    #[tokio::test]
    async fn chargeability_prices_billed_cache_bands_and_keeps_unbilled_usage() {
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cached_input_tokens: Some(20),
            cache_creation_input_tokens: Some(30),
            ..Default::default()
        };
        let rates = ModelRates {
            input_per_mtok: Some(2.0),
            cached_input_per_mtok: Some(1.0),
            cache_write_per_mtok: Some(3.0),
            output_per_mtok: Some(4.0),
        };
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ToolLoopCostTrackingContext::usage_only()), async {
                let (billed, billed_gap) = price_usage_with_attribution(
                    "provider.test",
                    "uncatalogued-model",
                    &usage,
                    Some(rates),
                    AttemptPricing::RateSheet,
                )
                .unwrap();
                let (unbilled, unbilled_gap) = price_usage_with_attribution(
                    "provider.test",
                    "uncatalogued-model",
                    &usage,
                    Some(rates),
                    AttemptPricing::NotBilled,
                )
                .unwrap();
                assert!((billed.cost_usd - 0.000250).abs() < 1e-12);
                assert_eq!(unbilled.cost_usd, 0.0);
                assert_eq!(
                    (
                        billed.cached_input_tokens,
                        billed.cache_creation_input_tokens
                    ),
                    (20, 30)
                );
                assert_eq!(
                    (
                        unbilled.cached_input_tokens,
                        unbilled.cache_creation_input_tokens
                    ),
                    (20, 30)
                );
                assert_eq!((billed_gap.tokens, unbilled_gap.tokens), (0, 0));
            })
            .await;
    }

    fn pricing_with_cache_write(
        model: &str,
        input: f64,
        cached_input: f64,
        cache_write: f64,
        output: f64,
    ) -> HashMap<String, f64> {
        let mut map = pricing_with_cache(model, input, cached_input, output);
        map.insert(format!("{model}.cache_write"), cache_write);
        map
    }

    #[test]
    fn build_model_provider_pricing_prefers_rate_sheet_over_legacy_alias_pricing() {
        let mut config = Config::default();
        config.providers.models.deepseek.insert(
            "default".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("deepseek-v4-flash".into()),
                    pricing: HashMap::from([("deepseek-v4-flash.output".into(), 0.77)]),
                    ..Default::default()
                },
            },
        );
        config.cost.rates.providers.models.deepseek.insert(
            "deepseek-v4-flash".to_string(),
            zeroclaw_config::schema::ModelCostRates {
                input_per_mtok: Some(0.14),
                output_per_mtok: Some(0.28),
                cached_input_per_mtok: Some(0.0028),
                cache_write_per_mtok: None,
            },
        );

        let alias_map = build_model_provider_pricing(&config);
        let deepseek = alias_map
            .get("deepseek.default")
            .expect("deepseek alias pricing");
        assert_eq!(deepseek.get("deepseek-v4-flash.input").copied(), Some(0.14));
        assert_eq!(
            deepseek.get("deepseek-v4-flash.cached_input").copied(),
            Some(0.0028)
        );
        assert_eq!(
            deepseek.get("deepseek-v4-flash.output").copied(),
            Some(0.28),
            "cost.rates must remain the canonical pricing source"
        );
    }

    #[test]
    fn build_model_provider_pricing_keeps_alias_legacy_pricing_isolated() {
        let mut config = Config::default();
        config.providers.models.deepseek.insert(
            "work".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    pricing: HashMap::from([("deepseek-v4-flash.output".into(), 0.77)]),
                    ..Default::default()
                },
            },
        );
        config.providers.models.deepseek.insert(
            "personal".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    pricing: HashMap::from([("deepseek-v4-flash.output".into(), 0.91)]),
                    ..Default::default()
                },
            },
        );

        let alias_map = build_model_provider_pricing(&config);
        let work = alias_map.get("deepseek.work").expect("work alias pricing");
        let personal = alias_map
            .get("deepseek.personal")
            .expect("personal alias pricing");

        assert_eq!(work.get("deepseek-v4-flash.output").copied(), Some(0.77));
        assert_eq!(
            personal.get("deepseek-v4-flash.output").copied(),
            Some(0.91)
        );
    }

    #[test]
    fn build_type_level_model_provider_pricing_merges_aliases_and_rate_sheet() {
        let mut config = Config::default();
        config.providers.models.deepseek.insert(
            "work".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    pricing: HashMap::from([
                        ("deepseek-v4-flash.input".into(), 0.33),
                        ("deepseek-v4-flash.output".into(), 0.77),
                    ]),
                    ..Default::default()
                },
            },
        );
        config.providers.models.deepseek.insert(
            "personal".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    pricing: HashMap::from([("deepseek-v4-flash.output".into(), 0.91)]),
                    ..Default::default()
                },
            },
        );
        config.cost.rates.providers.models.deepseek.insert(
            "deepseek-v4-flash".to_string(),
            zeroclaw_config::schema::ModelCostRates {
                input_per_mtok: Some(0.14),
                output_per_mtok: Some(0.28),
                cached_input_per_mtok: Some(0.0028),
                cache_write_per_mtok: None,
            },
        );

        let by_type = build_type_level_model_provider_pricing(&config);
        let deepseek = by_type.get("deepseek").expect("deepseek type pricing");
        assert_eq!(deepseek.get("deepseek-v4-flash.input").copied(), Some(0.14));
        assert_eq!(
            deepseek.get("deepseek-v4-flash.output").copied(),
            Some(0.28)
        );
        assert_eq!(
            deepseek.get("deepseek-v4-flash.cached_input").copied(),
            Some(0.0028)
        );
    }

    #[test]
    fn build_type_level_model_provider_pricing_keeps_legacy_last_alias_wins_behavior() {
        let mut config = Config::default();
        config.providers.models.deepseek.insert(
            "work".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    pricing: HashMap::from([("deepseek-v4-flash.output".into(), 0.77)]),
                    ..Default::default()
                },
            },
        );
        config.providers.models.deepseek.insert(
            "personal".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    pricing: HashMap::from([("deepseek-v4-flash.output".into(), 0.91)]),
                    ..Default::default()
                },
            },
        );

        let mut expected = HashMap::new();
        for (type_k, _alias_k, profile) in config.providers.models.iter_entries() {
            if profile.pricing.is_empty() {
                continue;
            }
            let slot = expected
                .entry(type_k.to_string())
                .or_insert_with(HashMap::new);
            for (key, value) in &profile.pricing {
                slot.insert(key.clone(), *value);
            }
        }

        let by_type = build_type_level_model_provider_pricing(&config);
        let deepseek = by_type.get("deepseek").expect("deepseek type pricing");
        let expected_deepseek = expected.get("deepseek").expect("expected deepseek pricing");
        assert_eq!(deepseek, expected_deepseek);
    }

    #[test]
    fn record_tool_loop_cost_usage_applies_cached_input_pricing() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "deepseek".to_string(),
                pricing_with_cache("deepseek-chat", 0.27, 0.027, 1.10),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(5_000),
            output_tokens: Some(200),
            cached_input_tokens: Some(4_000),
            cache_creation_input_tokens: Some(1_000),
            ..Default::default()
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (total_tokens, cost_usd) = runtime
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                record_tool_loop_cost_usage("deepseek", "deepseek-chat", &usage)
            }))
            .expect("cost usage");

        let expected = (1_000.0 * 0.27 / 1_000_000.0)
            + (4_000.0 * 0.027 / 1_000_000.0)
            + (200.0 * 1.10 / 1_000_000.0);
        assert_eq!(total_tokens, 5_200);
        assert!((cost_usd - expected).abs() < 1e-12);

        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert_eq!(record.usage.cached_input_tokens, 4_000);
        assert_eq!(record.usage.billable_input_tokens(), 1_000);
    }

    #[tokio::test]
    async fn unattributed_ledger_preserves_optional_carriers_without_pricing() {
        // The logging subscriber and warning deduplication are process-global.
        // Isolate this test so parallel tests cannot hide or create a warning.
        const CHILD: &str = "ZEROCLAW_TEST_UNATTRIBUTED_COST_WARNING";
        const TEST: &str =
            "agent::cost::tests::unattributed_ledger_preserves_optional_carriers_without_pricing";
        if std::env::var_os(CHILD).is_none() {
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
                .env(CHILD, "1")
                .kill_on_drop(true)
                .output()
                .await
                .expect("run isolated cost-warning test");
            assert!(
                output.status.success(),
                "isolated cost-warning test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated cost-warning test did not run exactly one test"
            );
            return;
        }
        zeroclaw_log::try_install_capture_subscriber();
        assert!(zeroclaw_log::__private_test_capture_layer_active());
        let mut events = zeroclaw_log::subscribe_or_install();
        let catalog = serde_json::from_str(
            r#"{"models":{"(unattributed)":{"input_usd_per_mtok":1.0,"output_usd_per_mtok":1.0}}}"#,
        )
        .expect("pricing catalog");
        crate::agent::pricing_catalog::set_global_pricing_catalog(catalog);
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "provider".to_string(),
                pricing_with_cache("(unattributed)", 1.0, 1.0, 1.0),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(5_000),
            output_tokens: Some(200),
            cached_input_tokens: Some(4_000),
            cache_creation_input_tokens: Some(1_000),
            reasoning_tokens: Some(0),
            provider_total_tokens: Some(5_350),
            provider_cost_usd: Some(0.0123),
        };
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                record_tool_loop_cost_usage_with_attribution(
                    "provider",
                    "(unattributed)",
                    &usage,
                    true,
                    Some(ModelRates {
                        input_per_mtok: Some(1.0),
                        output_per_mtok: Some(1.0),
                        cached_input_per_mtok: Some(1.0),
                        cache_write_per_mtok: Some(1.0),
                    }),
                    AttemptPricing::Unattributed,
                )
                .expect("recorded usage");
            })
            .await;
        let is_pricing_warning = |event: &serde_json::Value| {
            event["message"]
                .as_str()
                .is_some_and(|message| message.contains("Cost tracking: pricing is incomplete"))
        };
        assert!(
            !std::iter::from_fn(|| events.try_recv().ok()).any(|event| is_pricing_warning(&event)),
            "unattributed usage must not emit a missing-pricing warning"
        );
        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("cost ledger");
        let mut lines = stored.lines();
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(lines.next().expect("one record")).unwrap();
        assert!(lines.next().is_none());
        assert_eq!(record.usage.cost_usd, 0.0);
        assert!(!record.usage.pricing_available);
        assert_eq!(record.usage.unpriced_tokens, 5_200);
        assert_eq!(record.usage.reasoning_tokens, Some(0));
        assert_eq!(record.usage.provider_total_tokens, Some(5_350));
        assert_eq!(record.usage.provider_cost_usd, Some(0.0123));

        // A matching attributed, unpriced attempt must still warn. This also
        // proves the negative assertion above observed a working log pipeline.
        crate::agent::pricing_catalog::set_global_pricing_catalog(
            crate::agent::pricing_catalog::GlobalPricingCatalog::default(),
        );
        let unpriced_ctx = ToolLoopCostTrackingContext::new(tracker, Arc::new(HashMap::new()));
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(unpriced_ctx), async {
                record_tool_loop_cost_usage_with_attribution(
                    "provider",
                    "(unattributed)",
                    &usage,
                    true,
                    None,
                    AttemptPricing::RateSheet,
                )
                .expect("recorded attributed usage");
            })
            .await;
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).any(|event| is_pricing_warning(&event)),
            "attributed unpriced usage must emit a missing-pricing warning"
        );
    }

    #[tokio::test]
    async fn unbilled_usage_without_rates_does_not_warn() {
        const CHILD: &str = "ZEROCLAW_TEST_UNBILLED_COST_WARNING";
        const TEST: &str = "agent::cost::tests::unbilled_usage_without_rates_does_not_warn";
        if std::env::var_os(CHILD).is_none() {
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
                .env(CHILD, "1")
                .kill_on_drop(true)
                .output()
                .await
                .expect("run isolated warning test");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        zeroclaw_log::try_install_capture_subscriber();
        assert!(zeroclaw_log::__private_test_capture_layer_active());
        let mut events = zeroclaw_log::subscribe_or_install();
        crate::agent::pricing_catalog::set_global_pricing_catalog(
            crate::agent::pricing_catalog::GlobalPricingCatalog::default(),
        );
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(CostTracker::new(Default::default(), workspace.path()).unwrap());
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(10),
            output_tokens: Some(0),
            ..Default::default()
        };
        let ctx = ToolLoopCostTrackingContext::new(tracker.clone(), Arc::new(HashMap::new()));
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                record_tool_loop_cost_usage_with_attribution(
                    "provider",
                    "unpriced-model",
                    &usage,
                    true,
                    None,
                    AttemptPricing::NotBilled,
                )
                .expect("record unbilled usage");
            })
            .await;
        let is_warning = |event: &serde_json::Value| {
            event["message"]
                .as_str()
                .is_some_and(|message| message.contains("Cost tracking: pricing is incomplete"))
        };
        assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|event| is_warning(&event)));
        let ledger = std::fs::read_to_string(workspace.path().join("state/costs.jsonl")).unwrap();
        let row: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(ledger.lines().next().unwrap()).unwrap();
        assert!(row.usage.pricing_available);
        assert_eq!((row.usage.cost_usd, row.usage.unpriced_tokens), (0.0, 0));
        let ctx = ToolLoopCostTrackingContext::new(tracker, Arc::new(HashMap::new()));
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                record_tool_loop_cost_usage_with_attribution(
                    "provider",
                    "unpriced-model",
                    &usage,
                    true,
                    None,
                    AttemptPricing::RateSheet,
                )
                .expect("record billed usage");
            })
            .await;
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| is_warning(&event)));
    }

    #[tokio::test]
    async fn ledger_distinguishes_absent_cache_read_count_from_reported_zero() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            tracker,
            Arc::new(HashMap::from([(
                "fixture".to_string(),
                pricing_with_cache("fixture-model", 2.0, 1.0, 3.0),
            )])),
        );
        TOOL_LOOP_COST_TRACKING_CONTEXT
            .scope(Some(ctx), async {
                for cached_input_tokens in [None, Some(0), Some(200)] {
                    let usage = zeroclaw_providers::traits::TokenUsage {
                        input_tokens: Some(500),
                        output_tokens: Some(30),
                        cached_input_tokens,
                        ..Default::default()
                    };
                    record_tool_loop_cost_usage("fixture", "fixture-model", &usage).unwrap();
                    record_rejected_tool_loop_cost_usage("fixture", "fixture-model", &usage)
                        .unwrap();
                }
            })
            .await;
        let stored =
            std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = stored
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 6);
        for (row, expected) in rows
            .iter()
            .zip([None, None, Some(0), Some(0), Some(200), Some(200)])
        {
            let u = &row["usage"];
            assert_eq!(
                row["cached_input_tokens_reported"].as_bool(),
                Some(expected.is_some())
            );
            match expected {
                Some(n) if n > 0 => assert_eq!(u["cached_input_tokens"].as_u64(), Some(n)),
                _ => assert!(u.get("cached_input_tokens").is_none()),
            }
            assert_eq!(u["total_tokens"], 530);
            let _: zeroclaw_config::cost::CostRecord = serde_json::from_value(row.clone()).unwrap();
        }
        assert_eq!(rows[0]["usage"]["cost_usd"], rows[2]["usage"]["cost_usd"]);
        assert!(
            rows[4]["usage"]["cost_usd"].as_f64().unwrap()
                < rows[0]["usage"]["cost_usd"].as_f64().unwrap()
        );
    }

    #[test]
    fn record_tool_loop_cost_usage_preserves_provider_optional_carriers() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "deepseek".to_string(),
                pricing_with_cache("deepseek-chat", 0.27, 0.027, 1.10),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(5_000),
            output_tokens: Some(200),
            cached_input_tokens: Some(4_000),
            cache_creation_input_tokens: Some(1_000),
            reasoning_tokens: Some(0),
            provider_total_tokens: Some(5_350),
            provider_cost_usd: Some(0.0123),
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (total_tokens, cost_usd) = runtime
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                record_tool_loop_cost_usage("deepseek", "deepseek-chat", &usage)
            }))
            .expect("cost usage");

        let expected = (1_000.0 * 0.27 / 1_000_000.0)
            + (4_000.0 * 0.027 / 1_000_000.0)
            + (200.0 * 1.10 / 1_000_000.0);
        assert_eq!(total_tokens, 5_200);
        assert!((cost_usd - expected).abs() < 1e-12);

        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert_eq!(record.usage.total_tokens, 5_200);
        assert!((record.usage.cost_usd - expected).abs() < 1e-12);
        assert_eq!(record.usage.reasoning_tokens, Some(0));
        assert_eq!(record.usage.provider_total_tokens, Some(5_350));
        assert_eq!(record.usage.provider_cost_usd, Some(0.0123));

        // Older ledger rows without the new optional fields remain readable.
        let legacy = r#"{"id":"legacy","usage":{"model":"deepseek-chat","input_tokens":10,"output_tokens":2,"total_tokens":12,"cost_usd":0.0,"timestamp":"2024-01-01T00:00:00Z"},"session_id":"s"}"#;
        let legacy_record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(legacy).unwrap();
        assert_eq!(legacy_record.usage.reasoning_tokens, None);
        assert_eq!(legacy_record.usage.provider_total_tokens, None);
        assert_eq!(legacy_record.usage.provider_cost_usd, None);
    }

    #[test]
    fn record_tool_loop_cost_usage_attributes_records_to_the_chat_session() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "deepseek".to_string(),
                pricing_with_cache("deepseek-chat", 0.27, 0.027, 1.10),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(5_000),
            output_tokens: Some(200),
            cached_input_tokens: Some(4_000),
            cache_creation_input_tokens: None,
            ..Default::default()
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        for (storage_key, caller_id) in [
            ("chat-session-a", None),
            ("chat-session-b", None),
            ("rpc_chat-session-a", Some("chat-session-a")),
            ("rpc_rpc_alpha", Some("rpc_alpha")),
        ] {
            let ctx = ctx.clone();
            let usage = usage.clone();
            runtime.block_on(zeroclaw_api::TOOL_LOOP_SESSION_ID.scope(
                caller_id.map(str::to_owned),
                zeroclaw_api::TOOL_LOOP_SESSION_KEY.scope(
                    Some(storage_key.to_owned()),
                    TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                        record_tool_loop_cost_usage("deepseek", "deepseek-chat", &usage)
                            .expect("cost usage")
                    }),
                ),
            ));
        }

        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let mut conversation_ids = Vec::new();
        for line in stored.lines() {
            let record: zeroclaw_config::cost::types::CostRecord =
                serde_json::from_str(line).unwrap();
            assert_eq!(record.session_id, tracker.session_id());
            conversation_ids.push(record.conversation_id.expect("conversation id"));
        }
        conversation_ids.sort();
        assert_eq!(
            conversation_ids,
            vec![
                "chat-session-a".to_string(),
                "chat-session-a".to_string(),
                "chat-session-b".to_string(),
                "rpc_alpha".to_string(),
            ],
            "conversation attribution must preserve public IDs across storage namespacing"
        );
    }

    #[test]
    fn record_tool_loop_cost_usage_bills_cache_writes_at_the_write_rate() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "deepseek".to_string(),
                pricing_with_cache_write("deepseek-chat", 0.27, 0.027, 0.54, 1.10),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(5_000),
            output_tokens: Some(200),
            cached_input_tokens: Some(4_000),
            cache_creation_input_tokens: Some(1_000),
            ..Default::default()
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (total_tokens, cost_usd) = runtime
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                record_tool_loop_cost_usage("deepseek", "deepseek-chat", &usage)
            }))
            .expect("cost usage");

        // 0 uncached @ input rate + 1_000 cache writes @ the write premium
        // + 4_000 cached reads + 200 output.
        let expected = (1_000.0 * 0.54 / 1_000_000.0)
            + (4_000.0 * 0.027 / 1_000_000.0)
            + (200.0 * 1.10 / 1_000_000.0);
        assert_eq!(total_tokens, 5_200);
        assert!((cost_usd - expected).abs() < 1e-12);

        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert_eq!(record.usage.cache_creation_input_tokens, 1_000);
    }

    #[test]
    fn compute_cost_usd_matches_settlement_for_cache_writes() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "deepseek".to_string(),
                pricing_with_cache_write("deepseek-chat", 0.27, 0.027, 0.54, 1.10),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(5_000),
            output_tokens: Some(200),
            cached_input_tokens: Some(4_000),
            cache_creation_input_tokens: Some(1_000),
            ..Default::default()
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let projected = runtime
            .block_on(
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx.clone()), async {
                    compute_cost_usd("deepseek", "deepseek-chat", &usage)
                }),
            )
            .expect("projected cost");
        let (_, settled_cost) = runtime
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                record_tool_loop_cost_usage("deepseek", "deepseek-chat", &usage)
            }))
            .expect("settled cost");

        // The rejected-attempt projection must price the write band exactly
        // like the settlement path: 1_000 writes at the write premium.
        let expected = (1_000.0 * 0.54 / 1_000_000.0)
            + (4_000.0 * 0.027 / 1_000_000.0)
            + (200.0 * 1.10 / 1_000_000.0);
        assert!(
            (projected - expected).abs() < 1e-12,
            "projection must match the settlement arithmetic"
        );
        assert!(
            (settled_cost - expected).abs() < 1e-12,
            "settlement must match the hand-computed cost"
        );
        assert!(
            (projected - settled_cost).abs() < 1e-12,
            "projection and settlement must agree on the same usage"
        );

        // The historical bug priced the 1_000 cache writes at the plain
        // input rate; the projection must never reproduce that number.
        let wrongly_at_input_rate = (1_000.0 * 0.27 / 1_000_000.0)
            + (4_000.0 * 0.027 / 1_000_000.0)
            + (200.0 * 1.10 / 1_000_000.0);
        assert!(
            (projected - wrongly_at_input_rate).abs() > 1e-12,
            "projection must not price cache writes at the input rate"
        );
    }

    #[test]
    fn record_usage_merges_write_only_exact_rates_with_suffix_fallback() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let pricing = HashMap::from([
            ("vendor/write-only-model.cache_write".to_string(), 12.5),
            ("write-only-model.input".to_string(), 10.0),
            ("write-only-model.cached_input".to_string(), 1.0),
            ("write-only-model.output".to_string(), 15.0),
        ]);
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([("configured".to_string(), pricing)])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(1_200),
            output_tokens: Some(500),
            cached_input_tokens: Some(200),
            cache_creation_input_tokens: Some(300),
            ..Default::default()
        };

        let (_, cost_usd) = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                record_tool_loop_cost_usage("configured", "vendor/write-only-model", &usage)
            }))
            .expect("write-only exact match should remain billable");

        let expected = (700.0 * 10.0 + 300.0 * 12.5 + 200.0 * 1.0 + 500.0 * 15.0) / 1e6;
        assert!((cost_usd - expected).abs() < 1e-12);
        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert!(record.usage.pricing_available);
        assert_eq!(record.usage.unpriced_tokens, 0);
    }

    #[test]
    fn record_usage_fills_missing_write_rate_from_live_pricing() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let configured = HashMap::from([
            ("live-write-model.input".to_string(), 10.0),
            ("live-write-model.cached_input".to_string(), 1.0),
            ("live-write-model.output".to_string(), 15.0),
        ]);
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([("configured".to_string(), configured)])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(1_200),
            output_tokens: Some(500),
            cached_input_tokens: Some(200),
            cache_creation_input_tokens: Some(300),
            ..Default::default()
        };
        let live = ModelRates {
            cache_write_per_mtok: Some(12.5),
            ..ModelRates::default()
        };

        let (_, cost_usd) = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                record_tool_loop_cost_usage_inner_with_live(
                    "configured",
                    "live-write-model",
                    &usage,
                    true,
                    Some(live),
                )
            }))
            .expect("live write pricing should complete the configured rates");

        let expected = (700.0 * 10.0 + 300.0 * 12.5 + 200.0 * 1.0 + 500.0 * 15.0) / 1e6;
        assert!((cost_usd - expected).abs() < 1e-12);
        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert!(record.usage.pricing_available);
        assert_eq!(record.usage.unpriced_tokens, 0);
    }

    #[test]
    fn record_tool_loop_cost_usage_persists_pricing_provenance() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "configured-free".to_string(),
                pricing_with_cache("free-model", 0.0, 0.0, 0.0),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(50),
            cached_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            ..Default::default()
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx.clone()), async {
                    record_tool_loop_cost_usage("configured-free", "free-model", &usage)
                })
                .await
                .expect("configured-free usage");
            TOOL_LOOP_COST_TRACKING_CONTEXT
                .scope(Some(ctx), async {
                    record_tool_loop_cost_usage(
                        "missing-provider",
                        "missing-provenance-model",
                        &usage,
                    )
                })
                .await
                .expect("unpriced usage");
        });

        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let records: Vec<zeroclaw_config::cost::types::CostRecord> = stored
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert!(records[0].usage.pricing_available);
        assert_eq!(records[0].usage.cost_usd, 0.0);
        assert!(!records[1].usage.pricing_available);
        assert_eq!(records[1].usage.total_tokens, 150);
        assert_eq!(records[1].usage.unpriced_tokens, 150);
    }

    #[test]
    fn record_tool_loop_cost_usage_persists_partial_and_invalid_exposure() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let mut config = Config::default();
        config.providers.models.deepseek.insert(
            "invalid".to_string(),
            DeepseekModelProviderConfig {
                base: ModelProviderConfig {
                    model: Some("invalid-model".into()),
                    ..Default::default()
                },
            },
        );
        config.cost.rates.providers.models.deepseek.insert(
            "invalid-model".to_string(),
            zeroclaw_config::schema::ModelCostRates {
                input_per_mtok: Some(-1.0),
                output_per_mtok: Some(f64::INFINITY),
                cached_input_per_mtok: None,
                cache_write_per_mtok: None,
            },
        );
        let mut pricing = build_model_provider_pricing(&config);
        pricing.insert(
            "partial".to_string(),
            HashMap::from([("partial-model.input".to_string(), 2.0)]),
        );
        let ctx = ToolLoopCostTrackingContext::new(Arc::clone(&tracker), Arc::new(pricing));
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            cached_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            ..Default::default()
        };

        tokio::runtime::Runtime::new().unwrap().block_on(async {
            for (provider, model) in [
                ("partial", "partial-model"),
                ("deepseek.invalid", "invalid-model"),
            ] {
                TOOL_LOOP_COST_TRACKING_CONTEXT
                    .scope(Some(ctx.clone()), async {
                        record_tool_loop_cost_usage(provider, model, &usage)
                    })
                    .await
                    .expect("usage should be recorded");
            }
        });

        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("costs.jsonl should be written");
        let records: Vec<zeroclaw_config::cost::types::CostRecord> = stored
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records[0].usage.unpriced_tokens, 20);
        assert!(!records[0].usage.pricing_available);
        assert_eq!(records[1].usage.unpriced_tokens, 120);
        assert!(!records[1].usage.pricing_available);

        let summary = tracker.get_summary().unwrap();
        assert_eq!(summary.by_model["partial-model"].unpriced_tokens, 20);
        assert_eq!(summary.by_model["invalid-model"].unpriced_tokens, 120);
    }

    #[test]
    fn extreme_finite_rate_is_recorded_as_unpriced_instead_of_overflowing() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "extreme".to_string(),
                pricing_with_cache("overflow-model", f64::MAX, 0.0, 0.0),
            )])),
        );
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(10_000_000),
            output_tokens: Some(0),
            cached_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            ..Default::default()
        };

        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                record_tool_loop_cost_usage("extreme", "overflow-model", &usage)
            }))
            .expect("extreme-rate usage must remain observable");
        assert_eq!(result, (10_000_000, 0.0));

        let stored = std::fs::read_to_string(workspace.path().join("state").join("costs.jsonl"))
            .expect("the safety record must not be dropped");
        let record: zeroclaw_config::cost::types::CostRecord =
            serde_json::from_str(stored.lines().next().expect("one record")).unwrap();
        assert!(record.usage.cost_usd.is_finite());
        assert!(!record.usage.pricing_available);
        assert_eq!(record.usage.unpriced_tokens, 10_000_000);

        let summary = tracker.get_summary().unwrap();
        assert_eq!(
            summary.by_model["overflow-model"].unpriced_tokens,
            10_000_000
        );
    }

    #[test]
    fn record_tool_loop_cost_usage_keeps_turn_usage_when_persistence_fails() {
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig::default(),
                workspace.path(),
            )
            .unwrap(),
        );
        std::fs::create_dir_all(workspace.path().join("state").join("costs.jsonl"))
            .expect("make costs.jsonl path unwritable as a directory");
        let ctx = ToolLoopCostTrackingContext::new(
            Arc::clone(&tracker),
            Arc::new(HashMap::from([(
                "deepseek".to_string(),
                pricing_with_cache("deepseek-chat", 0.27, 0.027, 1.10),
            )])),
        );
        let turn_usage = Arc::new(Mutex::new(TurnUsage::default()));
        let usage = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(5_000),
            output_tokens: Some(200),
            cached_input_tokens: Some(4_000),
            cache_creation_input_tokens: Some(1_000),
            ..Default::default()
        };

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (total_tokens, cost_usd) = runtime
            .block_on(TOOL_LOOP_TURN_USAGE.scope(
                Some(Arc::clone(&turn_usage)),
                TOOL_LOOP_COST_TRACKING_CONTEXT.scope(Some(ctx), async {
                    record_tool_loop_cost_usage("deepseek", "deepseek-chat", &usage)
                }),
            ))
            .expect("cost usage");

        let expected = (1_000.0 * 0.27 / 1_000_000.0)
            + (4_000.0 * 0.027 / 1_000_000.0)
            + (200.0 * 1.10 / 1_000_000.0);
        assert_eq!(total_tokens, 5_200);
        assert!((cost_usd - expected).abs() < 1e-12);

        let recorded = *turn_usage.lock();
        assert_eq!(recorded.input_tokens, 5_000);
        assert_eq!(recorded.output_tokens, 200);
        assert!((recorded.cost_usd - expected).abs() < 1e-12);
    }

    #[test]
    fn rejected_usage_accumulates_cost_without_replacing_context_window_fill() {
        let turn_usage = Arc::new(Mutex::new(TurnUsage::default()));
        let rejected = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(80),
            output_tokens: Some(5),
            cached_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            ..Default::default()
        };
        let accepted = zeroclaw_providers::traits::TokenUsage {
            input_tokens: Some(80),
            output_tokens: Some(7),
            cached_input_tokens: Some(0),
            cache_creation_input_tokens: None,
            ..Default::default()
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(TOOL_LOOP_TURN_USAGE.scope(
            Some(Arc::clone(&turn_usage)),
            TOOL_LOOP_COST_TRACKING_CONTEXT.scope(
                Some(ToolLoopCostTrackingContext::usage_only()),
                async {
                    assert!(
                        record_rejected_tool_loop_cost_usage("test", "test", &rejected).is_some()
                    );
                    assert!(record_tool_loop_cost_usage("test", "test", &accepted).is_some());
                },
            ),
        ));

        let usage = *turn_usage.lock();
        assert_eq!(usage.input_tokens, 160, "both attempts remain billed");
        assert_eq!(usage.output_tokens, 12, "both attempts remain billed");
        assert_eq!(
            usage.last_input_tokens, 80,
            "only the accepted attempt controls context-window fill"
        );
    }

    #[test]
    fn tool_loop_cost_tracking_context_from_tracker_stamps_given_alias() {
        // `tool_loop_cost_tracking_context_for_agent` (the builder
        // `send_message_to_peer.rs` calls for the peer-turn cost scope)
        // delegates to this function after resolving the process-global
        // tracker. Exercise it directly with an explicit LOCAL tracker so
        // this stays flake-free (no global-tracker singleton touched) while
        // still pinning the alias-stamping contract the per-agent
        // attribution depends on.
        let workspace = tempfile::TempDir::new().unwrap();
        let tracker = Arc::new(
            CostTracker::new(
                zeroclaw_config::schema::CostConfig {
                    enabled: true,
                    track_per_agent: true,
                    ..zeroclaw_config::schema::CostConfig::default()
                },
                workspace.path(),
            )
            .unwrap(),
        );

        let ctx = tool_loop_cost_tracking_context_from_tracker(
            &Config::default(),
            "peer-recipient",
            tracker,
        );

        assert_eq!(ctx.agent_alias, Some("peer-recipient".to_string()));
    }
}

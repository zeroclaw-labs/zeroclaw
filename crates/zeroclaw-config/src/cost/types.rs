use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenUsage {
    /// Model identifier (e.g., "anthropic/claude-sonnet-4-20250514")
    pub model: String,
    /// Input/prompt tokens
    pub input_tokens: u64,
    /// Output/completion tokens
    pub output_tokens: u64,
    /// Cached input tokens (Anthropic `cache_read_input_tokens`, OpenAI
    /// `prompt_tokens_details.cached_tokens`). Subset of `input_tokens`
    /// when reported by the provider; the rate sheet's
    /// `cached_input_per_mtok` applies to these.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cached_input_tokens: u64,
    /// Cache-write tokens (Anthropic `cache_creation_input_tokens`,
    /// OpenAI-compatible `prompt_tokens_details.cache_creation_input_tokens`).
    /// Subset of the uncached input that the provider wrote into its prompt
    /// cache on this request; the rate sheet's `cache_write_per_mtok` applies
    /// to these when set, otherwise they stay priced at the plain input rate.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub cache_creation_input_tokens: u64,
    /// Total tokens (input + output, ignoring the cached subset).
    pub total_tokens: u64,
    /// Provider-reported reasoning / thinking tokens when captured from the
    /// wire. Optional so older ledger rows remain readable; never folded into
    /// `output_tokens` or re-priced here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    /// Provider-reported `total_tokens` when captured from the wire. May
    /// exceed `input_tokens + output_tokens` for hidden reasoning. Distinct
    /// from recomputed `total_tokens` above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_total_tokens: Option<u64>,
    /// Provider-reported spend in USD when captured from the wire. Distinct
    /// from rate-sheet `cost_usd`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_cost_usd: Option<f64>,
    /// Calculated cost in USD
    pub cost_usd: f64,
    /// Token-bearing dimensions that had no valid resolved price when this
    /// record was created. This is the canonical exposure count for new rows;
    /// `pricing_available` remains as a compatibility projection for older
    /// ledgers written before dimension-level provenance existed.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub unpriced_tokens: u64,
    #[serde(default = "default_true", skip_serializing_if = "is_true_bool")]
    pub pricing_available: bool,
    /// Timestamp of the request
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn default_true() -> bool {
    true
}

fn is_true_bool(v: &bool) -> bool {
    *v
}

impl TokenUsage {
    fn sanitize_price(value: f64) -> f64 {
        if value.is_finite() && value > 0.0 {
            value
        } else {
            0.0
        }
    }

    pub fn billable_input_tokens(&self) -> u64 {
        self.input_tokens.saturating_sub(self.cached_input_tokens)
    }

    pub fn new(
        model: impl Into<String>,
        input_tokens: u64,
        output_tokens: u64,
        cached_input_tokens: u64,
        input_price_per_million: f64,
        output_price_per_million: f64,
        cached_input_price_per_million: f64,
    ) -> Self {
        Self::new_with_cache(
            model,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            input_price_per_million,
            cached_input_price_per_million,
            output_price_per_million,
        )
    }

    /// Create a new token usage record with cache-aware input pricing.
    pub fn new_with_cache(
        model: impl Into<String>,
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
        input_price_per_million: f64,
        cached_input_price_per_million: f64,
        output_price_per_million: f64,
    ) -> Self {
        Self::new_with_cache_write(
            model,
            input_tokens,
            cached_input_tokens,
            0,
            output_tokens,
            input_price_per_million,
            cached_input_price_per_million,
            0.0,
            output_price_per_million,
        )
    }

    /// Create a new token usage record that also prices the cache-write
    /// band: `cache_creation_input_tokens` at `cache_write_price_per_million`.
    /// A non-positive write rate keeps the historical behavior — cache
    /// writes stay inside the plain uncached-input band at the input rate —
    /// so sheets without a write rate reproduce yesterday's totals exactly.
    pub fn new_with_cache_write(
        model: impl Into<String>,
        input_tokens: u64,
        cached_input_tokens: u64,
        cache_creation_input_tokens: u64,
        output_tokens: u64,
        input_price_per_million: f64,
        cached_input_price_per_million: f64,
        cache_write_price_per_million: f64,
        output_price_per_million: f64,
    ) -> Self {
        let model = model.into();
        let input_price_per_million = Self::sanitize_price(input_price_per_million);
        let output_price_per_million = Self::sanitize_price(output_price_per_million);
        let cached_input_price_per_million = Self::sanitize_price(cached_input_price_per_million);
        let cache_write_price_per_million = Self::sanitize_price(cache_write_price_per_million);
        let cached_input_tokens = cached_input_tokens.min(input_tokens);
        let cache_creation_input_tokens =
            cache_creation_input_tokens.min(input_tokens.saturating_sub(cached_input_tokens));
        let total_tokens = input_tokens.saturating_add(output_tokens);

        // Calculate cost: (tokens / 1M) * price_per_million for each band.
        // Cached subset uses its own rate when set, else falls back to the
        // standard input rate so providers without a cache-rate aren't
        // charged $0 for the cached portion. Cache writes split out of the
        // uncached band only when a write rate exists.
        let cached_rate = if cached_input_price_per_million > 0.0 {
            cached_input_price_per_million
        } else {
            input_price_per_million
        };
        let write_cost = if cache_write_price_per_million > 0.0 {
            (cache_creation_input_tokens as f64 / 1_000_000.0) * cache_write_price_per_million
        } else {
            0.0
        };
        let billable_uncached_input = input_tokens
            .saturating_sub(cached_input_tokens)
            .saturating_sub(if cache_write_price_per_million > 0.0 {
                cache_creation_input_tokens
            } else {
                0
            });
        let input_cost = (billable_uncached_input as f64 / 1_000_000.0) * input_price_per_million;
        let cached_cost = (cached_input_tokens as f64 / 1_000_000.0) * cached_rate;
        let output_cost = (output_tokens as f64 / 1_000_000.0) * output_price_per_million;
        let cost_usd = input_cost + cached_cost + write_cost + output_cost;

        Self {
            model,
            input_tokens,
            output_tokens,
            cached_input_tokens,
            cache_creation_input_tokens,
            total_tokens,
            reasoning_tokens: None,
            provider_total_tokens: None,
            provider_cost_usd: None,
            cost_usd,
            unpriced_tokens: 0,
            pricing_available: true,
            timestamp: chrono::Utc::now(),
        }
    }

    /// Get the total cost.
    pub fn cost(&self) -> f64 {
        self.cost_usd
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsagePeriod {
    /// Current tracker session for this daemon lifetime.
    Session,
    /// Current UTC/local-day aggregate used by daily budget checks.
    Day,
    /// Current calendar-month aggregate used by monthly budget checks.
    Month,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostRecord {
    /// Unique identifier
    pub id: String,
    /// Token usage details
    pub usage: TokenUsage,
    /// Tracker identifier: one random UUID per daemon process, grouping every
    /// record this daemon emits. This is NOT the chat session — attribute
    /// per-conversation spend through `conversation_id`.
    pub session_id: String,
    /// Chat-session identifier (the runtime session key scoped around the
    /// turn), so per-conversation spend can be separated across the sessions
    /// one daemon serves. Goal rows use the public ID bound to their admitted
    /// session. `None` for older records or turns without a chat-session scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    /// Alias of the agent that incurred this cost (HashMap key in
    /// `config.agents`). `None` for records persisted before per-agent
    /// attribution, or when `[cost].track_per_agent = false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_alias: Option<String>,
    #[serde(
        default,
        rename = "goal_task_id",
        alias = "task_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub task_id: Option<String>,
    /// Exact configured provider reference which served this event, when the
    /// caller has immutable actual-route attribution. Existing ledger rows
    /// omit it for backwards compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
}

impl CostRecord {
    fn attributed(
        session_id: impl Into<String>,
        agent_alias: Option<String>,
        task_id: Option<String>,
        provider_ref: Option<String>,
        usage: TokenUsage,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            usage,
            session_id: session_id.into(),
            conversation_id: None,
            agent_alias,
            task_id,
            provider_ref,
        }
    }

    /// Create a new cost record without agent attribution.
    pub fn new(session_id: impl Into<String>, usage: TokenUsage) -> Self {
        Self::attributed(session_id, None, None, None, usage)
    }

    /// Create a new cost record attributed to an agent.
    pub fn with_agent(
        session_id: impl Into<String>,
        agent_alias: Option<String>,
        usage: TokenUsage,
    ) -> Self {
        Self::attributed(session_id, agent_alias, None, None, usage)
    }

    /// Create a new cost record attributed to an agent and/or durable task.
    pub fn with_attribution(
        session_id: impl Into<String>,
        agent_alias: Option<String>,
        task_id: Option<String>,
        usage: TokenUsage,
    ) -> Self {
        Self::attributed(session_id, agent_alias, task_id, None, usage)
    }

    /// Create a durable-task record with the actual served provider route.
    pub fn with_attribution_and_provider(
        session_id: impl Into<String>,
        agent_alias: Option<String>,
        task_id: Option<String>,
        provider_ref: Option<String>,
        usage: TokenUsage,
    ) -> Self {
        Self::attributed(session_id, agent_alias, task_id, provider_ref, usage)
    }

    /// Attach the chat-session identifier this spend belongs to. The ledger
    /// is append-only JSONL, so the field is additive and older rows read
    /// back as `None`.
    pub fn with_conversation_id(mut self, conversation_id: Option<String>) -> Self {
        self.conversation_id = conversation_id;
        self
    }
}

#[derive(Debug, Clone)]
pub enum BudgetCheck {
    /// Within budget; request can proceed.
    Allowed,
    /// Warning threshold exceeded, but request can proceed.
    Warning {
        /// Current spend in the affected aggregation period before the
        /// estimated request cost is committed.
        current_usd: f64,
        /// Configured limit for the affected aggregation period.
        limit_usd: f64,
        /// Aggregation period that crossed the warning threshold.
        period: UsagePeriod,
    },
    /// Budget exceeded; request should be blocked before provider dispatch.
    Exceeded {
        /// Current spend in the affected aggregation period before the
        /// estimated request cost is committed.
        current_usd: f64,
        /// Configured limit for the affected aggregation period.
        limit_usd: f64,
        /// Aggregation period whose limit would be exceeded.
        period: UsagePeriod,
        /// Agent alias whose own daily spend tripped a per-agent ceiling.
        /// `None` for the shared (process-wide) limits; consumers use it to
        /// name the tripped ceiling in user-facing refusals.
        agent_alias: Option<String>,
    },
}

/// Cost summary for reporting.
///
/// Token counts in summaries and their breakdowns saturate independently at
/// [`u64::MAX`]. The ledger retains the usage of each individual attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CostSummary {
    /// Total cost for the session
    pub session_cost_usd: f64,
    /// Total cost for the day
    pub daily_cost_usd: f64,
    /// Total cost for the month
    pub monthly_cost_usd: f64,
    /// Total tokens used
    pub total_tokens: u64,
    /// Number of requests
    pub request_count: usize,
    /// Ledger lines the summary scan could not read as complete cost
    /// records. This is a ledger-wide integrity count, not a count scoped
    /// to the summary's window, agent, or task: a torn line has no
    /// readable timestamp, so it can't be attributed to a scope. Non-zero
    /// means the ledger is damaged and the totals above may exclude
    /// whatever those lines held; the raw lines stay in the ledger.
    #[serde(default)]
    pub rejected_records: usize,
    /// Breakdown by model
    pub by_model: std::collections::HashMap<String, ModelStats>,
    /// Breakdown by agent alias. Empty when `[cost].track_per_agent =
    /// false` or when no records carry an agent_alias.
    #[serde(default)]
    pub by_agent: std::collections::HashMap<String, AgentCostStats>,
}

/// Statistics for a specific agent alias.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCostStats {
    /// Agent alias (HashMap key in `config.agents`).
    pub agent_alias: String,
    /// Total cost attributed to this agent for the period.
    pub cost_usd: f64,
    /// Total tokens attributed to this agent for the period (input + output).
    pub total_tokens: u64,
    /// Input tokens (uncached + cached). Matches each record's
    /// `input_tokens` field.
    #[serde(default)]
    pub input_tokens: u64,
    /// Output tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// Cached input tokens (subset of `input_tokens` served from the
    /// provider's prompt cache).
    #[serde(default)]
    pub cached_input_tokens: u64,
    /// Number of LLM responses attributed to this agent for the period.
    pub request_count: usize,
}

/// Ledger totals for one chat conversation, over the ledger's whole history
/// (no day or month window).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConversationCostStats {
    pub cost_usd: f64,
    /// Input tokens (uncached + cached).
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Subset of `input_tokens` served from the provider's prompt cache.
    pub cached_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub total_tokens: u64,
    /// Tokens without a price; `cost_usd` excludes them.
    pub unpriced_tokens: u64,
    /// Number of LLM responses.
    pub request_count: usize,
    pub by_model: std::collections::HashMap<String, ModelStats>,
}

/// Paid spend attributed to one model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpend {
    pub model: String,
    pub cost_usd: f64,
}

/// Paid spend per model for the current UTC day and month, costliest first.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PeriodModelCosts {
    pub daily: Vec<ModelSpend>,
    pub monthly: Vec<ModelSpend>,
}

/// Statistics for a specific model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStats {
    /// Model name (upstream resource id from usage telemetry).
    pub model: String,
    /// Total cost for this model.
    pub cost_usd: f64,
    /// Total input tokens for this model
    #[serde(default)]
    pub input_tokens: u64,
    /// Total cached input tokens for this model
    #[serde(default)]
    pub cached_input_tokens: u64,
    /// Total output tokens for this model
    #[serde(default)]
    pub output_tokens: u64,
    /// Total tokens for this model
    pub total_tokens: u64,
    /// Tokens from records that explicitly report unavailable pricing.
    ///
    /// Legacy ledger rows omit `pricing_available` and deserialize as priced,
    /// so they do not contribute to this total.
    #[serde(default)]
    pub unpriced_tokens: u64,
    /// Number of LLM responses for this model.
    pub request_count: usize,
}

impl Default for CostSummary {
    fn default() -> Self {
        Self {
            session_cost_usd: 0.0,
            daily_cost_usd: 0.0,
            monthly_cost_usd: 0.0,
            total_tokens: 0,
            request_count: 0,
            rejected_records: 0,
            by_model: std::collections::HashMap::new(),
            by_agent: std::collections::HashMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_usage_calculation() {
        let usage = TokenUsage::new("test/model", 1000, 500, 0, 3.0, 15.0, 0.0);

        // Expected: (1000/1M)*3 + (500/1M)*15 = 0.003 + 0.0075 = 0.0105
        assert!((usage.cost_usd - 0.0105).abs() < 0.0001);
        assert_eq!(usage.input_tokens, 1000);
        assert_eq!(usage.cached_input_tokens, 0);
        assert_eq!(usage.billable_input_tokens(), 1000);
        assert_eq!(usage.output_tokens, 500);
        assert_eq!(usage.total_tokens, 1500);
    }

    #[test]
    fn token_usage_cached_input_billed_at_cached_rate() {
        // 200 cached input @ 0.5/Mtok + 800 uncached input @ 3/Mtok + 500 output @ 15/Mtok
        // = (200/1e6)*0.5 + (800/1e6)*3 + (500/1e6)*15
        // = 0.0001 + 0.0024 + 0.0075 = 0.01
        let usage = TokenUsage::new("test/model", 1000, 500, 200, 3.0, 15.0, 0.5);
        assert!((usage.cost_usd - 0.01).abs() < 1e-6, "{}", usage.cost_usd);
        assert_eq!(usage.cached_input_tokens, 200);
    }

    #[test]
    fn token_usage_zero_cached_rate_falls_back_to_input_rate() {
        // Cached rate 0 means "no discount" — bill cached subset at the
        // standard input rate so providers without a published cache rate
        // still produce a sane total.
        let with_cache = TokenUsage::new("test/model", 1000, 500, 200, 3.0, 15.0, 0.0);
        let without_cache = TokenUsage::new("test/model", 1000, 500, 0, 3.0, 15.0, 0.0);
        assert!((with_cache.cost_usd - without_cache.cost_usd).abs() < 1e-9);
    }

    #[test]
    fn token_usage_cache_aware_calculation() {
        let usage = TokenUsage::new_with_cache("test/model", 1_000, 800, 500, 3.0, 0.3, 15.0);

        // Expected: uncached=(200/1M)*3 + cached=(800/1M)*0.3 + output=(500/1M)*15
        let expected = 0.0006 + 0.00024 + 0.0075;
        assert!((usage.cost_usd - expected).abs() < 0.0001);
        assert_eq!(usage.cached_input_tokens, 800);
        assert_eq!(usage.billable_input_tokens(), 200);
        assert_eq!(usage.total_tokens, 1500);
    }

    #[test]
    fn token_usage_zero_tokens() {
        let usage = TokenUsage::new("test/model", 0, 0, 0, 3.0, 15.0, 0.0);
        assert!(usage.cost_usd.abs() < f64::EPSILON);
        assert_eq!(usage.total_tokens, 0);
    }

    #[test]
    fn token_usage_negative_or_non_finite_prices_are_clamped() {
        let usage = TokenUsage::new("test/model", 1000, 1000, 0, -3.0, f64::NAN, f64::INFINITY);
        assert!(usage.cost_usd.abs() < f64::EPSILON);
        assert_eq!(usage.total_tokens, 2000);
    }

    #[test]
    fn cost_record_creation() {
        let usage = TokenUsage::new("test/model", 100, 50, 0, 1.0, 2.0, 0.0);
        let record = CostRecord::new("session-123", usage);

        assert_eq!(record.session_id, "session-123");
        assert!(record.task_id.is_none());
        assert!(!record.id.is_empty());
        assert_eq!(record.usage.model, "test/model");
    }

    #[test]
    fn cost_record_task_attribution_roundtrips_existing_field() {
        let usage = TokenUsage::new("test/model", 100, 50, 0, 1.0, 2.0, 0.0);
        let record = CostRecord::with_attribution(
            "session-123",
            Some("agent-a".into()),
            Some("goal-123".into()),
            usage,
        );
        let json = serde_json::to_string(&record).unwrap();
        assert!(
            json.contains("goal_task_id"),
            "serialized key stays compatible with existing JSONL"
        );
        let parsed: CostRecord = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.agent_alias.as_deref(), Some("agent-a"));
        assert_eq!(parsed.task_id.as_deref(), Some("goal-123"));
    }

    #[test]
    fn cache_creation_tokens_bill_at_write_rate() {
        // 700 uncached @ 10/M + 300 cache writes @ 12.5/M + 200 cached @ 1/M
        // + 500 output @ 15/M
        let usage = TokenUsage::new_with_cache_write(
            "test/model",
            1_200,
            200,
            300,
            500,
            10.0,
            1.0,
            12.5,
            15.0,
        );
        let expected = (700.0 / 1e6) * 10.0
            + (300.0 / 1e6) * 12.5
            + (200.0 / 1e6) * 1.0
            + (500.0 / 1e6) * 15.0;
        assert!(
            (usage.cost_usd - expected).abs() < 1e-9,
            "{}",
            usage.cost_usd
        );
        assert_eq!(usage.cache_creation_input_tokens, 300);
    }

    #[test]
    fn unset_write_rate_reproduces_the_historical_totals() {
        // Without a write rate the creation band must stay inside the plain
        // uncached-input band, byte for byte as before the field existed.
        let legacy = TokenUsage::new_with_cache("test/model", 1_200, 200, 500, 10.0, 1.0, 15.0);
        let with_creation = TokenUsage::new_with_cache_write(
            "test/model",
            1_200,
            200,
            300,
            500,
            10.0,
            1.0,
            0.0,
            15.0,
        );
        assert!((legacy.cost_usd - with_creation.cost_usd).abs() < 1e-12);
        assert_eq!(with_creation.cache_creation_input_tokens, 300);
    }

    #[test]
    fn cache_creation_roundtrip_through_the_ledger_json() {
        let usage = TokenUsage::new_with_cache_write(
            "test/model",
            1_200,
            200,
            300,
            500,
            10.0,
            1.0,
            12.5,
            15.0,
        );
        let record = CostRecord::new("session-123", usage);
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("cache_creation_input_tokens"));
        let parsed: CostRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.usage.cache_creation_input_tokens, 300);
    }

    #[test]
    fn cost_record_task_attribution_accepts_generic_alias() {
        let json = r#"{
            "id": "rec-1",
            "usage": {
                "model": "test/model",
                "input_tokens": 10,
                "output_tokens": 5,
                "total_tokens": 15,
                "cost_usd": 0.001,
                "timestamp": "2026-06-30T00:00:00Z"
            },
            "session_id": "session-123",
            "agent_alias": "agent-a",
            "task_id": "task-123"
        }"#;
        let parsed: CostRecord = serde_json::from_str(json).unwrap();

        assert_eq!(parsed.task_id.as_deref(), Some("task-123"));
        assert!(parsed.usage.pricing_available);
        assert_eq!(parsed.usage.unpriced_tokens, 0);
        // Rows persisted before conversation attribution existed read as None.
        assert!(parsed.conversation_id.is_none());
    }

    #[test]
    fn cost_record_conversation_attribution_roundtrips() {
        let usage = TokenUsage::new("test/model", 100, 50, 0, 1.0, 2.0, 0.0);
        let record =
            CostRecord::new("tracker-1", usage).with_conversation_id(Some("chat-session-9".into()));
        let json = serde_json::to_string(&record).unwrap();
        assert!(json.contains("conversation_id"));
        let parsed: CostRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.session_id, "tracker-1");
        assert_eq!(parsed.conversation_id.as_deref(), Some("chat-session-9"));
    }
}

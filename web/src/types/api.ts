import type { components } from "../lib/api-generated";

export type StatusResponse = components["schemas"]["StatusResponse"];
export type OpenRouterCredits = components["schemas"]["OpenRouterCreditsResponse"];

export interface ProcessStats {
  rss_bytes: number;
  /** Total system RAM in bytes. `0` on unsupported platforms; render the
   * RAM tile as `rss / total * 100%` when this is non-zero. */
  system_ram_total_bytes: number;
  /** Average CPU% across logical cores (0..100 * num_cpus). `null` on the
   * first sample after boot (no baseline) or on unsupported platforms. */
  cpu_percent: number | null;
  num_cpus: number;
}

export interface HealthSnapshot {
  pid: number;
  updated_at: string;
  uptime_seconds: number;
  components: Record<string, ComponentHealth>;
}

export interface ComponentHealth {
  status: string;
  updated_at: string;
  last_ok: string | null;
  last_error: string | null;
  restart_count: number;
}

export type OptionDomain =
  | "channel_refs"
  | "peer_targets"
  | "peer_groups"
  | "agent_aliases"
  | "tool_names"
  | "memory_categories";

export interface ToolSpec {
  name: string;
  description: string;
  parameters: any;
  output?: any;
  param_domains?: Record<string, OptionDomain>;
}

export interface CronDeliveryConfig {
  mode: string;
  channel?: string | null;
  to?: string | null;
  best_effort?: boolean;
}

export type CronSchedule =
  | { kind: "cron"; expr: string; tz?: string | null }
  | { kind: "at"; at: string }
  | { kind: "every"; every_ms: number };

export interface CronJob {
  id: string;
  name: string | null;
  expression: string;
  command: string;
  prompt: string | null;
  job_type: string;
  schedule: CronSchedule;
  enabled: boolean;
  delivery: CronDeliveryConfig;
  delete_after_run: boolean;
  uses_memory: boolean;
  session_target: string | null;
  model: string | null;
  allowed_tools: string[] | null;
  source: string | null;
  agent_alias: string;
  created_at: string;
  next_run: string;
  last_run: string | null;
  last_status: string | null;
  last_output: string | null;
}

export interface CronRun {
  id: number;
  job_id: string;
  started_at: string;
  finished_at: string;
  status: string;
  output: string | null;
  duration_ms: number | null;
}

export interface Integration {
  name: string;
  description: string;
  /** Stable enum-variant key (e.g. `"ToolsAutomation"`); use for grouping and
   *  filtering, not display. */
  category: string;
  /** Human-readable display label derived by the API from the category enum. */
  category_label: string;
  status: "Available" | "Active";
  /** Canonical ChannelsConfig map key (or model-provider family key) for
   *  entries backed by a schema config slot. It can differ from a runtime
   *  channel kind when multiple backends share one config map. Route config
   *  deep links on this, never on a slug of `name`; `null` when the entry has
   *  no config section. */
  key: string | null;
}

export interface DiagResult {
  severity: "ok" | "warn" | "error";
  category: string;
  message: string;
}

export interface MemoryEntry {
  id: string;
  key: string;
  content: string;
  category: string;
  timestamp: string;
  session_id: string | null;
  score: number | null;
  /** Alias of the agent this entry was captured for (HashMap key in
   * `config.agents`). Populated by SQL-backed memory stores when the
   * agent is known at write time; `null` for older entries or backends
   * without per-agent attribution. */
  agent_alias: string | null;
}

/** The spending limits `GET /api/cost` reports as `budget`: the config the
 * budget check reads. A limit is `null` when there is none to draw a bar
 * against. */
export interface CostBudget {
  tracking: boolean;
  daily_limit_usd: number | null;
  monthly_limit_usd: number | null;
  warn_at_percent: number;
}

export interface CostSummary {
  session_cost_usd: number;
  daily_cost_usd: number;
  monthly_cost_usd: number;
  total_tokens: number;
  request_count: number;
  /** Ledger lines the gateway could not read; non-zero means totals may be low. */
  rejected_records?: number;
  by_model: Record<string, ModelStats>;
  /** Per-agent rollup. Empty when `[cost].track_per_agent = false` or
   * when no records carry an agent_alias. */
  by_agent: Record<string, AgentCostStats>;
}

export interface ModelStats {
  model: string;
  cost_usd: number;
  total_tokens: number;
  input_tokens: number;
  output_tokens: number;
  cached_input_tokens: number;
  unpriced_tokens?: number;
  request_count: number;
}

export interface ModelSpend {
  model: string;
  cost_usd: number;
}

/** `period_models` on `GET /api/cost`: paid spend per model for the current UTC
 * day and month, across all activity. Absent from the `?agent=` view. */
export interface PeriodModelCosts {
  daily: ModelSpend[];
  monthly: ModelSpend[];
}

/** `conversation` on `GET /api/cost?conversation=<session_id>`: that chat's
 * ledger totals, over all time. */
export interface ConversationCostStats {
  cost_usd: number;
  /** Input tokens for requests with a cache-read counter, including a reported zero. */
  cache_reported_input_tokens?: number;
  reasoning_tokens?: number;
  reasoning_request_count?: number;
  input_tokens: number;
  output_tokens: number;
  cached_input_tokens: number;
  cache_creation_input_tokens: number;
  total_tokens: number;
  unpriced_tokens: number;
  request_count: number;
  by_model: Record<string, ModelStats>;
}

export interface AgentCostStats {
  agent_alias: string;
  cost_usd: number;
  total_tokens: number;
  input_tokens: number;
  output_tokens: number;
  cached_input_tokens: number;
  request_count: number;
}

export interface CliTool {
  name: string;
  path: string;
  version: string | null;
  category: string;
}

export interface Session {
  /** Display form: `gw_` stripped for gateway sessions, full composite for
   * channel-driven sessions. */
  session_id: string;
  /** Full DB key. Use this when calling DELETE / messages / abort
   * endpoints — `session_id` is for display only. */
  session_key: string;
  created_at: string;
  last_activity: string;
  message_count: number;
  /** Name set by renaming. Always shown in preference to `title`. */
  name?: string;
  /** Topic title the gateway generated for an unnamed conversation. Absent
   * until one is stored, and while `[gateway] session_titles` is off. */
  title?: string;
  /** Alias of the agent that owned this session. `null` for legacy rows
   * with no attribution at all (channel_id null too). */
  agent_alias: string | null;
  /** Owning channel as `<type>.<alias>` for channel-driven sessions
   * (Discord, Matrix, …). `null` for gateway WebSocket sessions. */
  channel_id: string | null;
}

export type ChannelReadinessState = 'ready' | 'missing' | 'unknown';

export interface ChannelReadiness {
  enabled: ChannelReadinessState;
  bound_to_agent: ChannelReadinessState;
  authenticated: ChannelReadinessState;
  listening: ChannelReadinessState;
  requirements: string[];
  notes: string[];
}

export interface ChannelDetail {
  /** Composite `<type>.<alias>` identifier. */
  name: string;
  /** Channel type as the schema emits it (kebab; e.g. `"discord"`). */
  type: string;
  /** Per-alias HashMap key (e.g. `"loneliness"`). */
  alias: string;
  /** Agent whose `channels` list contains `<type>.<alias>`, or `null`
   * when the block is orphaned. */
  owning_agent: string | null;
  enabled: boolean;
  /** `false` when this build was compiled without the channel type. */
  compiled: boolean;
  /** For a compiled, enabled, bound channel, `unknown` when authentication or
   * listening readiness is unknown and neither is missing; `not_compiled` when
   * `compiled` is false. */
  status: "active" | "inactive" | "error" | "unknown" | "not_compiled";
  message_count: number;
  last_message_at: string | null;
  /** `unavailable` when `compiled` is false. */
  health: "healthy" | "degraded" | "down" | "unavailable";
  /** Per-alias readiness breakdown (present when the gateway computes it). */
  readiness?: ChannelReadiness;
}

export interface SSEEvent {
  type: string;
  timestamp?: string;
  [key: string]: any;
}

/** A choice for a single admitted prompt. Omitted on older transports. */
export type ChatModelSelection =
  | { scope: "agent" }
  | { scope: "conversation"; provider: string };

export interface WsMessage {
  type:
    | "message"
    | "session_message"
    | "session_busy"
    | "turn_reset"
    | "chunk"
    | "chunk_reset"
    | "thinking"
    | "tool_call"
    | "tool_result"
    | "done"
    | "error"
    | "session_start"
    | "connected"
    | "cron_result"
    | "approval_request"
    | "history_trimmed"
    | "safeguard_fallback"
    | "session_title"
    | "model_selected"
    | "codex_usage_status"
    | "aborted";
  content?: string;
  full_response?: string;
  /** Refresh saved history after a persisted ACP replay or a failed reattached turn. */
  replayed_completion?: boolean;
  name?: string;
  args?: any;
  output?: string;
  id?: string;
  message?: string;
  code?: string;
  session_id?: string;
  resumed?: boolean;
  message_count?: number;
  timestamp?: string;
  job_id?: string;
  success?: boolean;
  // History-trim token accounting (server → client). Absent on message-limit
  // trims and on older daemons; clients fall back to the count-only notice.
  token_budget?: number;
  tokens_before?: number;
  tokens_after?: number;
  tokens_before_source?: string;
  tokens_after_source?: string;
  // The retained request cannot fit the configured budget (protected newest
  // turn plus schemas) even after trimming. History MAY have been trimmed on
  // the way to that floor, so this flag — not `dropped_messages === 0` — is
  // the authoritative "unsatisfiable" signal. Absent for ordinary trims and
  // older daemons.
  unsatisfiable_floor?: boolean;
  // Supervised-mode tool approval (server → client).
  request_id?: string;
  tool?: string;
  arguments_summary?: string;
  timeout_secs?: number;
  approval_options?: ApprovalOption[];
  /** Daemon-owned permission to offer the persistent approval action. */
  allow_always?: boolean;
  dropped_messages?: number;
  dropped_turns?: number;
  kept_turns?: number;
  reason?: string;
  // Safety-safeguard fallback notice (server → client), present only on
  // "safeguard_fallback" frames. Display-only: the gateway sends just the
  // model names and which layer switched (`server`/`client`) — never the
  // classifier category or refusal explanation.
  requested_model?: string;
  served_model?: string;
  fallback_kind?: "server" | "client" | "client_server";
  // Context window info (present on "done" frames).
  // `max_context_tokens` is the preemptive-trim budget the bar fills toward;
  // `model_context_window` is the model's full capacity (bar denominator when present).
  max_context_tokens?: number;
  model_context_window?: number | null;
  input_tokens?: number;
  output_tokens?: number;
  // Emitted as JSON null when the accepted call reports no usage (stale
  // route protection); consumers must branch on null, not undefined.
  last_input_tokens?: number | null;
  /** Display-only retained-context estimate after a real trim; never measured usage. */
  context_input_tokens?: number;
  context_input_tokens_source?: string;
  /** Whether this operator socket's active chat route supports Codex usage checks. */
  codex_usage_available?: boolean;
  /** Primary route of an operator socket's chat; absent from older daemons. */
  active_route?: ActiveRouteMeta;
  /** Present only on sockets offering operator-scoped model selection. */
  agent_default_provider?: string;
  // Turn identity and usage (present on "done" frames; the `last_serving_*`
  // pair also on an operator's "aborted" frame). `provider` is the turn-start
  // ref; `provider_ref` and `model` name what served.
  provider?: string;
  provider_ref?: string;
  model?: string;
  last_serving_provider_ref?: string | null;
  last_serving_model?: string | null;
  tokens_used?: number | null;
  cost_usd?: number | null;
  usage_by_provider?: ProviderUsageEntry[];
}

export interface ActiveRouteMeta {
  primary_provider_ref: string | null;
  primary_model: string | null;
  prompt_routed: boolean;
}

export interface ProviderUsageEntry {
  provider_ref: string;
  model: string;
  input_tokens: number;
  output_tokens: number;
  cached_input_tokens: number;
  cost_usd: number;
}

export type ApprovalDecision = "approve" | "deny" | "always" | `choice:${string}`;

export interface ApprovalOption {
  optionId: string;
  name?: string;
  kind?: string;
}

export interface PendingApproval {
  requestId: string;
  toolName: string;
  argumentsSummary: string;
  timeoutSecs: number;
  options?: ApprovalOption[];
  /** False for required one-time session-prompt confirmations. */
  allowAlways: boolean;
  /** Wall-clock millis when the request arrived; used to compute remaining time. */
  receivedAt: number;
}

/** Row from GET /api/sessions/{id}/messages */
export interface SessionMessageRow {
  role: string;
  content: string;
  /** RFC 3339 timestamp recorded when the row was persisted. `null` for
   * backends that don't stamp per-row timestamps (JSONL / in-memory). */
  created_at: string | null;
}

export interface SessionMessagesResponse {
  session_id: string;
  messages: SessionMessageRow[];
  session_persistence: boolean;
}

/** `GET /api/sessions/{id}/state`. The gateway records `running` when a turn
 * starts and moves to `idle` (or `error`) only after it has stored that turn's
 * transcript. Answers 404 when session persistence is disabled. */
export interface SessionStateResponse {
  session_id: string;
  state: string;
  turn_id?: string;
  turn_started_at?: string;
}

export interface TuiEntry {
  tui_id: string;
  connected_at: string;
  peer_label: string;
  transport: string;
}

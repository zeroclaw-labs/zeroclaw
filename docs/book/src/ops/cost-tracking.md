# Cost tracking

ZeroClaw records every token-bearing model call to an append-only ledger,
including calls whose pricing is only partially available. It attributes spend
to the originating agent, enforces daily / monthly budgets over the priced
portion, and surfaces both spend and missing-pricing exposure to operators. The
pricing rules live in config so operators can edit them without a rebuild.

This page describes the schema, the lookup pipeline, and the operator
surfaces. The code lives in `crates/zeroclaw-config/src/cost/` and
`crates/zeroclaw-kernel/src/agent/cost.rs`.

## Config schema

Two related sections own the surface. `cost` covers budget enforcement and recording behavior. `cost.rates.*`
is the operator-managed rate sheet; every subsection's dotted path mirrors
the matching `providers.*` path with the trailing `<alias>` segment
replaced by the upstream resource being priced.

### Why the key is a resource id, not an alias

A `[providers.models.anthropic.<alias>]` entry is keyed by an operator-chosen
alias (`glados`, `production`) that follows the alias validator: lowercase
ASCII, single underscores, no hyphens. A `[cost.rates.providers.models.anthropic.<resource>]`
entry is keyed by the **upstream model id** as it appears in usage telemetry
(`claude-opus-4-7`, `gpt-4o-mini`, `whisper-1`): those id strings come from
the provider's namespace and almost always contain hyphens.

The schema marks every rate-sheet HashMap with `#[resource_key]` (in
`crates/zeroclaw-macros/src/lib.rs`). That attribute opts the field out of
`validate_alias_key` in `create_map_key` / `rename_map_key`, so the
gateway's `POST /api/config/map-key` accepts hyphenated ids. Without it,
`create_map_key` rejects every realistic model id and the rate-sheet UI
falls flat. Aliases and resource ids share the on-disk structure
(`HashMap<String, T>`) but they're different naming systems with different
validators.

### Slot lists are the single source of truth

The per-provider-type slots under `[cost.rates.providers.models.<type>]`,
`[cost.rates.providers.tts.<type>]`, and `[cost.rates.providers.transcription.<type>]`
expand from the same macros that drive the `[providers.*]` slot wrappers:

```rust
// crates/zeroclaw-config/src/providers.rs
for_each_model_provider_slot!(emit_model_cost_rates_struct);
for_each_tts_provider_slot!(emit_tts_cost_rates_struct, super::schema::TtsCostRates);
for_each_transcription_provider_slot!(emit_transcription_cost_rates_struct, super::schema::TranscriptionCostRates);
```

Adding a new model provider type is one row in `for_each_model_provider_slot!`;
the rate-sheet slot, the provider config slot, and the dashboard dropdowns
all expand from it. No hand-typed dispatch tables, no parallel string lists
on the frontend.

## Pricing at request time

The pipeline from `[cost.rates.*]` to a recorded `cost_usd` value is:

1. **Orchestrator startup builds the pricing map.** When the channels
   supervisor instantiates a runtime context for an agent it walks
   `config.cost.rates.providers.models.iter_entries()` and merges the
   rates into a `HashMap<provider_type, HashMap<key, f64>>` where `key`
   is `"<model_id>.input"`, `"<model_id>.output"`, or
   `"<model_id>.cached_input"`. The legacy per-alias
   `[providers.models.<type>.<alias>].pricing` table is merged in too;
   `[cost.rates.*]` wins on conflict because it's the forward-looking
   surface.
   (See `crates/zeroclaw-channels/src/orchestrator/mod.rs`,
   the closure under `cost_tracking: CostTracker::get_or_init_global(...).map(|tracker| ...)`.)

2. **Recording inside the agent loop.** The provider's reported attempts
   are settled in `crates/zeroclaw-kernel/src/agent/cost.rs`. Known usage
   is retained per attempt, including failed or declined attempts with
   usable measurements, and recorded through `CostTracker`.

3. **Per-dimension resolution and validation.** `resolve_rates_opt` tries the model id first, then the path-suffix
   form for `provider/model` strings (so `anthropic/claude-opus-4-7`
   degrades to `claude-opus-4-7` if the operator stored only the
   short form). It retains one `Option` per dimension so live pricing and the
   global catalog fill only gaps. A deliberate `0.0` input or output rate
   remains configured and free. A `0.0` cached-input rate is also configured,
   but it is not free: the existing cost constructor treats it as "no cache
   discount" and bills cached tokens at the standard input rate. Negative,
   non-finite, or implausibly large rates (above the shared `$1,000,000` per
   configured unit safety bound) are treated as unavailable at the recording
   boundary even if an older or permissive config-load path let them through.

   Missing input, cached-input, and output dimensions are evaluated only when
   that dimension carries tokens. The one-shot runtime warning identifies the
   incomplete dimensions. A partially priced call therefore records its known
   cost and separately records only the token subset that could not be priced.

4. **CostTracker is a process-global singleton** (`OnceLock` in
   `crates/zeroclaw-config/src/cost/tracker.rs`). Reload applies the
   latest `CostConfig` to the existing tracker, and if cost tracking
   was disabled at boot, a later reload with `cost.enabled = true`
   constructs the tracker on demand. The orchestrator's pricing map is
   also rebuilt on every daemon reload from the live config, so rate
   edits take effect on the next request after reload.

## Live pricing from gateways

Operators don't have to hand-maintain a rate for every model. A provider can
opt into pulling token prices straight from its own gateway by setting
`live_pricing = true` on that provider block (alongside its existing `api_key`
and model settings); the prices come from the gateway's own `/models` listing.

Behavior:

- **Gateway is the primary source.** The provider's existing `/models` endpoint
  (the same one onboarding uses to list models) is parsed for per-model pricing.
  Gateways that publish prices there report them as per-token decimal strings
  (OpenRouter's and Kilo's `pricing{prompt,completion,...}`), which are scaled
  to USD per 1M tokens. A gateway whose `/models` listing carries no pricing at
  all (such as opencode zen, which lists model ids only) is covered by the
  models.dev fallback below. No second copy of the endpoint URL or credentials:
  they are read from the provider's existing config.
- **models.dev fallback.** A model the gateway doesn't price (or a provider
  with no HTTP `/models` listing at all, such as a subprocess gateway like
  `kilocli`) falls back to the public [models.dev](https://models.dev)
  catalog (`api.json`), keyed by the family's models.dev name (see
  `catalog_source_for` in `crates/zeroclaw-providers/src/catalog.rs`). The
  fallback catalog is fetched fresh on each refresh cycle, so both sources
  track upstream price changes on the same hourly cadence.
- **Config always wins.** Live prices fill *only* the dimensions a model has
  no `[cost.rates]` / `pricing` entry for. A configured rate (including a
  deliberate `0.0`) is never overridden. This is a gap-filler, not a
  replacement.
- **One call per gateway, only flagged models.** Aliases sharing a gateway are
  deduped to a single `/models` fetch; from that response only each opted-in
  alias's own configured `model` is filled, not every model the gateway lists.
- **Background refresh, never blocks.** A single task refreshes a process-wide
  price snapshot hourly. The cost-recording path reads the cached snapshot
  synchronously and never makes a network call inline, so a slow gateway can't
  stall request accounting.
- **Default off.** With no provider setting `live_pricing = true` there is no
  refresher task and no network traffic; behavior is identical to a build
  without the feature. Turning the last flagged provider off at runtime
  (config reload) clears the snapshot on the next refresh cycle, so live
  prices stop filling without a restart. The snapshot lives only in
  `zeroclaw_providers::pricing` (see `crates/zeroclaw-providers/src/pricing.rs`);
  it is read by `record_tool_loop_cost_usage` and spawned once from the
  channels supervisor and the gateway startup.

Like `[cost.rates]`, a live price only affects requests made after the snapshot
is populated; there's no retroactive repricing of past records.

## Persistence

`CostTracker::record_usage_with_agent` appends one `CostRecord` per
recorded token-bearing attempt to `<workspace>/state/costs.jsonl`, one JSON
object per line. One response can report several attempts. The ledger is read
on startup so the dashboard's current-month per-agent rollup survives restarts.

When actual provider-route attribution is available, a `CostRecord` can also
carry `provider_ref`. Older rows may omit it and deserialize without it; the
field does not change the ledger's existing ownership or pricing rules.

The Goal accountant records reported usage once per attempt under the
Goal task ID. Rows also carry the admitted session's public `conversation_id`, distinct
from the daemon tracker `session_id` and the Goal task ID. Older rows may omit
it. Goal accounting writes these rows even when ordinary cost tracking is
disabled, so the conversation ID can appear in the local ledger in that case.

Goal accounting requires every non-empty ledger line to be readable. It
accepts blank lines and complete JSON records concatenated on one line, but an
unreadable fragment anywhere in the shared ledger makes Goal usage uncertain,
even when it cannot be attributed to the current Goal. The Goal fails closed
instead of admitting another model call with an unreliable budget.

Before settling a model call, Goal accounting syncs the ledger file and the
directories that name it. If a sync fails after append, the usage stays in the
running totals, the operation stays unsettled, and the Goal stops instead of
admitting another call. Durability depends on the operating system and
filesystem honoring directory syncs; Windows provides no equivalent guarantee.

Before repairing a damaged ledger, stop its writers and preserve an unchanged
copy for investigation. Restore or reconcile the missing records only from
evidence that establishes their completeness. Removing an unreadable fragment
or restoring an older, incomplete backup does not make the missing usage zero
or prove that a subsequent Goal's accounting is complete.

For attempts recorded by the agent tool loop, the top-level
`cached_input_tokens_reported` flag records whether the model adapter
supplied a cache-read count. `true` with
no `usage.cached_input_tokens` means a normalized count of zero. This
can also happen when Goal settlement discards an invalid cache split.
The row retains the token lower bound without pricing it. The flag
records presence only. `false` means no count was supplied. A missing flag
(older rows or callers that supply only normalized usage) leaves the
distinction unknown. This field
is specific to the raw ledger and does not change pricing or summary totals.

Ordinary cost reports cap each token count at the largest unsigned 64-bit
value. If a count reaches that value, the report gives a lower bound.
The ledger retains each attempt's usage and price. Spending limits still
use the recorded dollar amounts.

Each `TokenUsage` record carries two pricing-provenance fields:

- `unpriced_tokens`: the input, cached-input, or output token subset whose
  effective rate was unavailable. It is `0` for fully priced calls, including
  calls priced at a deliberately free `0.0` input or output rate and calls
  whose `0.0` cached-input rate fell back to the standard input rate.
- `pricing_available`: compatibility summary of that provenance. New records
  set it to `false` when `unpriced_tokens > 0`.

An `(unattributed)` lower-bound row stays unpriced even if a rate is configured
under that name, unless it identifies an actual model with that literal name.
Goal Mode retains such a lower bound and stops before another Goal-owned model
call when the operation's accounting is incomplete.

An attributed Anthropic server-side fallback refusal known not to be billed
retains its reported tokens with known zero cost. If its chargeability cannot
be determined, its tokens are retained as unpriced and its recorded cost is a
lower bound. An unattributed attempt remains unpriced even when provider
evidence establishes that it was not billed.

Goal Mode counts known-unbilled attempts toward token limits at zero cost.
An undetermined charge remains unpriced and prevents further execution when
the Goal has a cost limit. When a known billable attempt reports only some
usage counters, Goal Mode prices the known counts as a lower bound but still
stops because its accounting is incomplete.

Ledger rows written before these fields existed deserialize with
`pricing_available = true` and `unpriced_tokens = 0`. Zero spend on a legacy
row therefore does **not** prove that historical pricing was available; the
missing provenance cannot be reconstructed safely after the fact.

`cost_usd` is computed at record time from the rate sheet in effect
**at that moment**. Records are immutable: if the operator adds
rates after some requests have already been recorded, those existing
records keep `cost_usd = 0`. Only requests made after the rate is
configured (and the daemon reloaded so the orchestrator's pricing
map rebuilds) carry a non-zero cost.

This is the most common surprise after first enabling the rate sheet.
The fix is to wait for new requests; there's no retroactive repricing.

## Budget enforcement

`[cost.enforcement] mode` decides what happens once the spend already
recorded for the UTC day or month is past `daily_limit_usd` or
`monthly_limit_usd`. The check runs before each model call and does not
estimate the call's own cost, so the call that takes the total past a
limit still runs:

- `block`: the default; refuse the request with a `BudgetExceeded` error.
- `warn`: record the event with a warn-level log and let the request
  through.
- `route_down`: meant to substitute `route_down_model` (a cheaper
  alternative), but no model substitution exists yet. It refuses the
  request as `block` does and logs that it fell back to `block`.

`allow_override = true` lets a request bypass `block` by passing an
override token on the CLI (`zeroclaw --override`). Defaults to
`false`. `warn_at_percent` controls when the gateway surfaces a
warning banner ahead of the hard limit; defaults to 80%.

Budget comparisons use recorded `cost_usd`, so they cannot account for the
`unpriced_tokens` subset. A daily or monthly total below its cap is not a safety
assurance while the current month contains unpriced tokens. Configure the
missing rate dimensions and generate a new request before relying on cap
enforcement; existing ledger rows are never retroactively repriced.

The mode applies to the shared `daily_limit_usd` and `monthly_limit_usd`
limits. It is read together with the limits at each check, so it follows the
same reload rules. A delegated agent's per-hop ceiling
(`max_cost_per_day_cents` on its runtime profile) refuses that agent's own
model calls in every mode. It does not cover a sub-agent the delegated agent
starts with `spawn_subagent`: that sub-agent runs on the process-wide tracker,
so today only the shared limits check its calls. Under `warn`, each model call
past a shared limit logs a warn-level `cost limit exceeded` event and nothing
stops the spend. Values are case-sensitive: anything other than `warn`, `block`
or `route_down` is enforced as `block`.

**Upgrading a config first written before v0.8.0 (schema V3).** Those releases
saved every default to `config.toml`, so the file may contain `mode = "warn"`
even if you never chose it. The line had no effect while the mode was ignored,
and an exceeded limit still stopped the request. It now lets requests through
past `daily_limit_usd` and `monthly_limit_usd`. To keep the stop, delete the
line or set `mode = "block"`.

Goal parent and verifier calls check the shared daily and monthly limits
under the same `[cost.enforcement] mode` as ordinary turns. The Goal also
has its own budget. The `--unlimited` option removes only that budget.
By default, exceeding a shared limit blocks the next call. Under `warn`, the
shared limits do not stop Goal work, but the Goal budget is still checked
before every call and refuses further calls once it is reached. A clean,
fully accounted refusal by either a shared limit or the Goal budget pauses
the Goal with reason `budget_exhausted`. Resuming after the limit is raised
or resets repeats the check before dispatch.

A lower Goal budget applies before dispatch; an already-dispatched call may
finish and exceed it, with its usage settled. If a parent turn has requested
tools, its host must verify their pairing and durably checkpoint its partial
session history before that pause. Incomplete usage and an unverified tool
phase still follow their own failure policies. A host that re-enters the tool
loop during one logical turn must retain the same `ToolLoopRecovery` across
entries, so a later refusal cannot forget earlier tool work.

In Matrix, a budget refusal after tool use can pause the Goal only if
the host can match native calls to results by unique call ID. Reused IDs
and text-only tool results cannot establish those pairs. In either case
the checkpoint writes no partial history and the Goal fails.

If a failed provider attempt has an unknown usage outcome, a successful retry
does not make that attempt's usage known; the Goal cannot safely continue.
If the cumulative Goal token count exceeds the maximum unsigned 64-bit
value, the ledger retains the reported attempts and the Goal fails with
invalid accounting. This applies even to the final verifier call and to
Goals with an unlimited budget.
If a pause overlaps an operation whose usage is missing, invalid, or unknown,
the Goal fails rather than remaining paused and falsely appearing resumable.

Inside a Goal, `llm_task`, model-routing probes and SOP `llm.generate`
steps with an injected model adapter can send paid requests. Each physical
attempt needs admission and counts against both the Goal budget and the
ordinary spending limits. Adapters that cannot report Goal usage refuse
before sending a request. See [Goal execution and settlement](../architecture/background-work-lifecycle.md)
for cancellation and failure handling.

Codex web search remains unavailable inside a Goal. This restriction does
not apply to ordinary turns. Foreground single-call delegation uses an
owned Goal child that settles each attempt against the parent Goal.
External services and CLI agents may incur costs outside the Goal token
budget.
Scheduled jobs execute separately; their later spending is not automatically
charged to the originating Goal. A manual `cron_run` can execute an agent job
inline; receiving hosts must enforce the Goal recursive-child policy for it.
Parallel or background delegation, agent-peer turns, and plugin wake dispatch
are also unavailable to Goals: they run in spawned tasks without the parent
accounting scope. They may be enabled only if Goal policy permits the execution
form and its child admission and settlement are verified. External-peer
messaging is unchanged.
Parallel pipelines are likewise unavailable during Goal execution; sequential
pipelines retain their normal behavior. A live SOP step adds a prompt
that the Matrix checkpoint cannot distinguish from a user message. A
subsequent budget refusal in that turn fails the Goal instead of pausing
it. Resolve this limitation before enabling the host.

Post-turn memory consolidation runs in
a separate task outside the tool-local guard; receiving hosts must likewise
account for its model calls or prevent them during Goal execution.

Before enabling a Goal host, also resolve Bedrock prompt-cache accounting:
the current adapter does not include cache-read and cache-write counters in
its usage report, so Goal totals can undercount cached requests. The host must
not admit those requests until their usage is accounted for or safely refused.
External reranking and embedding requests can also bypass the Goal accounting
path. Their inclusion, accounting, or refusal needs a decision and verified
implementation before enabling them for Goal work.
An agentic delegate timeout can currently drop a retry during backoff and
classify its usage as unknown even if every completed attempt reported usage.
Before enabling a Goal host, preserve those reports through that timeout or
prevent the affected delegation. A host must also let the Goal engine finish
its accounting and lifecycle transition after interruption, or provide an
equivalent owner for recovery; dropping the engine can strand a Goal until
restart or cancellation.

Goal accounting records a synchronous delegated child's usage under the
Goal's agent. With `cost.track_per_agent` enabled, that usage does not count
toward the child's per-hop ceiling. Before enabling a Goal host, count that
usage toward the child's ceiling or refuse the affected delegation.

Receiving hosts must also reject recursive Goal-owned child work and durably
cancel affected nonterminal Goals when Goal permission is revoked, so that
re-enabling it cannot silently revive a revoked Goal.

The execution contracts described here do not by themselves enable a Goal
host. The low-level pause transition does not wait for the active turn. A
receiving host must defer `/goal pause` until the current parent turn settles.
`/goal pause now` and its `/stop` shortcut may fence new Goal work immediately
while already-admitted operations settle.

Before enabling a Goal host, ensure that a committed Start or
Resume cannot leave a running epoch without an executor if the command is
cancelled or its status projection fails. It must also durably fence a tool
phase until its validated history is saved. Otherwise a crash after a tool
runs but before its history is saved could leave a resumable Goal without that
history. Private
session-prompt exchanges must be omitted as complete inseparable blocks from
replayed Goal context; separable results and stored history must be preserved.

## Per-agent attribution

When `cost.track_per_agent` is true (default) every recorded
`CostRecord` carries the originating agent alias. The dashboard's
**Spend by agent** panel and `GET /api/cost?agent=<alias>` consume
this field. Setting `track_per_agent = false` is an optimization for
high-volume installs where the extra HashMap aggregation shows up in
profiles; the trade-off is losing the per-agent dimension everywhere.

## Operator surfaces

### CLI status

`zeroclaw status` prints today's and the current month's spend from the ledger.
When any model recorded `unpriced_tokens > 0` anywhere in the current UTC
month, it also prints a pricing-unavailable warning listing the affected models
and the total uncosted token count across them. The warning reads a
month-scoped model rollup (`CostTracker::get_current_month_model_stats`), not
the daily `by_model` breakdown the dashboard uses, so unpriced usage from an
earlier day of the month stays visible after UTC day rollover and after a
restart. The warning is intentionally independent of the aggregate dollar
total: mixed priced/unpriced rows remain visible, while a fully configured free
model stays quiet.

This warning means the displayed spend is a lower bound and the remaining cap
headroom is an upper bound, not complete accounting. Legacy rows cannot trigger
it because their historical pricing provenance is unknown.

### Config UI

- `/config/cost` → **Limits** tab: every flat `[cost].*` field
  (enabled, limits, enforcement, track_per_agent). Rate-sheet rows
  are not edited here, they're tied to the provider that owns the
  model, so they live one tier down.
- `/config/providers.<category>/<type>` → **Costs** tab: rate-sheet
   editor for that provider type. The `+ Add` input suggests upstream
   resource ids drawn from `providers.<category>.<type>.*.model`
   across configured aliases, so the operator can one-click a rate row
   for every model they've actually bound. This is the only entry
   point for editing `[cost.rates.providers.<category>.<type>.*]`.

### Dashboard

The dashboard's **Cost** tab shows three panels plus a Window picker
(today / last 7 days / last 30 days / this month / all time):

- **Spend totals**: daily and monthly totals from `costs.jsonl`.
- **Spend by agent · `<window>`**: per-agent rollup over the picked
  window. Visible when `track_per_agent` is true.
- **Spend by model · `<window>`**: per-model rollup. Each row's model
  id is clickable; the click resolves the owning provider type from
  configured aliases and navigates to that provider's Costs tab. When
  the model id isn't bound to any configured provider the click is a
  no-op (there's no qualified rate-sheet route for an orphan model).

### Gateway

- `GET /api/cost`: `{cost: CostSummary, budget: {tracking,
  daily_limit_usd, monthly_limit_usd, warn_at_percent}}`. `budget` holds
  the limits the dashboard's Cost overview bars are drawn against; without
  tracking or a limit, the card shows the amount alone. Add
  `?agent=<alias>` for a single-agent view.
- `GET /api/config/templates`: every map-keyed section the schema
  registers, used by the Rates tab's category × provider-type
  dropdowns.
- `POST /api/config/map-key?path=cost.rates.providers.<category>.<type>&key=<resource>`
  create a new rate row. The path is rejected if no such map
  section exists; the resource key passes `#[resource_key]` instead
  of `validate_alias_key`.

## Troubleshooting

**Dashboard shows $0.0000 for all agents after configuring rates.**
Old records are immutable, they were recorded with `cost_usd = 0`
because no rate was set when they happened. Make a new chat request
after the daemon reload and check **Spend by model** on the Cost tab (or
the Cost overview's Daily amount); both should populate for the new
request.

**`zeroclaw status` says pricing is unavailable even though some rates are configured.**
Pricing is resolved per token-bearing dimension. For example, an input rate
does not price output tokens, and a cached-input rate does not price uncached
input. Add the dimensions named by the runtime warning. A configured `0.0`
input or output rate is a valid free rate and does not trigger the status
warning; a configured `0.0` cached-input rate bills cached tokens at the
standard input rate and does not trigger it either.

**Drift detected against `cost.rates.*` paths after save.** A pre
v0.8.0 daemon mangled hyphenated HashMap keys in the dirty-save path,
silently dropping every write to the rate sheet. If you see this on
v0.8.0+ it's a real bug: the dirty-path resolution lives in
`crates/zeroclaw-config/src/schema.rs::apply_dirty_path`; file an
issue with the daemon version and the path that drifted.

**`missing_pricing` warns spam the log.** The runtime emits this once per
`(provider_type, model)` pair when a token-bearing input, cached-input, or
output dimension remains unpriced after `resolve_rates_opt` merges configured,
live, and global-catalog rates. The warning names the incomplete dimensions; a
partially configured model can therefore warn even though another dimension is
already priced. Add only the missing dimensions for the exact model id named by
the warning. Some providers return versioned ids such as
`claude-3-5-sonnet-20241022` even when the configured id is
`claude-3-5-sonnet`; the resolver also tries its documented path-suffix
candidate before reporting the gap.

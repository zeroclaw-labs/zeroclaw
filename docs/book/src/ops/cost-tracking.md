# Cost tracking

ZeroClaw records every token-bearing model call to an append-only ledger,
including calls whose pricing is only partially available. It attributes spend
to the originating agent, enforces daily / monthly budgets over the priced
portion, and surfaces both spend and missing-pricing exposure to operators. The
pricing rules live in config so operators can edit them without a rebuild.

This page describes the schema, the lookup pipeline, and the operator
surfaces. The code lives in `crates/zeroclaw-config/src/cost/` and
`crates/zeroclaw-runtime/src/agent/cost.rs`.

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

2. **Recording inside the agent loop.** Every successful LLM response
   reaches `record_tool_loop_cost_usage(provider_name, model, usage)`
   in `crates/zeroclaw-runtime/src/agent/cost.rs`. The function pulls
   the pricing map slot for `provider_name`, calls `resolve_rates(map,
   model)`, multiplies by token counts, and stores a `CostRecord` via
   the global `CostTracker`.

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
token-bearing response to `<workspace>/state/costs.jsonl`, one JSON object
per line. The ledger is read on startup so the dashboard's current-month
per-agent rollup survives restarts.

For attempts recorded by the agent tool loop, the top-level
`cached_input_tokens_reported` flag records whether the model adapter
supplied a cache-read count. `true` with
no `usage.cached_input_tokens` means a normalized count of zero; `false`
means no count was supplied. A missing flag (older rows or callers that
supply only normalized usage) leaves the distinction unknown. This field
is specific to the raw ledger and does not change pricing or summary totals.

Each `TokenUsage` record carries two pricing-provenance fields:

- `unpriced_tokens`: the input, cached-input, or output token subset whose
  effective rate was unavailable. It is `0` for fully priced calls, including
  calls priced at a deliberately free `0.0` input or output rate and calls
  whose `0.0` cached-input rate fell back to the standard input rate.
- `pricing_available`: compatibility summary of that provenance. New records
  set it to `false` when `unpriced_tokens > 0`.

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

`allow_override = true` (default `false`) lets the operator lift an exceeded
shared daily or monthly limit without a restart. Before the next model call,
a turn on an approval-capable channel pauses and asks. A one-time approval
removes the named shared cap **daemon-wide**, for every user, session,
delegation, and unattended scheduled or cron job using that tracker. A waiting
prompt for the same period closes and its turn continues. A channel that
cannot ask still stops at an enforced limit, but benefits from a grant made
elsewhere. Other shared limits and per-agent or per-hop ceilings still apply;
if both daily and monthly limits are exceeded, each needs its own approval.
The prompt is not offered when `cost.enforcement.mode` is `warn` (the
default). An exceeded limit does not stop the request in that mode, so nothing
is asked and nothing is granted.

Grants exist only in memory and end at the next UTC day or month rollover,
or when the daemon restarts. The tracker neither reads nor writes
`state/cost-overrides.json`; files left by earlier builds have no authority.
No persisted grant can restore an override after a restart.

ZeroCode requires **Ctrl+O** to override, or a click on Override. Enter and
Esc select Stop; the ordinary tool-approval `a` shortcut has no effect.
Chat prompts offer approval, Always, and rejection. Always grants the
same in-memory override for the current UTC day or month; it does not persist
an approval rule or authorize a future period. Matrix accepts the 🔁 reaction
for Always and records the responding Matrix user ID. Always is offered only on
these chat channels. ACP prompts offer only approval and rejection; ACP does
not offer Always and refuses `allow-always`, including a remembered or
auto-sent one. RPC `session/approve` accepts only `allow_once` or `reject`
for this prompt and refuses `allow_always` or any other decision. In both
cases the prompt stays ungranted and the turn stops as it does on rejection.
Denial, an unavailable
channel, or no answer stops only the waiting turn with a
budget error. The maximum wait is 10 minutes. ACP uses the shorter of that
and `acp.session_timeout_secs`. Chat channels other than Telegram use the
shorter of that and their `approval_timeout_secs` (300 seconds by default).

Each new grant emits one structured `Approve` audit event, with spend,
limit, period, UTC `granted_at`, channel, deciding back-channel
(`decided_by`), approval source, and the turn's session attribution. Waiting
sessions released by that grant do not emit another operator-grant event.
The normal runtime log persistence and retention settings control whether
this event survives a restart. `decided_by_user` records the responding user's
channel-native ID when the approval transport provides one. It falls back to
the answering back-channel when no user identity is available. This is the
identity observed by the channel, not an independent verification of a person.
Telegram group overrides require the responder's numeric user ID in
`channels.telegram.<alias>.cost_override_operators` as well as normal peer
admission. The list defaults to empty and accepts no wildcard or username.
An allowed group responder outside this list stops the pending turn when
attempting an override, with a `cost_override_operator_required` refusal audit.
The role is read from live config at reply time. Private chats keep normal
peer-authorized approval behavior.

RPC cost overrides are bound to the exact connection that received the prompt,
in addition to session ownership. A second connection cannot approve it using
the request ID, even under the same OS user or session owner. The approving
connection must have a kernel-reported local peer PID whose visible ancestry
does not include the daemon process that executes agent turns. The daemon,
its children and their descendants are refused and the pending turn stops.
Unknown or incomplete process ancestry also stops the override. Transports
without this evidence, including WSS and Windows named pipes, cannot grant
RPC cost overrides. Ordinary tool approvals keep their existing behavior.

This check is not OS isolation. A process reparented before approval can lose
its visible link to the daemon. An unrelated same-UID process, a compromised
operator client, a transferred socket, or reuse of a departed peer's PID can
also escape this ancestry check. Audit identity uses the authenticated
principal, or the kernel UID when no individual principal is configured.
These identify an OS account, not necessarily the person at its keyboard.
Use process and IPC isolation when same-UID hostile code is in scope.

Setting `cost.allow_override = false` through an accepted live RPC
`config/set` change restores enforcement at the next budget check without a
restart. Editing `config.toml` alone requires a reload or restart. Disabling
overrides does not erase the in-memory grant: re-enabling them before rollover
can reactivate it. Restart the daemon to clear grants immediately.
`warn_at_percent` sets the warning threshold; defaults to 80%.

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

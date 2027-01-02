# OpenAI Codex over a ChatGPT subscription

Run an agent on the `openai` slot, paid through a ChatGPT subscription instead
of metered `OPENAI_API_KEY` billing. The agent is a GPT-5.x Codex model driving
ZeroClaw's tools, authenticated by your Codex login rather than an API key.
Billing follows your ChatGPT plan: the usage included with your subscription is
consumed first, and Codex usage beyond that included allowance draws on your
account's flexible credits at OpenAI's per-model token rates. It is not a flat
per-call `$0` path once you are past the included allowance.

This page covers the slot config, the served model strings, the cost and
routing implications, and the OAuth wiring. For the universal provider fields
see [Configuration](./configuration.md); for the one-line catalog entry see the
[Provider Catalog](./catalog.md).

## Config

Codex subscription auth lives on the `openai` slot. Set `wire_api = "responses"`
to route through `POST /v1/responses` (the Codex backend, not the chat
completions API) and `requires_openai_auth = true` to pull credentials from
ZeroClaw's stored `openai-codex` auth profile instead of an `api_key` field:

```bash
# Reuse an existing Codex CLI login:
zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json

# Or start ZeroClaw's own OpenAI Codex login flow:
zeroclaw auth login --model-provider openai-codex
```

Quickstart can write the provider entry for you:

```bash
zeroclaw quickstart --model-provider openai-codex --model gpt-5.4
```

Manual config uses the same canonical OpenAI slot:

```toml
[providers.models.openai.coding]
model                = "gpt-5.4"
wire_api             = "responses"
requires_openai_auth = true

[providers.models.openai.review]
model                = "codex-auto-review"
wire_api             = "responses"
requires_openai_auth = true
```

There is no `api_key` field; `requires_openai_auth = true` is the switch that
reads the stored Codex login rather than a key on the entry. See
[Configuration → OAuth and subscription auth](./configuration.md#oauth-and-subscription-auth).

### Astra on the Codex subscription backend

Treat Astra availability here as a separate backend/account check. The public
API serves `gpt-6-astra`, but that does not prove that the Codex subscription
catalog serves the same ID, or any Astra ID, to this account. Query the live
Codex catalog as described below, then use the exact returned string:

```toml
[providers.models.openai.astra_subscription]
model                = "<exact-astra-id-from-codex-catalog>"
wire_api             = "responses"
requires_openai_auth = true
```

Keep `api_key` and `temperature` unset. `requires_openai_auth = true` selects
the stored Codex login; it is not an alternative spelling for API-key auth.
Use a reasoning level shared by the current ZeroClaw validator and the selected
backend, such as `low`, `medium`, `high`, or `xhigh`, and verify it with a real
request. Follow the [Astra configuration checklist](./configuration.md#openai-astra-setup)
for the distinct context, output, history, iteration, image-input, and pending
capability boundaries.

Record this route as verified only after `zeroclaw auth status` succeeds, the
live catalog contains the configured ID, and an agent request returns output.
API-key verification and Codex-subscription verification are independent.

The alias half (`coding`, `review`) is operator-chosen; pick whatever fits.
Reference it from an agent with `model_provider = "openai.coding"`.

## Check subscription usage

Use the configured native Codex route to check quota before starting a turn:

```bash
zeroclaw auth usage --model-provider openai.coding
zeroclaw auth usage --model-provider openai.coding --json
```

The command uses ZeroClaw's stored Codex OAuth profile and reports the five-hour
and weekly usage percentages and UTC reset times when available. In JSON, a
missing window or field is `null`, not zero. The lookup sends one read-only
request to an undocumented ChatGPT usage endpoint. It does not start inference,
refresh credentials, or accept a custom endpoint. If the access token has
expired, run `zeroclaw auth refresh --model-provider openai-codex` separately.
If the selected profile stores its access token as an `op://` reference, the
local CLI resolves it with 1Password’s `op read`.

### In the web dashboard

Operators see **Usage** beside the chat model picker, whatever the chat route
is. It is not shown to non-operators or on dashboards that open one conversation
per socket. Opening it shows the **Primary route**, the route that turns start
on, with a **Prompt-routed** mark when that depends on the prompt. After a turn
served by a fallback or prompt-routed selection, it also names what served the
last reply.

The **Codex subscription usage** section appears only when the chat route is a
fixed, native Codex OAuth route. It is hidden on non-Codex routes, custom
endpoints, agents whose route depends on the prompt, and open gateways.

**This conversation · all routes** shows input, output and cached input tokens,
plus estimated spend for the whole chat. **Cache hit (reported input)** divides
cached tokens by the input tokens of requests with a known cache-read count.
**Cache reporting coverage** shows what share of all input tokens those requests
represent. A reported zero counts as a miss; a missing count does not. For a
Goal with an invalid cache split, the retained presence flag can accompany a
normalized zero rather than the original count; see [Cost tracking](../ops/cost-tracking.md).
A positive count on an older row still counts as reported. An unknown denominator
shows **Unknown**, not a zero hit rate. This also applies to page-only totals
and older gateways without coverage data. With partial coverage the hit rate
can be biased, especially when older records kept hits but not misses.
If providers report reasoning tokens,
their sum is shown separately, with a request count for partial data. It is
not added to the output or charged a second time.

The **Refresh** button at the top of the panel updates these totals from the
gateway's local cost ledger, even during a reply. Without recorded requests,
the dashboard can show usage observed on this page instead. It warns about
unpriced tokens and skipped ledger entries when reported.

On metered routes and after a fallback, **Estimated spend** also shows today's
and this month's totals across all activity, with a breakdown by model (UTC).
These are local estimates, not a provider balance. A separate fallback estimate
covers only the serving provider and model on the last completed turn, including
any billed retries on that pair. It appears only if a positive cost is reported
for that exact pair. It is not the entire conversation or all fallback usage.

The route and the Codex section update when the chat connects and when a turn
finishes, fails, or is stopped. Before the first message, the gateway also picks
up configuration changes to the agent's route within a few seconds. After that,
it follows the route installed for the chat. A change of primary route clears
any Codex result on screen.

On a confirmed, idle Codex route, opening **Usage** or choosing **Refresh**
also requests one read-only subscription check via the current chat socket.
During a reply, **Refresh** updates only local totals. It is disabled until the
route is confirmed after a reconnect or model switch. None of these transitions
queues a later subscription check. There is no polling or persistent storage.
The panel shows the chat route, percentage used and local reset time for each
window, and when the check ran. Missing windows and failed checks are not
shown as 0%.
Starting another check clears the previous result, even if
an account has been relinked under the same alias. An out-of-band relink does
not notify the dashboard; check again for the newly linked account.

Before the first message on a new or reconnected chat socket, the gateway can
check the agent’s configured primary route without starting a turn or
initializing the agent. Once the socket has an agent, it checks the installed
primary route, including a successful model switch, not the model picker’s
saved selection. The browser cannot supply a route, profile, account, or
endpoint to the check. A fresh quota check is unavailable during a turn, when
the route depends on the next prompt, or when a configuration change makes the
socket’s installed route stale. Reconnect if the configuration changed. The
check does not predict which provider might serve a turn after fallback.

Results go only to the initiating chat socket, not into chat history or an HTTP
cache. The gateway requires a still-paired operator bearer or a currently
admitted administrator dashboard session before any usage lookup. Scoped
accounts and open (pairing-disabled) gateways cannot read the shared account.
The dashboard uses the same usage endpoint as the CLI, but accepts only a
plaintext or locally encrypted access token. If the selected token is a
1Password reference, the check reports usage unavailable without invoking
`op read`; use the local CLI instead. Account IDs, credentials, and raw
upstream errors are never returned.

## Models

The `responses` wire API hits the Codex backend directly, so the `model` value
must be an **exact served ID**: the Codex CLI's client-side aliases
(`gpt-5`, `gpt-5.3`, `instant`, `gpt-5.5-instant`) are not resolved here and
fail with a `400`.

Treat the served catalog as volatile. Query it rather than trusting any
hardcoded list, including this one:

```bash
# Field names match the live ~/.codex/auth.json (verify against the file itself;
# the layout has shifted across Codex versions).
AT=$(jq -r .tokens.access_token ~/.codex/auth.json)
# account_id is OPTIONAL in auth.json; ZeroClaw falls back to the OAuth JWT when
# it is absent. `// empty` keeps jq from emitting the literal string "null", and
# the header is sent only when the field is actually present. After an import you
# can also read the resolved id from `zeroclaw auth status`.
ACC=$(jq -r '.tokens.account_id // empty' ~/.codex/auth.json)
curl -s "https://chatgpt.com/backend-api/codex/models?client_version=1.0.0" \
  -H "Authorization: Bearer ${AT}" \
  ${ACC:+-H "chatgpt-account-id: ${ACC}"} \
  -H "originator: pi" | jq -r '.models[].slug'
```

> `client_version` is required and gated: a stale or too-low value returns an
> empty `{"models": []}` with no error. Use a current client version (for
> example `1.0.0`) if the list comes back empty.

Served catalog (2026-06-02; verify against the endpoint before pinning):

| Served ID | Role |
|---|---|
| `gpt-5.4` | everyday coding (default workhorse) |
| `gpt-5.5` | frontier: complex coding / reasoning |
| `gpt-5.4-mini` | small, fast, cheap; simpler tasks and subagents |
| `gpt-5.3-codex-spark` | ultra-fast coding iteration |
| `codex-auto-review` | automatic code-review model |

> `GPT-5.5 Instant` and `GPT-5.3` are **ChatGPT-app** models, a different
> namespace that is not served on the Codex backend, so they are not usable
> from this slot.

To avoid editing config on every model bump, resolve roles to current served
IDs dynamically (enumerate `codex/models`, pick the newest match per role)
rather than pinning a version.

### System prompt placement on GPT-6.2 and newer

For OpenAI `gpt-6.2` and newer (`gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6.10`,
`gpt-7`), the Responses request omits the top-level `instructions` key. This
also applies with an exact `openai/`, `openai.` or `<region>.openai.` qualifier;
other prefixes keep the legacy shape. The same nonempty system prompt (or the
Codex fallback identity when there is no system message) is sent once, as the
first `input` item: a typed `message` with `role: "developer"` and one
`input_text` part. An explicitly empty system prompt adds no developer item.
`gpt-6.1` and older keep their previous `instructions` behavior. The same rule
applies to the API-key `openai` Responses provider, streaming and non-streaming.

OpenAI's [GPT-6.2 migration guide](https://developers.openai.com/api/docs/guides/latest-model#gpt-6.2-astra-update-api-and-model-parameters)
recommends putting reusable instructions in a `developer` message at the start
of `input`. Starting with GPT-6.2, the Responses API appends top-level
`instructions` after `input`, beyond eligible cache breakpoints. Earlier input
can still hit the cache even when those trailing instructions do not. See
[OpenAI's prompt caching guide](https://developers.openai.com/api/docs/guides/prompt-caching#how-prefix-matching-works)
for how prefix matching works.

[Hermes's Codex OAuth tests](https://github.com/NousResearch/hermes-agent/pull/157705)
provide separate evidence for the subscription endpoint. ZeroClaw's automated
request tests verify the wire format, not cache-hit rates, latency, or
subscription allowance.

Scope: the rule keys on the model ID only, so a custom or compatible Responses
endpoint serving such an ID also receives the developer-message shape. Replayed
history here contains only message, reasoning, function-call and
function-call-output items (no compaction checkpoint items), so the developer
item is always first.

## Cost and routing

How OpenAI bills this path (follow OpenAI's current Codex / ChatGPT-plan billing
docs, which supersede any figure pinned here):

1. **Included plan usage first.** Each ChatGPT plan includes a Codex usage
   allowance that refreshes on a rolling window. While you are inside it, Codex
   requests do not draw extra charges.
2. **Flexible credits after the included allowance.** Once the included usage is
   exhausted, Codex usage draws from your account's credit balance where the plan
   supports it. Input, cached input, and output are priced as credits per 1M
   tokens, so what a task consumes depends on its token mix and the model used.
3. **Over-limit options.** When the included allowance and any credits are gone,
   OpenAI's paths are add credits, upgrade the plan, or wait for the window to
   reset.

The plan tiers below are therefore **usage-allowance multipliers**, not a
guarantee of per-call zero cost.

### ZeroClaw cost tracking

ZeroClaw records this slot at `$0` per call. **That is a local accounting
limitation, not an OpenAI billing fact:** ZeroClaw cannot see your ChatGPT plan's
included-usage meter or credit balance, so it cannot attribute per-call token
cost to a subscription request. Read the `$0` as "not metered by ZeroClaw", and
watch the real allowance / credit state in your OpenAI account. Keep subscription
and metered (api-key) classes separate in accounting; see
[Cost tracking](../ops/cost-tracking.md).

| Class | ZeroClaw budget signal | Real billing |
|---|---|---|
| Subscription (`openai` slot, Codex auth) | rolling Codex usage allowance | included plan usage, then per-token flexible credits |
| Metered (api-key providers) | running $ balance | per-token |

So routing is about spending the included allowance deliberately and keeping a
fallback for when you are past it, both to avoid credit burn at per-model token
rates and to survive a hard stop. It is not "free per token" once you are
outside the included usage.

Routing is per-agent (see [Routing](./routing.md)): define one agent alias per
role, each pointing at an `openai` Codex entry, and point channels at the agent
that should handle their traffic.

| Role | Served model |
|---|---|
| everyday coding (default) | `gpt-5.4` |
| code review / adversarial | `codex-auto-review` |
| heavy / frontier reasoning | `gpt-5.5` |
| light / narrow / subagent | `gpt-5.4-mini` |

Keep a metered fallback for when the subscription can't serve: allowance
exhausted (`429`), token refresh in backoff (see below), or an unavailable
model string. The fallback is per-token, so it should be the exception. Which
providers sit in that fallback set is environment-specific; configure it in
your own routing, not here.

### Prompt cache affinity

An agent turn re-sends the same system prompt and history on every tool
iteration. In the measured Codex-backend comparison, identifying the conversation
improved cache reuse. That measurement covers cached input tokens; its effect on
a ChatGPT plan's included allowance has not been measured.
On the ChatGPT Codex backend ZeroClaw therefore sends a per-conversation key
with every request made inside a conversation, as the `prompt_cache_key` body
field and the `session-id` header. A custom `uri` endpoint receives neither.

The key is derived from the session key with the install's secret key
(`.secret_key`), so the channel and user identifiers a session key contains are
not sent, and the backend cannot confirm a guessed session key against it. It is
the same after a daemon restart and different on every install. An install with
no secret key sends no key.

For cron agent jobs, the Codex backend receives a separate key derived from
the current turn ID, not a job name, prompt or conversation identifier. Tool
rounds and provider retries in that turn reuse the key. A new invocation,
including a scheduler retry, gets a new key even for the same job. This does
not attach a job to a chat, change its memory scope or alter cost attribution.
Outside a cron turn or a conversation the provider sends neither field.

To check it, look at `cached_input_tokens` beside `input_tokens` in the cost
log (see [Cost tracking](../ops/cost-tracking.md)). When the count is absent,
`cached_input_tokens_reported = true` establishes that a count was reported,
but a normalized zero can reflect a discarded invalid Goal cache split.
Within one conversation, calls after the first normally
show most of their input as cached. An idle gap, a prompt below the provider's
minimum cacheable size, or a history trim that rewrites the prefix is a
legitimate miss.

## Subscription tiers and limits

ChatGPT tiers relevant to this slot (as of 2026-06). The "allowance" column is
the **included-usage multiplier**, not a free-call ceiling: beyond the included
allowance every tier falls back to per-token flexible credits at OpenAI's
published Codex rates. A higher tier raises the included multiplier; it does not
make usage free.

| Tier | Price | Codex included-usage allowance |
|---|---|---|
| Plus | $20/mo  | baseline |
| Pro  | $100/mo | 5× Plus limits |
| Pro  | $200/mo | 20× Plus limits |

Both Pro tiers expose the same model suite and features; they differ only in
included-allowance volume.

> **The $100 tier stepped down on 2026-06-01.** Through 2026-05-31 it ran a
> launch promotion at 10× Plus, then reverted to the standard 5×. Per-model
> message counts captured before that date included a temporary 2× boost and
> are no longer accurate.

OpenAI does not publish hard per-tier Codex message counts, and does not pin
"unlimited" to specific model names; the public pricing page shows one "Pro"
card ("From $100", headline "5x or 20x more usage") with the catch-all
"unlimited, subject to abuse guardrails." Treat any specific per-model count,
from older docs or other sources, as non-authoritative. The Pro reasoning
flagship is GPT-5.5 Pro.

> The pricing page's `128K` / `400K` context-window and `~680 pages` figures
> describe the ChatGPT-app GPT Instant / GPT Reasoning models, a different
> namespace than the Codex `responses` backend this slot uses. Do not read
> them as Codex-backend limits.

## Importing the token

Import the existing Codex-CLI token non-interactively rather than starting a
browser flow:

```bash
zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json
zeroclaw auth status   # openai-codex:default kind=OAuth account=... expires=...
```

(Interactive alternatives: `zeroclaw auth login` without `--import`, or
`--device-code`.)

Run the daemon from the default config-dir (`~/.zeroclaw`). The auth profile is
stored there natively and the `zeroclaw auth` commands default there; pointing
the daemon at a custom dir means the profile has to be placed there too, and
because it is encrypted per-config-dir (below), that is where the pain starts.

### Two things that bite

**Auth profiles are not portable.** `auth-profiles.json` is encrypted (`enc2:`)
with the config-dir's `.secret_key`. You cannot copy one host's profile to
another, because the target cannot decrypt it; the runtime logs
`` enc2: decryption failed (wrong `.secret_key` or tampered ciphertext) `` (the
`or tampered ciphertext` clause shares this error path, so the message alone does
not distinguish a foreign profile from a corrupt blob). Each host imports its own
profile from a raw `~/.codex/auth.json`.
If a foreign `auth-profiles.json` is already present, move it aside first or the
import fails trying to load it:

```bash
mv ~/.zeroclaw/auth-profiles.json ~/.zeroclaw/auth-profiles.json.foreign 2>/dev/null
zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json
```

**Refresh tokens rotate, one owner only.** Each successful refresh invalidates
the previous refresh token. If two hosts refresh the same account
independently, they invalidate each other:

```text
error=OpenAI token refresh is in backoff for 9s due to previous failures
```

The pattern that works across more than one host, strictly limited to machines
**you own under the same OpenAI account**:

> ⚠️ **Credential boundary.** `~/.codex/auth.json` holds live bearer and refresh
> credentials for your OpenAI account. Distribute it **only** to your own hosts,
> over a **private, encrypted channel**: a secret manager, an encrypted
> transport, or an SSH-only pull. **Never** commit it to a repo, publish it,
> paste it into chat or a ticket, or share it with another user or a team.
> OpenAI's terms prohibit sharing account credentials or making an account
> available to someone else, and a raw `auth.json` pull point is a high-value
> secret on its own. This is operator-facing credential-handling guidance; the
> runtime code does not change it.

1. One host owns the refresh (e.g. the one running the Codex CLI's background
   refresh) and keeps `~/.codex/auth.json` current.
2. That host publishes the raw `~/.codex/auth.json` to a **private** pull point
   (secret manager or encrypted/SSH-only channel), reachable only by your own
   hosts.
3. Every other host pulls the raw `auth.json` (portable, it is just the token)
   and re-imports it locally, which re-encrypts it under that host's own
   `.secret_key`.
4. Other hosts do not refresh independently.

The artifact you distribute is the raw `~/.codex/auth.json`, never the encrypted
`auth-profiles.json`, and only ever to your own machines through a private,
encrypted channel.

## Verifying

```bash
zeroclaw auth status   # present and unexpired
# then drive the agent once against the local gateway
```

A healthy run returns model output with `exit_code=0`. Two failure signatures:

- `... token refresh in backoff`: stale or rotated token; re-pull the raw
  `auth.json` and re-import.
- `model=<x> ... 400`: unsupported model string; use an exact served ID.

## New-host checklist

1. `~/.codex/auth.json` present and current (pulled from the refresh owner).
2. `zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json`
   (move aside any foreign `auth-profiles.json` first).
3. `zeroclaw auth status` shows `openai-codex:default ... kind=OAuth ...
   expires=<future>`.
4. An `openai` entry with `wire_api = "responses"`, `requires_openai_auth =
   true`, and an exact served model ID.
5. Daemon on `--config-dir ~/.zeroclaw` (the default).
6. Drive the agent once → `exit_code=0` with real output.
7. Router maps roles to current served IDs (don't pin a version you will have
   to chase).

# Provider Configuration

Every model provider lives at `[providers.models.<type>.<alias>]`. `<type>` is a canonical family slot (see the [Catalog](./catalog.md#all-slots) for every slot with its endpoint). `<alias>` is your operator-assigned instance name, pick any descriptive name (`home`, `work`, `cn`, `gpt5`, ...).

## Minimal working example

The smallest config that loads clean has four section headers: a provider entry, an agent that references it, and a risk profile the agent gates against. Configure them through the gateway, zerocode, or `zeroclaw config set`; the [config reference](../reference/config.md#providers) has the full field index.

If you write `config.toml` by hand, make `schema_version = 4` its first line. The tools above add it for you. Without it, ZeroClaw has to guess the file's version: it reads a file whose sections are plainly in the current shape as version 3, migrates it from there and warns you to add the key (`zeroclaw config migrate` writes it), but any other file is read as the oldest version and migrated.

## Field reference: provider entry

Almost every family also takes the shared fields from `ModelProviderConfig`:

- `api_key`: credential for providers that use bearer or subscription-style API keys.
- `uri`: full endpoint override. Leave unset to use the family's endpoint resolver.
- `model`: model identifier sent to the provider.
- `temperature`: optional sampling temperature.
- `top_p`, `top_k`, and `min_p`: optional advanced sampling parameters for OpenAI-compatible providers (including `custom`), OpenAI, OpenAI Responses, and OpenRouter. `top_p` (`0.0..=1.0`) sets nucleus sampling, `top_k` (`>= 0`, where `0` disables top-K filtering on backends like llama.cpp and OpenRouter) limits candidate tokens, and `min_p` (`0.0..=1.0`) sets the minimum probability threshold relative to the top token. Leave unset to omit each field from request bodies.
- `timeout_secs`: HTTP request timeout in seconds. Setting it above 300 also raises the provider's streaming idle bound (the default 300-second cap on the gap between stream reads) for OpenAI Responses, OpenAI-compatible, Codex, and OpenRouter providers. When it is unset, an `anthropic` entry on Anthropic's own API (no `uri`) gives a non-streamed request 600 seconds, the default of Anthropic's own SDKs, because a reply up to its default `max_tokens` can take minutes; an `anthropic` entry with a custom `uri` keeps 120, as before.
- `max_tokens`: optional response length cap. When it is unset, an `anthropic` entry on Anthropic's own API (no `uri`) sends 32,000, because the Messages API requires a value and counts thinking tokens against it. An `anthropic` entry with a custom `uri` (another vendor's Anthropic-compatible API, such as MiniMax or Z.AI, or a gateway) sends 4,096, because that endpoint's output limit isn't known; set `max_tokens` to raise it. `bedrock` sends 4,096.
- `extra_headers`: extra HTTP headers for custom gateways or auth bridges.
- `fallback_models`: alternate model IDs on the same provider alias.
- `fallback`: ordered list of other dotted provider aliases to try after this alias fails.
- `wire_api`, `provider_extra`, `think`, `thinking_passthrough`, and `chat_template_kwargs`: advanced protocol and request-body overrides.
- `native_tools`: override native tool support for families using the shared OpenAI-compatible chat-completions builder. Explicit `true` enables native tools and `false` selects text-fallback; unset retains the family default. Groq and Custom chat-completions aliases default to text-fallback, so endpoints and models that accept OpenAI `tools` payloads need `native_tools = true`. Providers using `wire_api = "responses"` ignore this setting and retain native tool support. Hailo-Ollama does not support native tool calling and rejects `true` (see [Custom Providers](./custom.md#native-tool-calling)).
- `vision`: override the provider's image-input (vision) capability. Leave unset to use the family's built-in default. Set `false` for a text-only model served by a vision-capable family (for example, a text model behind llama.cpp) so image messages route to a configured `[multimodal] vision_model_provider` instead of erroring; set `true` to force it on. Without a configured vision provider, a non-vision turn proceeds with media markers replaced by a placeholder when none of the latest user message's image references pass the existence, data-URI-structure, or remote-fetch-policy checks (a missing file, a malformed data URI, or a remote URL while `multimodal.allow_remote_fetch` is off). A local path counts only when it is absolute, allowed by the agent's filesystem policy (the same check the file tools apply), and exists as a file; paths the policy rejects are never probed. If any reference does pass, the turn still fails with the vision capability error. The resolvability check evaluates at most 16 absolute local-path markers per turn; for those, the policy check and the existence probe run together on a blocking thread, off the async executor. A message with more such markers treats the rest as resolvable without any check, so an oversized message fails toward the capability error instead of a silent degrade.
- `tool_result_image_policy`: handling for images attached to native `role = "tool"` results sent to compatible chat-completions providers. A tool result's images are declared in an `attachments` array beside the result text in the tool-result carrier, never recovered from the result text itself, so literal marker syntax in a tool's output is just text. Defaults to `"relocate"`: the declared image is kept but moved into a following `role = "user"` message, so endpoints that reject image parts in a tool result (HTTP 400) still receive it with no per-provider config; verified against opencode zen (mimo-v2.5) and llama.cpp. Relocation places a user message directly after a tool message: if a backend's chat template rejects that order, fall back to `"image_url"` or `"omit"`. Set to `"image_url"` to send declared images as `image_url` parts inside the tool message, or to `"omit"` to drop them and append a fixed notice. The policy reads the `attachments` array of native carriers only; a legacy tool result (no array key) passes verbatim under all settings, because it declares nothing and its body is text. This does not change direct user images or OpenAI Responses providers.
- `cache_passthrough`: opt into Anthropic prompt caching on chat-completions gateways that translate to the Anthropic Messages API. Adds at most two `cache_control` breakpoints per request and surfaces gateway-reported cache reads in token usage. Default `false`, requests unchanged. Requires route qualification before production use; see [Prompt cache passthrough](#prompt-cache-passthrough-chat-completions-gateways).
- `cache_ttl`: cache entry lifetime requested for Anthropic prompt-cache markers. `"5m"` (default), `"1h"`, or `"off"` to place no markers at all. Applies to the native Anthropic provider directly, and to chat-completions gateways behind `cache_passthrough`; without passthrough it is inert. Providers that emit their own cache markers by other means (openrouter) ignore the setting. See [Choosing a 1h cache lifetime](#choosing-a-1h-cache-lifetime).
- `tls_ca_cert_path`: absolute path to a PEM-encoded CA certificate for TLS connections to this provider (a per-provider trust override, distinct from the gateway TLS `ca_cert_path`). Shell expansion such as `~` is not performed; leave unset to use the system trust store.

Family-specific entries add their own typed fields on top of these shared fields.

## Anthropic thinking passthrough

`thinking_passthrough = true` on an OpenAI-compatible provider entry opts that
alias into Anthropic **extended-thinking passthrough**: the runtime's thinking
budget is forwarded to the gateway, gateway thinking responses are normalized
into replayable signed blocks, and signed blocks are replayed on outbound
history.

Before reaching for this flag, check whether the gateway also exposes an
Anthropic Messages endpoint. If it does, point a
`[providers.models.anthropic.<alias>]` entry at it with `uri`; the native
provider handles thinking, signed-block replay, and prompt caching without
translation. `thinking_passthrough` is for gateways that offer only the Chat
Completions surface.

```toml
[providers.models.custom.my-gateway]
uri = "https://your-gateway.example.com"
model = "claude-group/claude-fable-5"
api_key = "..."
wire_api = "chat_completions"
thinking_passthrough = true
```

### What it does

- **Request side**: when the runtime supplies native thinking params, request
  bodies gain an Anthropic-shaped object at the top level:
  `{"thinking": {"type": "enabled", "budget_tokens": N}}`. An explicit
  `provider_extra` key always wins over the injected object, so you can pin a
  custom shape through the escape hatch. Temperature and `max_tokens`
  normalization follow the object that is actually sent, so an explicit
  `{type = "off"}` keeps your temperature and limit, and an explicit `enabled`
  object with its own `budget_tokens` raises `max_tokens` above that budget.
  When a thinking object is injected,
  the request's temperature is set to 1.0, as Anthropic requires; explicit
  temperatures apply only when thinking is off. When a fixed thinking budget
  is injected, `max_tokens` is likewise raised to `budget_tokens + 1` if the
  configured limit is not above the budget, as Anthropic requires.
- **Capture**: gateway thinking responses are normalized into the same
  newline-delimited signed-JSON format the native Anthropic provider stores in
  `reasoning_content` (one `{"thinking": ..., "signature": ...}` line per
  block). Signature-only blocks (empty text, valid signature: the shape
  TrueFoundry emits) are preserved. With the flag off, gateway
  `reasoning_content` / `thinking_blocks` responses flow exactly as before,
  so DeepSeek/GLM/Qwen reasoning behavior is untouched.
- **Replay**: signed history reconstructs a `thinking_blocks` array on
  outbound assistant messages and suppresses the string fields. The
  reconstruction is all-or-nothing; see the limitation below. The
  `replay_assistant_reasoning = false` override still wins: providers that
  reject reasoning input receive nothing under any flag combination.

### Requirements and limitations

- **Requires a translating gateway.** The flag is only meaningful for
  OpenAI-compatible endpoints that translate between OpenAI Chat Completions
  and the Anthropic Messages API (LiteLLM documents this translation; the
  shape was verified against a live TrueFoundry gateway). Pointed at a
  non-translating upstream, the injected `thinking` object is an unknown
  parameter and the request fails with **HTTP 400**. That is the designed
  failure mode: loud, at the first request, not silent.
- **Unsigned thinking voids the replay.** Thinking blocks Anthropic accepts
  on input must carry a valid signature. History whose reasoning is unsigned
  (streamed text, or a gateway that strips signatures) sends no reasoning at
  all rather than fabricating blocks a gateway would reject: any unparseable
  line or signature-less thinking line voids the whole message's replay (no
  partial sequences). Structurally invalid `redacted_thinking` blocks (no
  data payload) are omitted individually while their valid siblings replay.
  The captured block whitelist is exactly `thinking` (text and/or signature
  required) and `redacted_thinking` (opaque `data` required, replayed
  verbatim and signature-less by design); any other block type a gateway
  emits is skipped on capture and never forwarded on replay. The
  prompt-guided fallback path replays the same validated blocks, so a second
  schema fallback does not drop the signed trajectory.
- **Nested content blocks are not captured.** Only top-level
  `reasoning_content`, `reasoning`, and `thinking_blocks` fields are read.
  Anthropic-shaped blocks nested inside a `content` array are not captured;
  file an issue with a wire sample if your gateway emits them.
- **Passthrough disables streaming on the leaf.** Capture normalization
  applies to non-streaming responses, and gateway SSE thinking frames are
  unverified territory, so the provider reports itself as non-streaming:
  when it is the serving provider, the whole tool loop runs on the
  non-streaming wire, where signed capture and replay stay correct. Two
  boundary cases: a Router that resolves this provider dispatches its
  non-streaming path and synthesizes the standard stream events, and a
  reliability domain containing a streaming-capable fallback may serve the
  turn on that fallback (surfacing the standard fallback notice), so
  operators who require every turn on the opted-in provider should configure
  an all-non-streaming domain. Turn-by-turn streaming on the leaf resumes
  when wire-first streaming support lands.
- **Thinking shape follows the model.** The injected object matches the
  native provider's style resolution: fixed-budget models get
  `{"type": "enabled", "budget_tokens": N}`, and every Claude model numbered
  4.7 or later gets `{"type": "adaptive"}` with no budget key. The version
  is read immediately after the family token, so gateway prefixes
  (`claude-group/...`, `anthropic.`) and suffixes (`-fast`, `-v1:0`,
  snapshot dates, `-latest`) resolve to the same shape as the bare name.
  When the runtime requests a display mode, the snake_case `display` key
  rides on both shapes
  (`omitted`, `updates`, `summarized`, `titles`); with no display requested
  the key is omitted entirely. The passthrough adds no `anthropic-beta`
  header, so the gateway must send the one the display mode needs.
- **Escape hatch**: for shapes this feature does not cover, `provider_extra`
  still merges arbitrary top-level JSON into every request body, including a
  static `thinking` object, at your own risk, with no response handling.

### See also

- Native extended thinking on the Anthropic provider: #10542.
- Request-body escape hatch: `provider_extra` above; [reference](../reference/config.md#providers).

## Consolidation tool forcing

[Memory consolidation](../architecture/memory-payload-lifecycle.md#consolidation-extraction)
uses one internal `extract_consolidation` tool as an output envelope. It never
dispatches that tool as an action. Forced extraction currently uses the native
Anthropic path on factory-verified endpoints for models that accept forced tool
choice, using the adapter's default thinking settings with server-side model
fallbacks disabled.
Other models, providers, and unverified custom endpoints use prompt-guided
extraction, even when they support ordinary native tools. An unwired tool-choice
override does not establish forcing support.

The model-aware `supports_forced_tool_choice` query defaults to false. Model
pins and routers resolve it for the actual selected model. Reliable requires
every reachable eligible route to support it. Vision overrides preserve it.
Native extraction scopes `TOOL_CHOICE_OVERRIDE` to `any`, supplies just the
extraction tool, and requests a single tool round. An unexpected or duplicate
tool call fails validation instead of executing.

The native tool schema is mechanically projected from the canonical memory
schema. The projection omits the dialect annotation, cross-field conditional,
and nullable type constraints that the provider cleaner would otherwise
narrow. Applicable string bounds and enums remain. Every returned candidate
must still pass the complete canonical schema, including nullability and the
kind/update dependency, before Rust decoding.

Initial extraction, one schema repair in the same mode, adapter recovery,
transport retries, and availability failover share a total allowance of two
client generation submissions. Recovery retains its configured order within
that allowance. A retry or failover can use the final submission, leaving none
for schema repair. Invalid output then uses the safe history fallback. A provider
error saves fallback history before returning to the caller with a fixed error
summary and the original cause retained. The allowance does not count work
performed internally by remote providers or gateways.

Providers that cannot enforce the allowance decline extraction without submitting
generation requests. CLI adapters and the directly constructed native Ollama
adapter use history fallback and return a fixed-context error. Configured
Ollama and GLM routes use Compatible and support bounded extraction.

## Field resolution order

For most families, the URL is resolved in this order:

1. **Operator override**: `uri` field on the alias entry, if set.
2. **Family endpoint**: the family's `*Endpoint` enum supplies the URL (e.g. `OpenAIEndpoint::Default` -> `https://api.openai.com/v1`). Multi-region families have an `endpoint` field on the alias entry that picks the variant (e.g. `endpoint = "cn"` for Moonshot).
3. **Templated families**: Azure takes typed inputs (`resource`, `deployment`, `api_version`) and substitutes them into the family's URI template. Missing fields fail loud at runtime.

Bedrock is an exception: its endpoint hostname is constructed at request time from the signing region resolved through the AWS credential chain (`AWS_REGION`, `AWS_DEFAULT_REGION`, or the `region` from the active `credential_process` or IMDS profile). The `uri` alias field and the schema-level `providers.models.bedrock.<alias>.region` field have no effect in the current implementation.

## Family slots

Every slot, its default endpoint, and whether it runs locally is in the [Catalog](./catalog.md#all-slots). There is one canonical key per vendor: no synonyms.

## Credentials

Supported credential input and storage forms:

1. **Inline `api_key = "..."`** in the alias entry (fine for dev, risky for checked-in configs).
2. **1Password references**: set a secret field to `op://vault/item/field`. ZeroClaw keeps the reference in config and resolves it at runtime with `op read`, so the 1Password CLI must be installed and signed in.
3. **Config-level secrets store**: encrypted at `~/.zeroclaw/secrets` via a local key file.
4. **Generic env override**: `ZEROCLAW_providers__models__<type>__<alias>__api_key=...` sets `providers.models.<type>.<alias>.api_key` at startup. See [Environment variables](../reference/env-vars.md) for the full grammar.

Schema-mirror env overrides win at startup. They replace the in-memory credential for that process without rewriting the stored inline, encrypted, or `op://` value on disk.

`zeroclaw quickstart` writes credentials to the secrets store by default. Configs you commit should not contain inline keys. For ecosystem-default names you already export in your shell (`$ANTHROPIC_API_KEY`, `$OPENROUTER_API_KEY`, …), the [env-vars reference](../reference/env-vars.md#bridging-ecosystem-default-env-vars) shows the one-line bash expansions that point a schema-mirror name at the existing value.

### OpenRouter dashboard balance

An OpenRouter alias may also carry a separate `management_api_key`. Enable
`credit_balance_enabled` for that alias to opt in (the default is `false`). When an
enabled agent uses that alias, the dashboard queries OpenRouter's credits API
through the authenticated ZeroClaw gateway and shows the remaining account
balance. The card is omitted when the alias is inactive, either credential is
missing, balance reporting is disabled, or the credits API cannot be reached.

In the web dashboard, open **Config → Model providers → OpenRouter → your
alias → Connection**. Set **Management API Key**, enable **Credit Balance
Enabled**, and save. A stored key is represented by `********`; use **Change**
to replace it. The saved key is never read back into the browser. Disabling
the balance option retains the key and leaves inference enabled. Installations
upgrading from automatic balance reporting must explicitly enable this option.

The card identifies the selected alias as `openrouter.<alias>`. If more than one
enabled agent qualifies, the first agent in alphabetical order selects the
reported alias. Credit requests honor the proxy configured for
`model_provider.openrouter` and retain a five-second timeout.

Create this credential as a Management API key in OpenRouter. It is distinct
from the alias's inference `api_key`, is stored as a secret, and is never sent
to the browser. For example:

```toml
[providers.models.openrouter.primary]
api_key = "op://platform/openrouter/inference-key"
management_api_key = "op://platform/openrouter/management-key"
credit_balance_enabled = true
model = "openai/gpt-4o-mini"
```

## OAuth and subscription auth

Several providers accept OAuth or subscription-style tokens instead of raw API keys. Get the token from the vendor's own dashboard or CLI flow, then drop it into the alias entry the same way you would an API key:

- **Anthropic / Claude**: Console API keys and tokens generated by `claude setup-token` for Claude Max go in `api_key` on `[providers.models.anthropic.<alias>]`. In Quickstart, pick `api_key` or `setup_token`; the saved provider entry is still the canonical `anthropic` slot.
- **OpenAI Codex subscription**: run `zeroclaw auth login --model-provider openai-codex` (or import an existing Codex CLI login with `--import ~/.codex/auth.json`), then set `requires_openai_auth = true` and leave `api_key` unset on `[providers.models.openai.<alias>]`; the runtime reads ZeroClaw's stored `openai-codex` auth profile.
- **Gemini OAuth (`gemini` slot)**: set `auth_mode = "o_auth"` on `[providers.models.gemini.<alias>]` and run `zeroclaw auth login --model-provider gemini` (add `--profile <alias>` for named profiles or `--import <path>` to import existing credentials). Set `oauth_mode = "per_user_quota"` (default when `oauth_client_secret` is unset) with an allowlisted Desktop `oauth_client_id` to use Google's 30-day personal Google AI Ultra pilot via PKCE + RFC 9449 DPoP (`POST /v1beta/interactions:createPerUserQuota`); note Google's pilot Unpaid Services data terms. Leave `oauth_mode = "code_assist"` only for licensed Gemini Code Assist Standard/Enterprise accounts.
- **Gemini CLI** (retired): `[providers.models.gemini_cli.<alias>]` fails validation with migration guidance. Use `antigravity_cli` or `gemini` with an API key or `per_user_quota` OAuth instead; see [Gemini CLI](./catalog.md#gemini-cli-slot-gemini_cli-retired).
- **Antigravity CLI**: `[providers.models.antigravity_cli.<alias>]` runs `agy acp` (ACP over stdio). `auth_method` defaults to `gemini_api_key`, which sends the typed alias `api_key` only inside the ACP `authenticate` request; `agent_platform` uses Application Default Credentials; `oauth_business` is an explicit opt-in that reuses a Gemini Enterprise sign-in and is refused unless Antigravity reports a business tier; `oauth_personal` is refused because Google's terms do not permit personal sign-in inside third-party harnesses. Each alias gets an isolated Antigravity state directory, so a personal sign-in in `~/.gemini` is never reused. See [Antigravity CLI](./catalog.md#antigravity-cli-slot-antigravity_cli).
- **Grok Build CLI**: `[providers.models.grok_cli.<alias>]` shells out through the documented `grok agent stdio` ACP surface. The assembled prompt is JSON-RPC on stdin, never argv or a prompt file. Auth uses the CLI login cache by default. For API-key auth, either set the typed alias `api_key` (placed in the child's `XAI_API_KEY` at spawn) or export `XAI_API_KEY` into the daemon environment and add `env_passthrough = ["XAI_API_KEY"]` to the alias; configuring both is rejected. An existing absolute `working_directory` is required and defines both the child cwd and ACP session boundary. The child environment is cleared before spawn, and `env_passthrough` defaults to empty. Other provider-owned `XAI_*` names and all `GROK_*` names are rejected. ZeroClaw defaults to `--sandbox strict`, `--permission-mode dontAsk`, an empty built-in tool set, and fail-closed ACP permission responses. `extra_args` is the explicit per-alias opt-in for relaxing those controls. The bypass flags `--always-approve`, `--dangerously-skip-permissions`, `--yolo`, and `--permission-mode=bypassPermissions` make the headless ACP client select `allow_once`; other permission modes continue to select `reject_once`. ACP transport/model/session/cwd flags plus positional and short arguments are reserved; unknown value-taking long options use `--flag=value`. Alias `vision = true` only opts ZeroClaw into sending ACP image blocks; Grok still advertises `promptCapabilities.image = false` through 0.2.118 and does not reliably use the image content - leave unset for production; see [ACP vision / image input](./catalog.md#acp-vision--image-input-current-grok-build-behavior).
- **Qwen / MiniMax**: set `auth_mode = "o_auth"` on the alias entry plus the relevant `oauth_*` fields (see [env-vars → OAuth and CLI-path fields](../reference/env-vars.md#oauth-and-cli-path-fields)).

## OpenAI Astra setup

OpenAI's public API model ID is `gpt-6-astra`. The
[model guide](https://developers.openai.com/api/docs/guides/latest-model#gpt-6-astra)
requires the Responses API for tool calling and lists `temperature` among the
unsupported parameters. Configure the public API route on an `openai` alias
with an API key and an explicit Responses wire:

```toml
[providers.models.openai.astra_api]
api_key        = "op://platform/openai/api-key"
model          = "gpt-6-astra"
wire_api       = "responses"
vision         = true
context_window = 1050000
max_tokens     = 32000

[runtime]
reasoning_effort = "high"

[runtime_profiles.astra]
agentic             = true
max_tool_iterations = 12
max_history_messages = 80
max_context_tokens  = 200000

[agents.astra]
model_provider  = "openai.astra_api"
runtime_profile = "astra"
risk_profile    = "supervised"
```

The numeric values above are an intentional local budget, not a recommendation
to fill the model's advertised window. The provider entry records the endpoint
capability and output cap, while the runtime profile keeps a smaller estimated
input budget and bounds the tool loop. Adjust them for the workload and leave
output headroom. The fields have separate owners:

- `providers.models.openai.astra_api.context_window` records the model input
  window used by provider-aware budgeting.
- `providers.models.openai.astra_api.max_tokens` caps generated output; it is
  not an input-history limit.
- `runtime_profiles.astra.max_context_tokens` is ZeroClaw's estimated local
  trimming threshold. It may be smaller than `context_window`.
- `runtime_profiles.astra.max_tool_iterations` limits the agentic tool loop, while `max_history_messages` separately bounds retained complete user turns, including their tool exchanges. The channel sender cache retains its separate row-based limit.
- `runtime.reasoning_effort` is the global provider-facing reasoning level.
  ZeroClaw currently accepts `minimal`, `low`, `medium`, `high`, and `xhigh`.
  A runtime profile with `thinking.native_thinking = true` can override it
  per request, including mapping `max` to the model's highest supported
  effort. Literal global `max` validation remains separate:
  [#10705](https://github.com/zeroclaw-labs/zeroclaw/issues/10705).

Do not set provider `temperature` for Astra on the global/default path. That
path forwards a configured value. A successfully mapped profile reasoning
effort omits optional temperature when reasoning is enabled. Keep API
validation errors distinct from account, usage-tier, region, or backend access
restrictions.

`vision = true` is the operator's assertion that this exact model and endpoint
accept image input. The public
[Astra model specification](https://developers.openai.com/api/docs/models/gpt-6-astra)
currently lists image input, but verify the configured account and endpoint
before enabling it. Tool-result image serialization is a separate adapter boundary tracked in
[#9599](https://github.com/zeroclaw-labs/zeroclaw/issues/9599).

The Codex subscription route uses `requires_openai_auth = true` instead of an
API key and must use an exact model ID served by that backend. Public API
availability does not prove Codex-backend availability; follow the
[Codex subscription guide](./openai-codex-subscription.md#astra-on-the-codex-subscription-backend)
and test the account before routing production traffic.

The public API may support capabilities that ZeroClaw does not yet expose for
this adapter. Track reasoning-state continuity in
[#10706](https://github.com/zeroclaw-labs/zeroclaw/issues/10706), async function
tools in [#10704](https://github.com/zeroclaw-labs/zeroclaw/issues/10704),
active-response steering in
[#10708](https://github.com/zeroclaw-labs/zeroclaw/issues/10708), and
programmatic tool calling in
[#10707](https://github.com/zeroclaw-labs/zeroclaw/issues/10707). These are
proposals until their ZeroClaw implementations and provider routes are verified.

## Per-profile native reasoning effort (OpenAI)

Use the existing thinking configuration to select native effort per runtime
profile. No configuration migration is required:

```toml
[runtime_profiles.fast.thinking]
default_level = "low"
native_thinking = true

[runtime_profiles.deep.thinking]
default_level = "max"
native_thinking = true
```

Profiles can share the same `openai` provider alias and endpoint. With native
thinking enabled, the selected level overrides the global reasoning effort for
that request. Otherwise, the provider's existing global/default behavior stays
in effect. CLI turns use an inline directive when present, then the profile
default. Channels use an inline directive, then the session override, then the
profile default. Resetting a channel session restores its profile default.
Direct Agent/RPC turns use the profile default resolved
when the Agent is constructed. Recreate or reconnect existing Agent/RPC
sessions after changing those defaults. This does not add directives or session
overrides to that surface.

Mapping takes place after routing and fallback select the actual model:

| Profile level | Native effort |
| --- | --- |
| `off` | `none`, or the lowest supported effort |
| `minimal`, `low`, `medium`, `high` | Matching effort, otherwise the next supported higher effort, capped at the maximum |
| `max` | Highest supported effort |

All six levels propagate independently of token budgets. Existing prompt and
temperature selection, other providers' native budgets, and configuration
serialization retain their behavior. On OpenAI wire requests that successfully
map to enabled reasoning, the adapter omits optional temperature to avoid an
unsupported sampling parameter. Mapping to `none` preserves temperature.

This applies to the OpenAI family's Responses API, native Chat Completions and
Codex subscription route, including OpenAI aliases with endpoint overrides.
Responses sends `reasoning.effort`; Chat Completions sends `reasoning_effort`.
Azure, `custom`, other compatible providers and other vendors sharing these
adapters retain their existing behavior and raw-body override precedence.

Capabilities use exact verified model IDs and documented snapshots. Public API
sets come from the [OpenAI model documentation](https://developers.openai.com/api/docs/models);
the native Codex subscription endpoint discovers supported efforts from its
account-scoped model catalog. If catalog discovery is unavailable or the model
is absent, it uses the verified subscription sets from the
[official Codex catalog](https://github.com/openai/codex/blob/6aaf2a86b198bb0ee8f9d995e79155ad5c7f6357/codex-rs/models-manager/models.json).
Custom Codex endpoints use only the verified subscription sets. The public
and subscription sets can differ for the same model ID. Catalog entries with
no recognized fixed effort preserve the configured or default effort. Client
modes such as `ultra` and `persistent` are excluded from profile-level mapping. Chat Completions with tools maps only verified combinations.
For models such as GPT-5.4, GPT-5.5, and GPT-5.6 that limit Chat Completions
tools to `reasoning_effort = "none"`, this is the only mapped effort when
tools are present. Use `wire_api = "responses"` to combine tools and reasoning.
See the [OpenAI migration guide](https://developers.openai.com/api/docs/guides/migrate-to-responses#additional-differences).
On the public API, GPT-6.3 Astra, GPT-6.2 Astra, and GPT-6.2 Sol map `off`
to `low`. Use Responses for tool calling. See the
[OpenAI deployment checklist](https://developers.openai.com/api/docs/guides/deployment-checklist).
The GPT-6.3 Astra mapping uses fixed reasoning levels from the
[OpenAI model specification](https://developers.openai.com/api/docs/models/gpt-6.3-astra)
and the
[Codex model catalog](https://github.com/openai/codex/blob/1009efd55b938f3e7c7e04d2ca19e4e54b2d389d/codex-rs/models-manager/models.json).
Account access is still required independently of the capability mapping.

Unknown/non-reasoning models, undocumented suffixes and unsupported API/tool
combinations preserve global/default behavior. An INFO diagnostic reports
`requested_level`, selected provider/model, `effective_effort`, `outcome =
"unmapped"` and the reason. DEBUG diagnostics report exact/substituted mappings
and whether a configured global effort was overridden. Diagnostics contain an
endpoint-override boolean, never the endpoint URL or request content.

The level follows tool rounds, summaries, recovery and streaming requests.
Independent delegates use their target profile, including its native opt-out;
bounded delegates inherit the caller level, including background and parallel
workers. A live SOP step that switches agents uses the executing agent's profile
level and native-thinking setting. A step on the same agent keeps the caller's
level. Both keep the caller's native token budget.

Single-call delegates carry only the level through their existing
call path. They add no prompt, temperature or token-budget policy. Auxiliary
one-shot calls do not inherit the turn's native level. Direct Agent response
caching is bypassed for every explicit native override, including budgetless
levels, to prevent cross-profile reuse. This applies to direct Agent and RPC
turns even when the selected provider or model ignores the profile's native
thinking level. A turn that would otherwise hit the response cache can make
an extra provider request, increasing latency and potentially incurring
additional token charges.

For RPC and gateway WebSocket sessions, native Anthropic Messages requests
to Claude Sonnet 5.5 and Opus 5.5 also use the opted-in profile level.
ZeroClaw sends it as `output_config.effort`. The `off`, `minimal`, and
`low` levels use `low`, the lowest effort for these models. The
`medium`, `high`, and `max` levels map directly. These models do not
accept disabled thinking. See [Anthropic's effort guide](https://platform.claude.com/docs/en/build-with-claude/effort).

This mapping leaves the prompt prefix, sampling temperature, and thinking
block settings in their existing paths. Models outside this set retain
their existing request settings. When a buffered request includes a
server-side fallback outside this set, ZeroClaw leaves effort selection
to the existing provider policy because the request has one effort value
for all its candidates. Other routes, including gateway HTTP/SSE, ACP,
Matrix, CLI, cron, and delegation, keep their existing behavior.

Adding or changing top-level effort can invalidate existing Anthropic
prompt-cache entries even when the system prefix stays byte-identical.
Keep the level stable across cached turns where possible.

To roll back per-profile effort, set `native_thinking = false` on the affected
profile. This restores the global/default wire behavior without changing the
profile's configured level. Apply the change through the runtime's existing
reload or restart lifecycle, including recreating existing Agent/RPC sessions.
The same toggle controls existing native token budgets for other providers.
For a mixed-provider profile, revert the feature if those budgets must remain
enabled while restoring the previous OpenAI behavior.
Reverting the feature also requires reverting Rust
request-constructor updates described in the [custom-provider guide](./custom.md#rust-request-construction).

## Container-friendly overrides

When ZeroClaw runs inside a container and a provider is on the host (e.g. Ollama), set `uri` to a host-reachable address. The generic env-override mechanism (`ZEROCLAW_<dotted_path_with_double_underscores>=<value>`) can set the same field at runtime without editing config:

{{#env-var container}}

The `__` is the path separator; the example above sets `providers.models.ollama.home.uri`. See [Environment variables](../reference/env-vars.md) for the full grammar.

## Per-model vision capability

Use `vision` when a provider family can serve both multimodal and text-only
models. The value belongs to the provider alias, so routing and fallback paths
resolve it together with that alias's endpoint, credentials, and model:

```toml
[providers.models.openai.vision]
model = "gpt-4o"
wire_api = "responses"
vision = true

[providers.models.llamacpp.text]
model = "qwen3-4b"
vision = false
```

Leaving `vision` unset preserves the provider family's built-in default. For
OpenAI Responses aliases, set `vision = true` for models that accept image
input; this opt-in keeps text-only Responses models from receiving image
payloads accidentally.

Setting `vision = true` is an explicit operator assertion that the selected
alias accepts image input. It changes image routing: ZeroClaw keeps image
attachments on that alias instead of treating it as text-only or routing them
to `multimodal.vision_model_provider`. Set it only for a tested provider and
model combination. For `grok_cli`, the same field only controls whether
ZeroClaw **sends** ACP image blocks; it does not rewrite Grok's
`promptCapabilities.image` advertise (still `false` through 0.2.118) and does
not make the CLI reliably describe the image. See
[ACP vision / image input](./catalog.md#acp-vision--image-input-current-grok-build-behavior).

When `[multimodal] vision_model_provider` names a dotted provider alias, its
`model` is used automatically. An explicit `[multimodal] vision_model` takes
precedence over the alias model; if neither is set, the primary turn model is
used for backward compatibility.

## Native thinking display (Anthropic)

Set `display` in `[runtime_profiles.<profile>.thinking]` to control how
Anthropic extended thinking is delivered. Select that profile with
`runtime_profile` in the agent's `[agents.<alias>]` table. The display
setting applies when `native_thinking = true` and the selected thinking
level has a native token budget (`high` or `max`). Accepted values:

- `off` (default): no `display` field is sent; requests are byte-identical
  to earlier ZeroClaw versions and thinking requests use the non-streaming
  fallback.
- `omitted`: Anthropic omits thinking text from the response; blocks arrive
  signature-only (empty `thinking`, required signature), keeping replay
  intact while minimizing visible reasoning.
- `updates`: the request carries the
  `thinking-display-updates-2026-08-18` beta and uses the streaming
  response path. Readable thinking progress is surfaced live while the
  model works; the signed reasoning payload is retained separately for
  history replay and never shown.
- `summarized`: same streaming behavior, requesting summarized thinking. On
  Claude Opus 5.6 and Sonnet 5.6 each summary arrives only after the reasoning
  in its block has ended.
- `titles`: short status lines that say what Claude is working on, streamed
  while it thinks, in place of the summary. The request carries the
  `thinking-display-titles-2026-12-01` beta instead. A block can have no title,
  and requests that do not stream behave like `omitted`. See
  [Thinking titles](https://platform.claude.com/docs/en/build-with-claude/thinking/titles).

```toml
[runtime_profiles.deep.thinking]
default_level = "high"
native_thinking = true
display = "updates"
```

Set `runtime_profile = "deep"` in an existing agent entry to use this
example. If the agent already selects a runtime profile, put the
thinking settings in that profile instead.

`omitted`, `updates`, and `summarized` require an Anthropic account enrolled in
the `thinking-display-updates` beta; without enrollment the API rejects the
request. Set `display = "off"` (or remove the field) to return to the
previous wire behavior.

## Per-turn reasoning effort (OpenAI-style providers)

`runtime.reasoning_effort` fixes one effort for every request. With
`native_thinking = true`, a turn whose thinking level differs from
`default_level` also sends a matching effort to the `openai` Responses,
Azure OpenAI, OpenAI-compatible, and Codex subscription providers. A turn
gets a different level from an inline `/think:<level>` directive, a
`/thinking <level>` session override, or a delegate agent's own thinking
config.

| Thinking level   | Reasoning effort |
|------------------|------------------|
| `off`, `minimal` | `minimal`        |
| `low`            | `low`            |
| `medium`         | `medium`         |
| `high`           | `high`           |
| `max`            | `xhigh`          |

```toml
[runtime]
reasoning_effort = "medium"

[runtime_profiles.default.thinking]
default_level = "medium"
native_thinking = true
```

With this profile, `/think:max` sends `xhigh` for that turn on the Azure
OpenAI, OpenAI-compatible, and Codex subscription providers, and turns at
`medium` send the configured `runtime.reasoning_effort` unchanged. Requests
from configs without `native_thinking` are unchanged on those providers.

The native `openai` Responses provider is different: it already maps the
turn's thinking level, including `default_level`, through its model
profile. A default-level turn can therefore replace `runtime.reasoning_effort`
with the profile's effort for that level; for example, `default_level = "medium"`
sends `medium` even when `runtime.reasoning_effort = "high"`.

The per-turn effort is fitted to the model: only GPT-5 base models keep
`minimal` (others get `low`), and only GPT-5.2 and later or `*-codex-max`
models keep `xhigh` (others get `high`). `gpt-5.1-codex-mini` accepts only
`medium` and `high`, so lower efforts become `medium`; `gpt-5-pro` accepts
only `high`, and the GPT-5.2 and later Pro models start at `medium`, so
lower efforts become `medium`. The Codex provider applies the same model
bounds for its subscription models. A per-turn
effort is only sent to OpenAI reasoning models (o-series and GPT-5, except
`gpt-5*-chat-latest`); other models keep the configured effort, and
OpenAI-compatible providers with `reasoning_effort_passthrough` forward it
to any model.

## Prompt cache passthrough (chat-completions gateways)

`cache_passthrough = true` on a chat-completions provider alias opts its
requests into Anthropic prompt caching. Use it on gateways that translate
Chat Completions into the Anthropic Messages API (LiteLLM, TrueFoundry,
and similar); the native Anthropic family already caches by default and
ignores this field.

Before reaching for this flag, check whether the gateway also exposes an
Anthropic Messages endpoint. If it does, point a
`[providers.models.anthropic.<alias>]` entry at it with `uri` and skip the
passthrough entirely; the native provider places its own breakpoints.
`cache_passthrough` is for gateways that offer only the Chat Completions
surface.

With the flag on, requests gain at most two `cache_control` breakpoints:
one on the system prompt, and one rolling breakpoint on the last message
once the conversation has more than one non-system message, the same gate
the native Anthropic provider applies. On a message that ends with an
image, the rolling breakpoint sits on the message's last text block; the
image is covered by the following turn. With
`merge_system_into_user` the system role never reaches the wire, so the
merged first user message (or the synthetic user carrying the system text)
carries the system-equivalent breakpoint instead. Only breakpoint-carrying
messages change serialization.

The flag also scopes to the structured request paths: agent turns, tool
calls, and structured streaming. The text-only helpers (`chat_with_system`,
`chat_with_history`, the legacy chunk-stream APIs) deliberately emit no
breakpoints even with the flag on, because their responses drop token usage
entirely; a premium cache write they triggered could never show up in
accounting. On those helpers the flag is inert, which also means fallback
re-entries that route through them send unmarked requests. With the flag
off (the default), request bodies are byte-identical to previous versions.

```toml
[providers.models.custom.claude-via-gateway]
uri = "https://<gateway-host>/v1"
model = "<anthropic-routed model>"
api_key = "op://platform/gateway/api-key"
cache_passthrough = true
```

Requirements and caveats:

- **Gateway support is required.** The breakpoint reaches Anthropic only
  when the gateway forwards block-form content with `cache_control` into
  the native Messages API. Routes that proxy the OpenAI API proper ignore
  the field. A non-Anthropic-routed model behind the same gateway does not
  fail loudly: the field is accepted and dropped, and the gateway may still
  meter cache-write tokens on that route in its own usage accounting. Give
  Anthropic-routed models a dedicated alias instead of enabling the flag on
  a mixed entry.
- **Size and TTL.** Anthropic caches only prefixes of at least 1024 tokens
  (2048 on some smaller models), and entries expire after roughly five
  minutes, refreshed on each read. Short or infrequent conversations see
  no benefit. The lifetime is configurable per provider with `cache_ttl`;
  see [Choosing a 1h cache lifetime](#choosing-a-1h-cache-lifetime).
- **Writes bill at a premium.** Tokens written to the cache are billed at
  a premium over the input price; the observed route bills the 5-minute
  default's writes at 1.25x. Writes under the 1h lifetime may bill at a
  different rate; see [Choosing a 1h cache lifetime](#choosing-a-1h-cache-lifetime)
  for the planning figure. Reads come back at a large discount. A route
  that writes the cache on every request without ever reading it costs
  more than no caching at all.
- **Qualify the exact route first.** A gateway exposes many model aliases
  to the same upstream account, and an alias that accepts and bills cache
  writes can still never serve cache reads. Before relying on the flag in
  production, send one flagged request and check the usage reports
  `cache_creation_input_tokens > 0`; then immediately repeat the
  byte-identical request and check for `cache_read_input_tokens > 0`.
  Cache creation alone is not evidence that caching works. Re-run the pair
  after any model-alias or gateway-route change.
- **Usage reporting.** When the gateway forwards the Anthropic-shaped
  usage counters, `cache_read_input_tokens` fills the cached-input figure
  in token usage and cost reporting, and `cache_creation_input_tokens` is
  written to the debug log with counts only. A response that reports zero
  cache reads keeps the cached figure at zero rather than substituting the
  OpenAI-shaped counter. This accounting covers the structured paths only,
  which is exactly why the helpers without usage capture stay inert above.
- **Tool definitions are not separately marked.** The native Anthropic
  provider additionally marks the last tool definition, which covers
  tool-schema tokens when no system prompt exists. This flag does not mark
  tool definitions; requests with tools but no system prompt cache only the
  rolling message breakpoint. The live gateway qualification showed that
  with a system prompt present, tool-schema tokens sit inside the cached
  prefix anyway.

## Choosing a 1h cache lifetime

`cache_ttl = "1h"` requests a one-hour lifetime for the cache entries this
provider's markers create instead of the default five minutes. Use it when
conversations regularly resume more than five minutes after the previous
request: every resumed turn pays a full-price cache rewrite for a prefix a
longer lifetime would have kept alive.

The break-even arithmetic, with P the base input price of the prefix: a
5m cache write costs 1.25P and a 1h write costs 2P, so choosing the 1h
lifetime costs 0.75P more per cache write (a hit refreshes the entry, so
the premium is paid on each write, not per hour). Each expiry the longer
lifetime avoids saves 1.25P minus the 0.1P read, about 1.15P. For a
140k-token prefix at a $10/M input rate, P is $1.40: about $1.05 of
extra write premium per 1h write, about $1.61 saved per avoided expiry,
so the first avoided pause nets roughly $0.56 and every pause after that
nets the full $1.61. The saving is bounded: it exists for a prefix reused
after a gap longer than five minutes and shorter than one hour, and a
gap past the hour pays the 2x write again with no saving. On top of the
write premium, the 1h lifetime adds a small cost on every appended tail:
a few thousand tokens times 0.75 times the input rate, two to three
cents per turn for a few-thousand-token tail at that rate. (The 0.1x
read rate is the common figure; some models differ, so check Anthropic's
prompt-caching pricing table for the model in question.) Conversations
that pause between five minutes and an hour favor `"1h"`; conversations
that stay active, end quickly, or pause past the hour favor the default.

Plan against Anthropic's nominal 2x cache-write price. A gateway in front
of the API may bill 1h writes at its own rate. The ledger prices cache
writes at the configured or live `cache_write_per_mtok` rate when one is
present, and at the plain input rate when only the catalog fallback
applies (the catalog carries no write rate). `cache_ttl` does not select
a write rate: an operator who moves an entry to `"1h"` should set the
provider's write rate to match what the route actually charges.

Two caveats from live route qualification: survival past five minutes was
demonstrated twice, at six and forty-nine minutes; a full one-hour
lifetime was not measured. And one TTL applies to every marker this
implementation generates: the native Anthropic provider's system, tool,
and rolling-message markers and the compatible passthrough breakpoints
all carry the configured lifetime. Operator-supplied `cache_control`
(through `provider_extra` body fields or raw tool JSON) sits outside
that guarantee, and any mixed lifetimes in one request must satisfy
Anthropic's ordering rule (a 1h marker before a 5m one).

```toml
[providers.models.custom.claude-via-gateway]
uri = "https://<gateway-host>/v1"
model = "<anthropic-routed model>"
api_key = "op://platform/gateway/api-key"
cache_passthrough = true
cache_ttl = "1h"
```

On a native Anthropic entry the same key works without `cache_passthrough`:

```toml
[providers.models.anthropic.direct]
model = "claude-sonnet-4-5"
cache_ttl = "1h"
```

### Turning the markers off

`cache_ttl = "off"` places no cache breakpoints at all. A prefix that is
never reused has no cache read to amortise the write premium, so marking
it only adds cost: every request pays the 1.25x write for an entry that
expires unread. That is the case for a workload whose every call carries
a fresh prefix, and for a route where the gateway applies its own caching.
`off` suppresses the native system, tool, and rolling-message markers and
the compatible passthrough breakpoints alike. It does not touch
operator-supplied `cache_control` (through `provider_extra` body fields or
raw tool JSON), since this setting governs only the markers this
implementation places.

```toml
[providers.models.anthropic.direct]
model = "claude-sonnet-4-5"
cache_ttl = "off"
```

### Bedrock and gateway translation

Two observations from a Bedrock deployment reached through a LiteLLM
gateway (the shape of the gateway example above):

- LiteLLM passes the `ttl` field through to Bedrock unchanged: the request
  Bedrock receives carries the same `cache_control` object the provider
  emitted. A gateway that rewrites or drops the field falls back to the
  five-minute default without saying so, so confirm the translated request
  when qualifying a route.
- The one-hour window refreshes on a read rather than counting from the
  write. In one measurement a cache read landed 76 minutes after the write
  that created the entry, which a window fixed at the write could not have
  served. A hit extends the entry's life, which is what makes the
  break-even arithmetic above hold for a conversation that keeps resuming.

## Image input limits

`[multimodal]` bounds every image that enters the request pipeline, whatever its
source: channel attachments, the attachments a tool declares, and the web
dashboard upload.

```toml
[multimodal]
max_image_size_mb = 20   # per image, decoded bytes (default: 20, clamped to 1-20)
max_images        = 4    # most images kept per request (default: 4, clamped to 1-16)
```

`max_image_size_mb` is measured before base64 encoding, so the encoded payload
reaching the provider is about a third larger. The 20 MiB ceiling is the lowest
common per-image or per-request bound across the supported vision APIs, and
images are buffered whole, so it also bounds gateway memory per upload. Lower
the value to cap per-turn upload cost.

Providers apply their own limits on top of this setting. Anthropic refuses a
single image over 10 MB base64-encoded, about 7.5 MiB decoded, and its client
enforces that regardless of what `max_image_size_mb` allows. Model context cost
does not track bytes: providers rasterize images and bill by pixel dimensions,
so a large file and a small one at the same resolution cost roughly the same.

`max_images` counts every image still in the conversation, not only new ones,
so a long session reaches it. Past the limit, the oldest images are removed in
one batch, down to half the limit rounded up (4 to 2, 16 to 8), and the count
then grows back to the limit before the next batch. Removing an image changes
an earlier message, so a provider's prompt cache is rebuilt from that message
on; batching means that happens once every `max_images / 2 + 1` new images
rather than on every one. Right after a batch the model sees fewer older images
than the limit allows. Raise the limit for screenshot-heavy sessions.

## Per-family knobs: worked examples

### Ollama

Ollama defaults to the local endpoint, so a local alias only needs the model name:

```toml
[providers.models.ollama.local]
model = "llama3.1"
```

Set `uri` when ZeroClaw is not running on the same host as Ollama:

```toml
[providers.models.ollama.host]
model = "llama3.1"
uri = "http://host.docker.internal:11434"
```

Ollama-specific optional fields are `num_ctx`, `num_predict`, and `temperature_override`.

### Hailo-Ollama

Hailo-Ollama uses a separate `hailo_ollama` slot because its native API needs
stricter request shaping than ordinary Ollama. A local instance defaults to
`http://localhost:8000`; model discovery reads its live `/api/tags` response.

```toml
[providers.models.hailo_ollama.edge]
model = "qwen3:1.7b"
context_window = 2048
max_tokens = 256
timeout_secs = 90
queue_timeout_secs = 30
```

Set `uri` to the Hailo-Ollama base URL when it runs on another host. The URL
must use `http` or `https` and must not contain credentials, a query, or a
fragment. An alias `api_key` is sent as a Bearer `Authorization` header, and
`extra_headers` are forwarded to both native chat and catalog requests. Do not
configure both `api_key` and an explicit `Authorization` extra header: ZeroClaw
rejects that ambiguous credential combination. It serializes generation to one
active request per normalized endpoint, even when multiple aliases target that
endpoint, and rejects queued work after `queue_timeout_secs`.

For a non-loopback endpoint, plain `http` sends prompts and responses without
transport encryption or authentication; use `https` when the network is not a
trusted isolated link. The provider accepts plain HTTP for local and explicitly
trusted LAN deployments because Hailo-Ollama's native endpoint has no
authentication contract.

Hailo-Ollama rejects transport options it cannot honor rather than silently
ignoring them. In particular, `tls_ca_cert_path`, `think=true`, `vision=true`,
call-level native `thinking`, `provider_extra`, `api_path`, `wire_api`, and
`chat_template_kwargs` are not supported. Set `native_tools = false` (or leave
it unset).

If an accepted request reaches its HTTP timeout or ends with another post-connect
transport failure, ZeroClaw quarantines that endpoint for the rest of the process
because Hailo may still be generating after the client disconnects. Confirm the
backend is idle (restart it if necessary), then restart ZeroClaw to clear the
quarantine. A connection-establishment failure does not quarantine the endpoint.

For native-backend compatibility, ZeroClaw omits unsupported `think` and `num_ctx` wire fields rather than claiming to control them. The native service parses each decoded message as structured-prompt JSON a second time, so ZeroClaw escapes both literal backslashes and CR/LF/tab controls in the API value to preserve their original meaning through that parse. `context_window` controls ZeroClaw's best-effort local history budgeting. Omit it to avoid a provider-wide context assumption; configure a positive value to enable local budgeting. Explicit zero is rejected by the shared configuration doctor. It is deliberately not sent to Hailo-Ollama. Call-level native thinking requests are rejected before any backend request. Responses must be a completed non-streaming response (`done=true`), and an empty completed response is treated as an error. A low `context_window` drops complete older user-anchored turns using the configured best-effort aggregate budget. System instructions are folded into the first retained user message before that check. When a nonzero `context_window` is configured, if the newest complete turn alone then exceeds the configured budget, the request fails locally before transport instead of dropping that turn or substituting a synthetic prompt. When `context_window` is omitted, no provider-wide local budget is applied. There is no provider-wide character or message-count cap; the native HEF/runtime remains the authority for the actual supported context capacity.

If the native response has no visible content but does contain non-empty
internal reasoning, the provider uses that field as a last-resort ordinary-text
fallback for compatibility with models that put their only output there. It
does not expose a separate reasoning channel, and callers should not treat this
fallback as evidence that extended thinking is supported.

Native tool calling, streaming, and vision are not advertised. Because the
Hailo-Ollama 0.5.1 chat DTO has no image field, `vision=true` is rejected rather
than overriding that text-only capability; configure a separate vision-capable
provider instead.
Prompt-guided tool calls and results remain available as plain text history when
the complete injected tool protocol fits in the bounded first message; ZeroClaw
rejects an oversized protocol instead of sending truncated tool instructions.

### Azure OpenAI

Azure OpenAI computes its endpoint from the typed Azure fields:

```toml
[providers.models.azure.work]
api_key = "op://platform/azure-openai/api-key"
model = "gpt-4o"
resource = "example-resource"
deployment = "gpt-4o-prod"
api_version = "2024-10-21"
```

Set `auth_method` per alias. Existing aliases default to `api_key`. To use
Microsoft Entra ID, grant the selected identity the **Cognitive Services OpenAI
User** role on the Azure OpenAI resource and omit `api_key`.

```toml
[providers.models.azure.workload]
auth_method = "workload_identity"
model = "gpt-4o"
resource = "example-resource"
deployment = "gpt-4o-prod"
api_version = "2024-10-21"
```

| Method | Setup |
| --- | --- |
| `managed_identity` | Enable managed identity on App Service, Azure Functions, or an Azure VM. App Service and Functions use the platform-provided `IDENTITY_ENDPOINT` and `IDENTITY_HEADER`. VMs use IMDS. Set `managed_identity_client_id` for a user-assigned identity. Metadata requests connect directly even when a proxy is configured. |
| `workload_identity` | Configure federation and provide `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, and `AZURE_FEDERATED_TOKEN_FILE`. Optionally set `AZURE_AUTHORITY_HOST` to an HTTPS origin. ZeroClaw rereads the projected assertion on each token exchange and uses the configured Azure provider proxy for the exchange. |
| `azure_cli` | Install Azure CLI 2.54.0 or later and run `az login` as the user running ZeroClaw. This mode is intended for local development. |

Quickstart accepts the same auth methods and Azure deployment settings.
Identity aliases can also appear in a provider's `fallback` list. ZeroClaw
requests Cognitive Services tokens, keeps them in memory per alias, and starts
refreshing them about five minutes before expiry. To switch back to API-key
authentication, set `auth_method = "api_key"`, configure `api_key`, and remove
`managed_identity_client_id` if present.

### Amazon Bedrock

Bedrock needs an alias with a model; endpoint region currently comes from the Bedrock auth environment/profile path:

```toml
[providers.models.bedrock.work]
model = "anthropic.claude-sonnet-4-6"
```

The Bedrock provider uses the credential paths implemented in `crates/zeroclaw-providers/src/bedrock.rs`:

1. `api_key` on the Bedrock alias, or `BEDROCK_API_KEY`, uses Bedrock bearer-token auth and takes precedence over SigV4 credentials.
2. `AWS_ACCESS_KEY_ID` plus `AWS_SECRET_ACCESS_KEY` uses SigV4. `AWS_SESSION_TOKEN` is optional. `AWS_REGION` or `AWS_DEFAULT_REGION` selects the signing region and falls back to `us-east-1`.
3. `credential_process` in the active profile from `~/.aws/config`, or from `AWS_CONFIG_FILE`, uses SigV4. `AWS_PROFILE` selects the profile and defaults to `default`.
4. EC2 IMDSv2 instance credentials are the final SigV4 fallback. Set `AWS_EC2_METADATA_DISABLED=true` to skip this fallback before it makes any network request; the value is trimmed and compared case-insensitively. This does not disable the earlier credential sources.

The config schema additionally defines a `providers.models.bedrock.<alias>.region`
field, but the current implementation does not read it. The endpoint region is
always resolved from the AWS credential chain (environment variables,
`credential_process`, or IMDS) as described above.

A normal static profile in `~/.aws/credentials` is not read by the current Bedrock implementation. `~/.zeroclaw/secrets` only stores ZeroClaw config secrets such as an alias `api_key`; it does not export `AWS_*` variables for the provider.

To reuse an AWS CLI profile through the implemented profile path, put a `credential_process` in `~/.aws/config`:

```ini
[profile zeroclaw-bedrock]
credential_process = /usr/bin/aws configure export-credentials --profile my-existing-profile
region = us-east-1
```

`/usr/bin/aws` is the default path on Debian and Ubuntu. On other systems,
use the absolute path from `command -v aws`.

Then run ZeroClaw with `AWS_PROFILE=zeroclaw-bedrock`. For a systemd user service, see [Service management](../setup/service.md#environment-overrides-systemd).

### Multi-region (Moonshot / Qwen / GLM / MiniMax / ...)

One type per family; pick the region via the typed `endpoint` field on the alias entry.

### Custom OpenAI-compatible endpoint

The `custom` slot requires `uri`. See [Custom providers](./custom.md).

## Picking which provider an agent uses

Agents reference a provider by dotted alias. Provider entries on their own do nothing.

`risk_profile` and `runtime_profile` reference independent alias maps, so their names need not match (`runtime_profile` is also optional). `Config::validate()` fails loud at startup if `model_provider` doesn't resolve to a configured `[providers.models.<type>.<alias>]` entry, or if `risk_profile` doesn't resolve to a configured `[risk_profiles.<alias>]` entry.

For multiple agents pointing at different providers, see [Routing](./routing.md).

## Single-tool-round support

The agent runtime profile's `single_tool_rounds` setting is default-off. See [Single-tool rounds](../agents/internals.md#single-tool-rounds) for configuration, accounting, and rollback behavior. It requests one call per response only when the actual model route and every reachable fallback honor a native control.

| Configured provider path | Native control | Support |
| --- | --- | --- |
| `openai`, API-key auth, official OpenAI endpoint, chat-completions or Responses wire | `parallel_tool_calls: false` | Supported |
| `anthropic`, official Anthropic endpoint | `tool_choice.disable_parallel_tool_use: true` | Supported |
| Custom or compatible endpoints, OVH, Codex subscription auth, and other adapters | No verified control | Batch with a visible limitation notice |

Responses and Anthropic send the control in streaming and non-streaming requests. OpenAI chat-completions uses its existing non-streaming implementation, including when a router projects that response as stream events. Requests without tools keep their existing wire shape. Sharing an adapter with a supported provider does not establish support for another endpoint. A mixed fallback chain stays batch even if its primary provider supports the control.

## Fallback on failure

When a request to a provider fails after exhausting its retries (provider down,
key rate-limited, model unavailable), the alias can fall over to alternatives
you declare on the alias entry. Two independent, ordered axes:

- **`fallback_models`**: alternate model IDs tried on *this* provider, using the
  same endpoint, key, and headers. Only the model identifier changes. Use it when
  a provider serves a backup model (a smaller or older variant) that should be
  tried before leaving the provider entirely.
- **`fallback`**: an ordered list of *other* provider aliases (dotted
  `<type>.<alias>` references into `[providers.models]`). Each fallback alias
  resolves with **its own** credentials, endpoint, and model, a fallback never
  inherits the failing alias's key.

### Order of attempts

The walk is depth-first: an alias's entire model list is exhausted before leaving
it, then each `fallback` alias is descended in turn, applying that alias's own
`fallback_models` and `fallback` recursively. Suppose `anthropic.prod` serves
`claude-sonnet-4-5`, lists `claude-haiku-4-5` in its `fallback_models`, and
names `openai.backup` (serving `gpt-4.1`) in its `fallback`. The attempt order
is then:

```
anthropic.prod/claude-sonnet-4-5
  -> anthropic.prod/claude-haiku-4-5
  -> openai.backup/gpt-4.1
  -> (request fails)
```

Fallback aliases can themselves declare `fallback`, so the chain is as long as
your config makes it, up to a maximum depth of **3 aliases**. A chain that loops
back on itself (`a` -> `b` -> `a`) is detected and the cycle edge is pruned, and
an acyclic chain deeper than the limit has its remaining links pruned; neither
ever loops, hangs, or overflows the stack.

### Misconfiguration

A `fallback` entry that names an alias which is not configured, one that closes a
cycle, or a chain that exceeds the maximum depth is **non-fatal**:
`Config::validate()` still succeeds, the offending edge is skipped at runtime, and
the issue is surfaced as a validation warning (`dangling_fallback_ref` /
`fallback_cycle` / `max_fallback_depth_exceeded`) on the CLI and in the dashboard.
A `fallback_models` entry that is blank or duplicates the alias's primary `model`
is likewise skipped at runtime and surfaced (`empty_fallback_model` /
`fallback_model_duplicates_primary`). A bad fallback link degrades gracefully, it
never prevents the agent from running.

### Anthropic refusals and fallback

Native Anthropic requests can come back as a *refusal*: an HTTP 200 whose
`stop_reason` is `"refusal"`, emitted by Fable's safety classifiers rather than
a normal completion. ZeroClaw treats a refusal as a typed error so fallback can
recover it two ways:

- **Client-side** (`fallback_models`, above): the refusal surfaces as an error,
  and ZeroClaw advances to the next model or alias just as it does for any other
  provider failure, so the reply comes from a different model.
- **Server-side** (`server_fallback_models` on
  `[providers.models.anthropic.<alias>]`): Anthropic retries the refused request
  against a listed model on its side, in a single non-streaming call. Entries
  must name permitted fallback targets, for example mapping `claude-fable-5` to
  `claude-opus-4-8`.

When the fallback metadata identifies a switch, the delivered reply carries a
short footer naming the requested and served models. In the web dashboard chat
the same switch surfaces as an inline notice just before the answer, showing
only the requested and served model names. When an ordinary provider failure
already moved the request to a client-side fallback before Anthropic switched
models on its side, the reply keeps the ordinary fallback notice as well. A
handoff without an `iterations` breakdown does not produce a server-side
fallback notice.

For non-streaming structured chat responses that include a per-attempt usage
breakdown, accounting can report each model's tokens separately.

Before relying on daily or monthly cost limits, check the rates for every
model ID Anthropic reports, including fallback models. A rate for the
requested model alone may leave fallback usage unpriced. Unpriced tokens
do not increase the dollar totals used by these limits. If a rate is
missing, add it under `[cost.rates.providers.models.anthropic.<resource>]`
using the reported model ID as the resource. See
[pricing at request time](../ops/cost-tracking.md#pricing-at-request-time).

A direct refusal without a server-side handoff or usage breakdown keeps
the model's normal pricing. For a structured, non-streaming server-side
fallback, tokens from an attributed refusal known to be unbilled count
toward token totals but have zero cost. If the evidence does not establish
whether that fallback refusal is billed, its usage remains unpriced.
Classification uses the refusal category and evidence of output. Anthropic
defines the billing categories and can change them.
String-only provider entrypoints do not record that breakdown. In a recognized
breakdown, the returned attempt is attributed using its iteration's model, or
the response's model when the iteration omits it. Conflicting model IDs leave
the attempt unattributed. An unrecognized or ambiguous breakdown, including an
explicitly empty `usage.iterations` array, retains only the top-level observation
without model attribution. Usage with no established model is labeled
`(unattributed)` in the accounting report and is not priced.
Because its cost is unknown, that usage does not increase the ordinary daily
or monthly dollar totals used by cost limits.
The ordinary ledger retains a declined attempt's usable input and output
lower bounds even when its usage is incomplete. Attempts without both usable
counts are omitted. For an accepted response, a coherent terminal iteration
can supply a stronger usage observation without changing the raw response or
making incomplete accounting complete. Otherwise the accepted row uses the
top-level observation. In an otherwise decodable, recognized breakdown, a malformed counter
or model value in one entry does not discard valid entries. A structurally
malformed response can fail to decode without retaining its usage. If a response
shows a handoff without a per-attempt breakdown, only the returned attempt's
usage is known. If there are more handoffs than earlier entries, the
reported usage is a lower bound. Missing usage remains unknown in both
cases. Consumers requiring complete accounting must stop on such reports.
Context limits remain those of the configured route, and
reported tokens are not an invoice. When `usage.iterations` is absent and there
is no handoff block, accounting retains the requested route identity. A
sticky-routed response missing both cannot be distinguished from an ordinary
single-model response.

Streaming has a limit: a refusal that arrives after streamed output has begun
keeps the existing interrupted-reply behavior; fallback applies only to refusals
detected before output starts.

OpenAI-compatible and Responses wires cannot carry Anthropic's native
refusal/fallback metadata; route Anthropic models through
`[providers.models.anthropic.<alias>]` to get this behavior.

## See also

- [Overview](./overview.md)
- [Provider catalog](./catalog.md): concrete config example for every family
- [Streaming](./streaming.md)
- [Routing](./routing.md)
- [Custom providers](./custom.md)

# Custom Providers

Three ways to add a provider ZeroClaw doesn't ship with:

1. **Use the `custom` slot.** For any OpenAI-compatible endpoint not covered by an existing canonical slot.
2. **Use the first-class local-server slots** (`lmstudio`, `llamacpp`, `sglang`, `vllm`, `osaurus`, `litellm`). Thin wrappers with sensible defaults.
3. **Implement the `ModelProvider` trait** in Rust. For anything that's not OpenAI-compatible.

## OpenAI-compatible endpoint: use the `custom` slot

If the service speaks OpenAI chat-completions, this is a config-only change. The `custom` slot requires `uri` (the family's endpoint enum has no default); reference it from an agent's `model_provider`.

This is the same `OpenAiCompatibleModelProvider` runtime impl used by `groq`, `mistral`, `xai`, and every other vendor with its own canonical slot in the [catalog](./catalog.md). The difference is which family slot you use: `custom` is the catch-all for endpoints not represented by a vendor slot.

Custom OpenAI-compatible endpoints default to native tool calling, whether referenced as a `custom.<alias>` entry or as a bare `custom:<url>`. If a gateway rejects `tools`, `tool_choice`, or function-calling fields, the turn retries once with prompt-guided tools and logs a warning. To skip the failing native request entirely, set `native_tools = false` on `[providers.models.custom.<alias>]`; a bare `custom:<url>` has no entry to carry that setting, so define an alias with the same `uri` and reference it instead.

Gateways that cannot accept image-bearing tool results are handled by default: `tool_result_image_policy` defaults to `"relocate"`, which moves the declared image out of the tool result into a following user message such gateways accept, so a vision model still sees it with no extra config. Override it only for different handling: `"image_url"` keeps the image inside the tool message (for gateways that accept it), or `"omit"` drops those payloads while retaining the surrounding tool text. Tool images are declared in an `attachments` array on the native tool-result carrier, so omitting them never edits the result text. This policy governs the native `role = "tool"` carrier's `attachments` array only; prompt-mode tool results (the count-line carrier delivered in a user message) resolve their declared images through a separate path and are unaffected by the setting. To opt into `omit`:

```toml
[providers.models.custom.gateway]
uri = "https://gateway.example.com/v1"
model = "my-model"
tool_result_image_policy = "omit"
```

### Example: Rapid-MLX on Apple Silicon

[Rapid-MLX](https://github.com/raullenchai/Rapid-MLX) serves MLX models on Apple Silicon Macs behind an OpenAI-compatible API, so it uses the `custom` slot. Start the server:

<div class="os-tabs-src">

#### sh

```sh
rapid-mlx serve qwen3.5-4b-4bit --port 8000
```

</div>

Then point a `custom` alias at it and reference that alias from an agent's `model_provider` (here `custom.rapidmlx`). No API key is needed for the default localhost server:

```toml
[providers.models.custom.rapidmlx]
uri = "http://127.0.0.1:8000/v1"
model = "qwen3.5-4b-4bit"
```

### Native tool calling

This section applies to `custom` aliases on the **chat-completions** wire (`wire_api` unset or `"chat_completions"`). The `custom` slot defaults to **native** tool calling: the request carries OpenAI `tools`, and tool results are replayed as native `role = "tool"` messages. A gateway that rejects `tools`, `tool_choice`, or function-calling fields is detected; the turn retries once with prompt-guided tools and logs a warning. To skip the failing native request entirely, opt out per alias:

```toml
[providers.models.custom.gateway]
uri = "https://gateway.example.com/v1"
model = "my-model"
native_tools = false
```

With `native_tools = false` ZeroClaw describes the tools in the system prompt and parses the model's `<tool_call>` XML from the reply instead of sending OpenAI `tools` in the request. Do not force `runtime_profiles.<profile>.tool_dispatcher = "native"` on a chat-completions alias that sets `native_tools = false`: the dispatcher then expects native tool calls that the request never carries.

A `custom` alias with `wire_api = "responses"` is not affected by any of the above. The factory selects the Responses provider before `native_tools` is consulted, so the alias ignores `native_tools` and retains native tool support; setting `native_tools = false` does not disable that support.

### Connection warmup

OpenAI-compatible providers warm the connection with `GET {base_url}/models`, using the same authentication and HTTP client settings as model listing.
The probe consumes the response body and accepts non-success HTTP status codes, so a service without a models endpoint can still start.
Chat-completion requests continue to use POST; warmup does not invoke inference or require a model catalog.

### Recipe: Tsubasa (Chat Completions)

Tsubasa exposes an OpenAI-compatible Chat Completions API through the `custom` slot. The [Tsubasa integration catalog](https://github.com/PalmAndWand/tsubasa-integrations) reports a **32,768-token** combined input/output budget for both public model IDs. This recipe sets explicit input and output limits using that published budget. ZeroClaw's unknown-model fallback is 32,000 input tokens.

The reported validation covers controlled Chat Completions transport (JSON and streaming) and rejected credentials. Native tool quality, vision, reasoning, and end-to-end live agent use remain unverified.

```toml
[providers.models.custom.tsubasa_fast]
uri            = "https://api.tsubasa.sh/v1"
model          = "tsubasa-fast"
api_key        = "op://platform/tsubasa/api-key"
wire_api       = "chat_completions"
native_tools   = false
context_window = 24576
max_tokens     = 8192

[providers.models.custom.tsubasa_pro]
uri            = "https://api.tsubasa.sh/v1"
model          = "tsubasa-pro"
api_key        = "op://platform/tsubasa/api-key"
wire_api       = "chat_completions"
native_tools   = false
context_window = 24576
max_tokens     = 8192

[runtime_profiles.tsubasa]
max_context_tokens = 24576

[agents.default]
model_provider  = "custom.tsubasa_fast"
runtime_profile = "tsubasa"
```

ZeroClaw uses `context_window = 24576` as the hard input limit based on its token count, and `max_tokens = 8192` as the requested output cap. Their sum is the reported 32,768-token combined budget. Keep the runtime profile attached so `max_context_tokens = 24576` sets the matching proactive history-trimming target. A newest complete turn can exceed that target, but the hard input limit is checked before dispatch. Confirm the model limits for your deployment and leave additional headroom if its token counting differs.

Point `api_key` at your secrets store (see
[Configuration → Credentials](./configuration.md#credentials)). Config loading
resolves stored `op://` references before schema-mirror environment overrides,
so a failed `op read` stops startup before any `ZEROCLAW_…__api_key` export can
help. If you prefer a shell key instead of 1Password, **omit both `api_key`
lines** from the TOML above and bridge the value:

```sh
export ZEROCLAW_providers__models__custom__tsubasa_fast__api_key="$TSUBASA_API_KEY"
export ZEROCLAW_providers__models__custom__tsubasa_pro__api_key="$TSUBASA_API_KEY"
```

`GET /v1/models` may be unavailable on some Tsubasa deployments; pin `model`
explicitly as above rather than relying on catalog discovery.

#### Model-specific output budgets

Two models on the same endpoint can share a combined context window while
publishing different maximum output limits. Do not reuse the larger model's
`max_tokens` for both aliases. Give each model its own
`[providers.models.custom.<alias>]` entry with the same `uri` and credentials,
and keep that alias's `max_tokens` at or below the model's published output
ceiling.

ZeroClaw checks the input estimate against `context_window` and sends
`max_tokens` as the requested output cap. Plan them as one combined request
budget: reserve the output allowance first, then leave headroom in
`context_window` for system instructions, tool definitions, and token-counting
differences between your endpoint and ZeroClaw.

For example, GreenPT's EU endpoint offers two models with a combined
1,000,000-token context window and different output ceilings; see
[GreenPT's model cards](https://docs.greenpt.ai/model-cards) for the current
limits. A safe starting point is one alias per model with `max_tokens` at that
model's ceiling and the remaining window as a conservative input budget:

| Model ID | Published max output | Remaining input budget |
| --- | ---: | ---: |
| `deepseek-v4.1-flash-1214` | 262,144 | 737,856 |
| `glm-5.4` | 128,000 | 872,000 |

Use separate aliases when those ceilings differ. If you prefer one shared
alias, or if the endpoint's limits change, use the smaller output ceiling and
leave additional headroom. Re-check the provider's current model cards before
changing a model or budget, since published limits can change.

## First-class local-inference servers

ZeroClaw ships canonical slots for popular local-inference stacks. They're all OpenAI-compatible under the hood but with default `uri` values pre-applied so you can usually omit `uri` entirely.

### llama.cpp: slot `llamacpp`

<div class="os-tabs-src">

#### sh

```sh
llama-server -hf ggml-org/gpt-oss-20b-GGUF --jinja -c 133000 --host 127.0.0.1 --port 8033
```

</div>

**Optional fields** apply to any compat-slot family (including `llamacpp`). The
full set, derived from the schema:

{{#config-fields providers.models.custom}}

**Controlling thinking mode** varies by model family. `think = false` sets the top-level `enable_thinking` field in the request. Some models (e.g. Qwen3) read this flag from the Jinja template via `chat_template_kwargs` instead:

Other model families use different template variable names, check your model's chat template and set the appropriate key under `chat_template_kwargs`.

### SGLang: slot `sglang`

<div class="os-tabs-src">

#### sh

```sh
python -m sglang.launch_server --model meta-llama/Llama-3.1-8B-Instruct --port 30000
```

</div>

### vLLM: slot `vllm`

<div class="os-tabs-src">

#### sh

```sh
vllm serve meta-llama/Llama-3.1-8B-Instruct
```

</div>

### LM Studio, Osaurus, LiteLLM

Slots `lmstudio`, `osaurus`, `litellm` follow the same pattern, see the [catalog](./catalog.md).

## Reasoning field name: `reasoning_key`

A tool-calling turn replays a thinking model's scratchpad back to the endpoint as `reasoning_content`. Some backends (notably certain vLLM builds) only accept the shorter `reasoning` alias and reject or drop the canonical key. Rename it on the wire:

```toml
[providers.models.vllm.default]
uri           = "http://10.0.0.15:8000/v1"
model         = "Qwen/Qwen3-32B"
reasoning_key = "reasoning"
```

Honored when the selected compatible adapter sends Chat Completions. Actual Responses adapters and branded slots with their own client (`openai`, `openrouter`, `anthropic`, `gemini`, …) ignore it. Some compatible families retain Chat Completions even when `wire_api = "responses"` is configured. Choose a key dedicated to reasoning, such as `reasoning`. Reusing an existing message field such as `role`, `content`, or `tool_calls` overwrites that field.

## Wire protocol: `wire_api = "responses"`

New **OpenAI** provider slots that are *written to config* (`providers.models.openai.<alias>`, as created by `zeroclaw quickstart` or the gateway/config UI) default to `wire_api = "responses"` because OpenAI's recent GPT models use `POST /v1/responses` as the primary wire. Other bring-your-own-endpoint slots (`custom`, `llamacpp`, and OpenAI-compatible vendors) still default to the chat-completions wire; an endpoint that only speaks the OpenAI **responses** wire (some self-hosted vLLM / TGI deployments) needs an explicit `wire_api = "responses"` opt-in on the alias entry.

When set to `"responses"`, the provider is built as an `OpenAiResponsesModelProvider` (full streaming tool calls over the responses protocol) instead of a chat-completions provider. Set `"chat_completions"` to force the legacy wire. Two cases keep chat-completions at runtime for backward compatibility, so no existing setup changes wire on upgrade:

- A **persisted** `providers.models.openai.<alias>` entry that omits `wire_api` deserializes as unset and stays on chat-completions.
- A **bare** `model_provider = "openai"` reference (or a dotted ref to a nonexistent alias) has no config entry to read; it is built from the family fallback and stays on chat-completions. The responses default applies only when a slot is actually written to config.

`wire_api` is honored by the bring-your-own-endpoint families where the wire is operator-configurable: `openai`, `llamacpp`, and `custom` (plus the generic openai-compatible path). Branded vendor slots (`groq`, `mistral`, `deepseek`, …) have a fixed wire protocol and ignore the field, with one exception: `opencode` honors `wire_api = "responses"` because OpenCode Zen serves both wires. With no `uri` override, the OpenCode responses route targets `https://opencode.ai/zen/v1/responses`:

```toml
[providers.models.opencode.default]
model    = "big-pickle"
wire_api = "responses"
```

The setting governs both the primary agent path and delegate targets, so a delegate whose target alias declares `wire_api = "responses"` reaches the endpoint over the responses wire.

### OpenCode session affinity

Every inference request to an `opencode.ai` host carries an `x-opencode-session` header on both wires, streaming and non-streaming. OpenCode uses it to pin one conversation's turns to the same upstream backend, which keeps that backend's prompt cache warm across turns; upstream also lists it under the guidance for keeping an account from being flagged, and some OpenCode Go models reject header-less requests outright. Model-catalog and warmup requests (`GET /models`) do not carry the header: they are not part of a conversation, so there is no backend to pin.

The value is an opaque 128-bit hex token derived from the active conversation scope, so each conversation pins to its own backend and the same conversation keeps its backend across a daemon restart. The conversation's session key is **hashed, never sent**: session keys embed channel and user identifiers, and forwarding one verbatim would hand a third-party relay a per-user identifier. Inference requests made outside any conversation share one process-stable token instead.

Nothing needs configuring. To pin the value yourself, for instance to share one affinity scope across replicas, set it explicitly and ZeroClaw leaves it alone:

```toml
[providers.models.opencode.default]
model = "big-pickle"

[providers.models.opencode.default.extra_headers]
x-opencode-session = "my-fixed-scope"
```

Hosts other than `opencode.ai` and its subdomains never receive the header. To keep it that way, OpenCode requests follow a redirect only within the same host: a redirect to a different host is not followed, and the request fails with that redirect status.

## Validation

Regardless of approach:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw config list                          # loads config; any validation failures print to stderr
zeroclaw models refresh --model-provider <type>.<alias>   # list models the endpoint advertises
zeroclaw agent -a <alias> -m "hello"          # smoke-test against the agent at `[agents.<alias>]`
```

</div>

## Rust request construction

`zeroclaw_api::model_provider::ChatRequest` includes an optional neutral
`thinking_level` independent of its legacy `thinking` token-budget payload.
Initialize `thinking_level: None` for an unrelated request. When rebuilding an
existing request, copy its `thinking_level` (or use a struct update) so routing,
fallback and recovery preserve the selected level. Exhaustive destructuring
must include `thinking_level` or `..`. Providers that do not support it can
ignore the field.

`ThinkingLevel` is canonical in `zeroclaw_api::model_provider`; existing config
and runtime re-exports retain their paths and serialized values. Rust callers
of `default_budget_tokens()` must import
`zeroclaw_config::scattered_types::ThinkingLevelBudget`, which keeps the budget
policy in configuration. Existing TOML keys, values and budgets are unchanged.

Downstream literals of the runtime's `ThinkingParams` also need its new
`native_level` field. Use `apply_thinking_level_with_config` to resolve it from
the existing opt-in and selected level; use `None` for a context without an
explicit native level.

The future returned by `zeroclaw_runtime::agent::loop_::run_tool_call_loop`
now explicitly guarantees `Send`. It still borrows the supplied turn data
for the same lifetime.

## Implementing a new `ModelProvider` trait

If the endpoint isn't OpenAI-compatible and isn't one of the local-server slots, you need code.

The trait lives in `crates/zeroclaw-api/src/model_provider.rs`:

```rust
#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &str;
    fn supports_streaming(&self) -> bool { true }
    fn supports_streaming_tool_events(&self) -> bool { false }

    async fn chat(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolSchema>,
        options: ChatOptions,
    ) -> Pin<Box<dyn Stream<Item = Result<StreamEvent>> + Send>>;
}
```

Implementation pattern:

1. Define the typed config in `crates/zeroclaw-config/src/schema.rs`:
   ```rust
   pub struct MyProviderModelProviderConfig {
       #[serde(flatten)]
       pub base: ModelProviderConfig,
       pub endpoint: MyProviderEndpoint,
       // family-specific fields
   }

   pub enum MyProviderEndpoint { Default }
   impl ModelEndpoint for MyProviderEndpoint {
       fn uri(&self) -> &'static str {
           match self { Self::Default => "https://my-provider.example.com/v1" }
       }
   }
   ```
2. Add the slot to `for_each_model_provider_slot!` in `crates/zeroclaw-config/src/providers.rs`. Every helper picks up the new slot automatically.
3. Add the runtime impl in `crates/zeroclaw-providers/src/myprovider.rs`. Translate `Vec<Message>` to the wire format, stream the response, emit `StreamEvent` values.
4. Wire the factory branch in `crates/zeroclaw-providers/src/lib.rs::create_provider_with_url_and_options`.
5. Add a feature flag in `Cargo.toml` if the provider pulls heavy deps.

See `anthropic.rs` as a reference for a provider with a fully custom wire format. See `compatible.rs` for the SSE-streaming OpenAI-compat pattern.

## Troubleshooting

### Authentication errors

- Verify the API key matches the endpoint (many vendors use key prefixes: `sk-`, `gsk_`, `sk-ant-`).
- Check that `uri` includes the scheme (`http://` / `https://`) and the `/v1` path if the endpoint expects it.
- Endpoints behind a VPN or proxy? Confirm routing from the ZeroClaw host.

### Model not found

- List what the endpoint advertises:
<div class="os-tabs-src">

#### sh

```sh
  curl -sS "$URI/models" -H "Authorization: Bearer $API_KEY" | jq
  ```

</div>
- If the endpoint doesn't implement `/models`, send a direct chat request and read the error, most endpoints return the expected model family in the error body.
- Gateway services often expose only a subset of upstream models.

### Connection issues

- `curl -I $URI`, does it respond?
- Firewall, proxy, egress rules? VPS providers sometimes block outbound high ports.
- Vendor status page if it's a hosted service.

### Gateway rejects `temperature`

Some gateways (e.g. a LiteLLM proxy fronting `claude-opus-4-7`) return an error
when a `temperature` field is present at all. ZeroClaw honors the `Option`
contract: if you leave `temperature` unset in config, the field is **omitted**
from the request body entirely and the backend picks its own default. Only set
`temperature` explicitly when the endpoint accepts it.

## See also

- [Overview](./overview.md): provider model and how per-agent dispatch works
- [Configuration](./configuration.md): full `[providers.*]` schema, Azure typed config, regional and OAuth variants
- [Catalog](./catalog.md): every canonical slot with a worked TOML example
- [Developing → Plugin protocol](../developing/plugin-protocol.md): if a plugin works better than a first-class crate

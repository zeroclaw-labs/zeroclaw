# Provider routing lifecycle

Provider routing begins after ZeroClaw has selected the agent that owns a turn. It covers provider-profile and model selection, retries and fallback, stream recovery, and the attribution that explains which backend served the request. Channel-to-agent dispatch is a separate lifecycle; see [Channel runtime lifecycle](./channel-runtime-lifecycle.md).

Use this page when a change touches `model_routes`, session or in-turn model selection, provider fallback, retry classification, rate-limit cooldowns, stream completion, replay after a stream failure, or requested-versus-served provider attribution.

## Ownership map

The provider API distinguishes configured dispatch identity from logging
attribution. `ModelProvider::dispatch_reference()` borrows the canonical provider
alias; a reliability decorator returns its own configured route alias while its
logging attribution may continue to describe the inner provider. No second
identity registry is introduced. Dispatch accounting uses this explicit reference.

Routers, reliability wrappers, model pins, and vision decorators report
`is_dispatch_composite()`: they delegate physical work through child dispatch
boundaries. This classification lets the dependent capture layer admit only
physical leaves rather than record each wrapper as another model invocation.
`Arc<dyn ModelProvider>` forwards both properties. Existing dynamic accounting
settlement, retry behavior, grants, and route selection remain in their owners.

Structured `ChatMessage.timestamp` remains part of the canonical history. At
physical dispatch, `message_time` renders user timestamps on a temporary request
copy using the existing current-date text format. Composite adapters pass the
structured value to their leaf; the temporary copy consumes it so nested dispatch
cannot render it twice. Owned and borrowed dispatch apply this projection to chat,
tools, history, and streaming calls. Untimestamped text is unchanged, and existing
body text is never parsed or stripped. Channel-side timestamp producers remain on
their existing path until the dependent entrance cutover.

## Provider capture boundary

An admitted session injects `ProviderAdmissionPort`; `ProviderDispatch` then
freezes the original structured request and records the physical attempt before
polling transport work. The provider adapter receives only an observation port,
never a session writer, storage handle, actor override, or permission grant.
Composite dispatches delegate admission to their physical leaves. Retry links
come from the existing per-call accounting scope and refer to canonical events.

`dispatch::capture` freezes ordered content, reasoning, tool activity, usage and
finish observations before forwarding them. Typed HTTP and protocol rejections
remain distinct from incomplete streams, timeouts, adapter panics and uncertain
outcomes. A capture failure or unresolved outcome stops automatic retries and
fallback; public string projections happen after structured capture. Limits
produce a diagnostic and retain already committed partials, rather than publish
an apparently complete response.

The plain Kilo CLI transport drains stdout and stderr concurrently, checkpoints
valid UTF-8 segments, and reaps its owned child after failure or timeout. A
deadline cannot cancel an in-flight checkpoint. It reports absent token usage
when the process supplies none. Command construction, environment allowlists and
prompt construction retain their existing owners. Native entrance activation
arrives in dependent layers; current entrances do not inject admission yet and
continue their existing storage path.

OpenAI Chat Completions and Responses/Codex decode ordered output blocks at the
provider boundary. Text, reasoning and opaque continuation, tools, media, unknown
content types, and item metadata retain their observed content. Supplemental
metadata does not duplicate normalized text, tool arguments or media bytes.
Responses streaming preserves item/content positions and partial observations
before completion; buffered Codex calls checkpoint those same observations while
waiting for the terminal response. UTF-8 and SSE frame boundaries are checked
without requiring transport EOF after a complete terminal frame. Other adapters'
wire observations and the typed input pipeline remain dependent work; this layer
does not remove the existing input marker producers or their edge rendering.

Anthropic likewise preserves native content extensions, opaque redacted thinking,
signed continuation, item identity, served model and finish evidence. Buffered
responses synthesized into streams keep content order. Signed blocks remain
separate from readable thinking; the existing `ReasoningFinalized` projection
continues to serve current input consumers without creating a second canonical
copy in capture. Request conversion replays signed thinking and opaque redacted
blocks from explicit reasoning metadata, preserving their string contents and
placing them before tool-use blocks. The remaining typed media and runtime
producer cutover remains dependent work.

Anthropic tool results derive the native `is_error` flag from explicit execution
outcomes. Missing outcome metadata remains unspecified. Duplicate results for
one call retain all their content within a single tool-result block; a known
failure survives folding in either order. No result body is parsed to infer its
outcome.

Gemini decodes a single complete response for structured and text-returning
entrypoints. Capture observes its ordered parts before text projection, including
thought signatures, opaque future parts, media, served model and finish reason.
The existing thinking-only display fallback happens after capture; it does not
create an answer-text observation. Media-only output remains valid. Nested OAuth
responses inherit outer usage and model version when the inner response omits
them. HTTP and protocol errors retain their existing typed evidence boundaries.

Gemini input usage includes prompt and tool-use prompt tokens; output includes
candidate and thinking tokens. Cached content is reported as cache reads already
included in the prompt count, never added twice. Generation usage does not report
cache creation, so that count remains absent. Authentication, request construction
and input marker rendering retain their existing owners.

OpenAI-compatible output decoding preserves structured content parts, thinking
blocks, tool extensions, unknown fields, served model and finish observations.
Streaming checkpoints include received tool argument fragments, so interruption
does not erase an in-progress provider proposal. Buffered output blocks retain
original tool arguments while the existing execution projection keeps its strict
argument normalization; rewritten call identities retain their original provider
identity in supplemental metadata. Native text-returning dispatch already uses
the structured response path before projection, so this adapter adds no second
capture owner. Input marker and tool-result rendering remain unchanged here.

OpenAI, Responses, OpenRouter and compatible native request builders prefer
`ChatMessage.tool_calls`, `tool_result`, `reasoning_content` and explicit
attachments through the crate-private `request_payload` projection. A structured
tool result's content stays literal, including JSON that resembles a tool
envelope. The projection exists only for request construction, not persistence.
The still-active flat runtime producers retain their existing provider-edge
reader until their coordinated cutover; media normalization and text-only tool
rendering have not yet switched to the structured pipeline.

OpenRouter uses the same streaming decoder and one buffered response projection
for both native tool entrypoints. Buffered observations retain structured content,
opaque tool continuation data, served model, finish reason and unknown response
fields. Cached prompt reads and cache writes remain distinct usage counters;
reasoning-token breakdowns do not increase the reported completion total. Extra
buffered usage facts, including provider-reported cost, remain protocol metadata
rather than replacing the application's cost accounting. HTTP-success error
envelopes retain their typed service failure and original body.

Chat Completions response shapes and their output projection live in
`zeroclaw-providers/src/output/chat_completions.rs`, independent of transport and credentials.
OpenRouter, Azure OpenAI and Copilot consume this crate-private wire schema; adapters continue to own
their request policy. The module retains one received representation and
projects it into the public response DTO without creating another recorder.
Azure keeps its empty-visible-text projection and request capability fallback
in the adapter. Its buffered replies retain supplied cached-prompt usage and
opaque continuation fields without advertising a new prompt-caching capability.
Copilot retains both reasoning field representations when supplied. Its single
request path observes the full response through the existing dispatch recorder
before legacy text projection, including the default text-only tool entrypoint.
OAuth refresh and token-cache ownership remain unchanged.
The shared schema also recognizes separate generated-image arrays and opaque
`reasoning_details`. Inline image data retains its declared data-URI media type;
opaque reasoning details retain their data and signatures as reasoning content.

The compatible adapter preserves both buffered `reasoning_content` and
`reasoning`, even when a signed `thinking_blocks` array takes precedence in its
existing replay projection. Shared field and image projection helpers retain
the original received values independently of that public preference.
For streaming replies, a simultaneous reasoning alias is recorded without
adding a second visible thinking delta. `thinking_blocks` and `reasoning_details`
arriving in deltas remain partial, display-only observations; an overall stream
completion does not establish a complete signed reasoning block. Separate image
arrays use the same received-media projection as buffered replies and retain
their stream coordinates. Unknown fields remain opaque content; URLs are never
fetched by this projection.

Bedrock's Converse adapter retains signed and redacted reasoning as complete
wire blocks, alongside typed text, tool calls, received media and unknown union
variants. Visible text keeps its existing trimming; stored text retains the
original whitespace. Cache reads and cache writes are separate usage counters;
additional usage, response, output and message fields remain protocol evidence.
The actual stop reason is recorded when supplied. Converse does not supply a
served model, so the adapter does not invent one from the requested model.
The single request path observes the response before text projection using the
existing dispatch recorder. AWS credential resolution and SigV4 signing remain
adapter-owned.

Bedrock request conversion accepts both native reasoning union variants: signed
`reasoningText` and opaque `redactedContent`. Replay continuations retain the
whole received wire blocks, including extension fields; outgoing requests select
the supported union variant without changing its text, signature or data.
The existing flat text/signature history projection is also accepted. These
continuations are replay metadata, separate from readable thinking updates.

ACP CLI adapters capture matching-session updates before their visible-reply
projection: text, thought chunks, media, provider-native tools, usage updates
and future update kinds. Native tool activity is protocol evidence, not a
local tool proposal. Permission requests and selected/sent responses remain
separate observations under the existing permission policy. Authentication
frames and wrong-session content are excluded. Context-size/cost reports stay
in their original protocol shape instead of being guessed into token counters.
The existing dispatch recorder owns the trace and avoids appending the final
display projection a second time. Protocol I/O shares one request deadline;
an in-flight durable observation settles before another read or write checks
that deadline. The process owner still tears down the child tree. Public ACP
remote errors retain their phase-only display and opaque source-chain policy.

Ollama and Hailo-Ollama require `done: true` for a complete buffered response.
Valid received content and usage are observed before a missing/false completion
marker is reported as `MissingFinal`; the durable attempt remains unresolved.
Hailo's worker quarantines an incomplete device generation before releasing its
permit, then returns the received response to the parent for capture. Capture
does not run inside the worker. Malformed responses retain their JSON decoder
cause and existing Hailo quarantine policy. Both adapters use the canonical HTTP
failure type with selected response IDs and retry metadata, while retaining
their existing public-error sanitizers and diagnostic guidance.

Ollama and Hailo-Ollama share a stateless decoder for observed output. Native
thinking and inline think-tag representations remain reasoning blocks; inline
bytes include their delimiters, so an unclosed tag remains distinguishable.
Display fallbacks do not become invented answer blocks in history. The Ollama
wire DTO retains original argument strings; existing execution normalization
happens at use time, and generated identities or normalized names keep their
original provider identity in supplemental metadata. Input marker conversion,
Hailo endpoint gating and transport-completion policy retain their existing
owners in this layer.

The shared SSE completion guard reports `MissingFinal` when its adapter's
required completion signal is absent. Anthropic read deadlines report
`ResponseTimeout`; other reader errors keep their original I/O cause. These
classifications retain already-observed partial content and do not change which
protocol signals each adapter accepts as completion.

| Concern | Current owner | Contract |
| --- | --- | --- |
| Provider profiles and fallback graph | `zeroclaw-config` provider schema and validation | A dotted `<family>.<alias>` identifies the endpoint, credentials, optional primary model, capabilities, and ordered fallback declarations for one profile. |
| Provider construction | `zeroclaw-providers` factory functions | Materialize each profile with its own settings, flatten configured fallback entries in order, and compose routing around reliability. |
| Hint-based selection | `RouterModelProvider` | Resolve `hint:<name>` to a configured provider target and route model. The primary target is pinned to the active/default model. A non-primary target is pinned when its profile configures a model; otherwise its reliable entry remains unpinned and receives the route model. |
| Effort-based selection | Resolved runtime profile plus agent/channel turn entrypoints | Deterministically classify an opted-in turn, select one of two existing route hints, preserve explicit model choices, and constrain eligible provider attempts for the turn. |
| Retry and failover | `ReliableModelProvider` | Classify failures, retry with bounded backoff, honor rate-limit cooldowns, and advance through the materialized entries. |
| Provider stream termination | Concrete providers and `zeroclaw-providers/src/stream_guard.rs` | Translate each provider protocol's completion semantics into `StreamEvent::Final` or a truncation error. |
| Stream replay and partial-output commitment | `zeroclaw-runtime/src/agent/turn/provider_call.rs` and `stream_consume.rs` | Retry a failed stream as non-streaming only before immutable event output is committed. Never replay a cancelled or visibly partial response. |
| Per-call attribution | `ProviderDispatch` | Open attribution scopes around the provider call selected for each attempt. |
| Successful recovery record | `ReliableModelProvider` | Expose one task-local requested-versus-served record after a successful recovery. In event-instrumented turn paths, the `usage_by_provider` ledger records billable attempts through `TurnEvent::Usage` with serving identity and an `accepted` flag. |
| User-facing recovery notices | Runtime and channel consumers | Render the successful recovery record for their own output surface. Notice rules are not uniform across consumers. |

## Construction and selection

Telnyx and the Kilo CLI bridge project explicit assistant calls and
tool results through a shared request-only text renderer. Adjacent results form one
user-role protocol message with their declared attachments and outcomes; normal
user messages remain separate. The Kilo bridge selects the final user message
after this projection, so the complete result round reaches the subprocess.
Native adapters keep their own protocol builders;
Hailo keeps its dedicated tool-result classification. History remains typed and
literal. Multimodal prompt adapters join this projection only when their typed
attachment boundary replaces body-marker scanning, including the optional vision
paths in the Grok and Antigravity CLI bridges, so a result's literal marker
syntax cannot become an unintended attachment. Active flat producer handling
remains transitional until the coordinated runtime and media cutover.

The runtime starts with an active provider reference and model from the selected agent, a session override, or an in-turn `model_switch`. Provider construction then composes two wrappers:

1. The factory builds a `ReliableModelProvider` for the active provider profile. An effective primary model comes from an explicit construction override or the profile's configured `model`. When one exists, it and the profile's `fallback_models` become pinned entries. Without one, the profile contributes one unpinned entry and its `fallback_models` are not materialized. Recursively referenced `fallback` profiles are still walked. Each referenced profile keeps its own credentials, endpoint, headers, model, and capability overrides.
2. When `model_routes` are configured, the factory builds a separate reliable provider for the primary route and each unique route target, then wraps them in `RouterModelProvider`.
3. A recognized `hint:<name>` selects its configured target before the call enters that target's reliability policy. A normal model value uses the default route. An unknown hint logs a warning, stays in the default reliability domain, and preserves the literal `hint:<name>` as the requested model. A pinned default entry still serves its pin; an unpinned default entry forwards the literal value and the provider may reject it before normal fallback or error handling continues.

There are two current construction constraints:

- Route pinning is conditional. The primary target is pinned to the active/default model passed into provider construction, including when a recognized hint points back to the active primary profile; that hint's `model_routes[].model` value does not override the primary pin. A non-primary target with a configured profile model is pinned to that model, so its route model does not override the profile model either. A non-primary target without a configured model is valid and remains unpinned; the route model reaches that provider, and that profile's `fallback_models` are not materialized even though its referenced fallback profiles are still walked. Keep each route model aligned with the target pin when one exists, and account for the unpinned behavior when the target profile omits `model`.
- Route targets are deduplicated by `model_provider`. If a route supplies `api_key`, the first matching route credential takes precedence when the shared target is constructed. Prefer credentials on the provider profile when several hints share one target.

This ordering matters: routing chooses a reliability domain; it does not bypass reliability. An external routing service such as OpenRouter can still perform server-side selection behind one ZeroClaw profile, but it is optional and does not replace ZeroClaw's first-party route and fallback contracts.

When a resolved runtime profile has `effort_routing`, the turn entrypoint runs the deterministic complexity estimator before provider execution. Simple and standard turns select the configured local hint. A complex turn selects the cloud hint only under the explicit `auto` escalation policy. No model call is made for classification, and decision telemetry excludes prompt text. Explicit operator CLI, session, and channel selections disable this automatic step at their applicable scope; channel `/model auto` restores it. A model-issued `model_switch` changes the active provider/model without changing whether the route is automatic or operator-owned, so automatic effort routing remains active after a model-issued switch unless an operator override already disabled it.

The provider boundary enforces the decision as well as selecting a model. Structured agent and channel paths install a task-local allowlist that every Reliable candidate loop checks, including non-streaming, streaming, and stream-recovery paths. Direct CLI and daemon entrypoints construct their turn router from only the allowed route targets. A local decision therefore cannot cross into the configured cloud provider through availability fallback. A cloud decision can use the configured local and cloud provider references.

The operator-facing schema and examples live in [Provider configuration](../providers/configuration.md) and [Routing](../providers/routing.md). Keep field syntax there instead of duplicating it in architecture documents.

## Non-streaming attempt order

The shared failed-HTTP-response boundary returns a typed `ProviderHttpFailure`.
Its canonical status remains the original HTTP status, preserving the existing
status reason in displayed errors. Existing error sanitization and log content
are unchanged. The value also retains only a selected request ID (`x-request-id`,
`request-id`, or `x-goog-request-id`, in that order) and `Retry-After`; it does not
retain arbitrary response headers or request authentication headers. These are
observed diagnostics, not a new retry policy. The dependent capture layer can
read them without extracting structured facts from a formatted error string.
`reliable::ProviderHttpError` re-exports that same type for existing runtime
status consumers. Anthropic and compatible adapters propagate it directly rather
than converting it to a display string and allocating a second error wrapper.
Shared HTTP failures now expose their real status to existing status-aware
consumers; no new retry or model-selection policy is introduced here.

ACP CLI peer rejections retain the classified error object in one
`ProviderProtocolFailure`. Original codes, messages and extra fields remain
available to the dependent capture layer. The ACP public error and its source
chain keep the existing phase text and allowlisted integer-code suffix; raw peer
details are not added to that display chain. Protocol codes are derived from the
error object, including its error type when a code is absent or null, rather than
from the outer envelope's event type or formatted prose.

For a production alias, the factory flattens the configured graph depth-first. The effective order is:

1. The profile's effective primary model, or one unpinned entry when no effective primary model exists.
2. That profile's `fallback_models`, in order, only when an effective primary model exists.
3. Each `fallback` profile, in order, including that profile's own primary or unpinned entry, eligible fallback models, and nested fallback profiles.

For each materialized entry, `ReliableModelProvider` attempts the request up to `provider_retries + 1` times. A retryable error normally stays on the entry and applies bounded backoff. A retryable rate limit places that provider profile on an in-memory cooldown and advances only when a distinct candidate (a different provider profile, allowed for the turn, not ruled out by a terminal failure, and not cooling down) is still reachable, or when the error states when the quota resets; otherwise it retries in place without a cooldown. A cooldown does not skip the provider when it is the only one allowed for the turn. Most non-retryable errors advance immediately; context-window errors have method-specific handling and can return early for runtime recovery. A successful response ends the walk; if every entry fails, the wrapper returns an aggregated error with the attempt failures.

Materialization order and effective execution order can differ after a rate limit. A profile's primary and `fallback_models` entries share one cooldown key, so a `429` on the primary can cause the remaining same-profile models to be skipped while the cooldown is active.

The global `reliability.api_keys` pool is not a working failover mechanism today. The wrapper selects and logs an alternate key after a retryable rate limit, but the `ModelProvider` trait cannot apply that key to the constructed provider, so the retry still uses the original credential. [Issue #9190](https://github.com/zeroclaw-labs/zeroclaw/issues/9190) tracks the repair. Use distinct fallback profiles or an external routing service when credential-level failover is required.

Empty completions receive the same bounded retry treatment instead of immediately becoming a blank assistant turn.

Callers that need a cumulative generation limit can pass one
`GenerationAttemptBudget` through `ProviderDispatch::chat_with_attempt_budget`.
The caller owns the allowance. Adapters spend it immediately before generation
I/O, and repairs, internal retries and configured failover share the same
handle. A budget of two can therefore be consumed by an initial request and its
transport retry, leaving no slot for a repair or another provider. Request
construction and authentication do not spend slots. Failed or cancelled sends
retain their debit because the server may have received the request.

This bounded non-streaming entry point disables hidden HTTP retries and
automatic redirects and preserves the selected native or prompt tool protocol.
Unsupported adapters decline before generation, allowing
Reliable to try another eligible configured candidate. Exhaustion is terminal
for the operation. The CLI adapters and the directly constructed native Ollama
adapter currently decline this entry point. Configured Ollama and GLM use the
supported Compatible adapter. Ordinary chat and streaming keep their existing
recovery policies. No runtime consumer is switched to bounded execution by the
provider API addition itself.

The allowance counts client submissions. Anthropic server-side fallback and
gateway-internal routing can perform additional remote work behind one
submission, so this API does not promise an inference-execution or billing cap.

Invalid fallback declarations have two different boundaries. Dangling references, cycles, over-depth edges, blank model IDs, and duplicate primary models are reported and pruned as described in [Provider configuration](../providers/configuration.md#misconfiguration). A fallback profile that resolves but cannot supply its required credential or cannot be constructed fails provider initialization rather than silently changing the route.

## Streaming and replay boundary

The runtime's optional response cache keys the literal message roles and bodies,
explicit tool calls and results, reasoning metadata, and attachment references.
Message timestamps are deliberately excluded so otherwise identical requests
can reuse a cached response. Explicit attachments bypass caching because their
contents can change behind a reference. Existing image-marker bypass remains
until the active marker producers are replaced in the typed media cutover.

Streaming deliberately has a narrower retry contract than non-streaming calls:

1. `ReliableModelProvider` chooses the first ordered entry that supports the requested stream capabilities and is not cooling down.
2. It opens that stream once. It does not switch entries after the stream has started.
3. The concrete provider parser translates its protocol's completion semantics into `Final` or an error. Guarded SSE parsers require their configured completion signal. For Anthropic, `message_stop` ends the stream but does not make a `max_tokens` response complete. A cap cannot authorize a tool call or replay after output or tool activity. Eligible pre-output recovery uses the selected Reliable entry; observing billable usage does not grant recovery permission or make a rejected result successful.
4. The runtime consumes and sanitizes stream events. A recoverable failure before delivery may switch to non-streaming dispatch under the existing reliability policy. For an eligible Anthropic output limit, the retry continues from the verified nested route: it tries eligible inner alternatives before moving to outer alternatives. It can retry the same physical route only when every selected reliability layer has no other allowed candidate.
5. If text, reasoning, or pre-executed tool events have already reached an immutable event sink, interruption becomes `StreamInterruptedAfterOutput`. The runtime does not replay the request. Only text already forwarded to the consumer becomes persisted partial assistant text.
6. Cancellation never becomes an automatic provider retry. Cancellation before forwarded text aborts the turn. Cancellation after forwarded text preserves that partial assistant text; reasoning-only or pre-executed-tool output does not by itself become persisted partial assistant text on cancellation.

Draft-update sinks are mutable. A pre-commit fallback may replace a draft without duplicating immutable output, while event sinks define the no-replay boundary.

A stream that completes with no final text or tool calls is a semantic-empty response, not a successful answer. When runtime marks that result replay-safe and `provider_retries` is nonzero, Reliable allows one non-streaming recovery call to the exact provider/model that produced the empty stream. That allowance is consumed once; a failed recovery advances to the remaining configured candidates with their normal retry budgets. With zero retries, the failed stream entry remains skipped, unless it is the only candidate, in which case one non-streaming recovery attempt of the same entry is allowed (recovery, not replay). That single-candidate allowance is also consumed once; when both allowances apply to the same entry they merge into one single attempt. Reasoning already shown stays visible once, but does not count as a final answer. This exception does not authorize replay after cancellation, interrupted visible output, or provider-executed tool work.

This division keeps transport recovery in the runtime, provider-specific framing in the adapter, and retry/fallback policy in the reliability wrapper. A provider implementation should not invent a second turn-level replay policy.

## Attribution and known gaps

`ProviderDispatch` opens attribution around each provider call. `ReliableModelProvider` records a requested-versus-served fallback only after a non-streaming call succeeds or a fallback stream completes without error. Runtime and channel code can consume that task-local record to tell a user that recovery occurred.

The record is only a family/model recovery hint. Production entries use the provider family as `display_name`, so the record can lose the dotted profile alias. A same-family, same-model fallback between aliases may therefore be indistinguishable from the requested route. Runtime responses append a model/provider fallback notice when the record differs. Channel delivery preserves the cross-family footer and uses `channels.model_fallback_notice` for ordinary same-family fallback to a different model. `channels.provider_fallback_footer` (`inline` by default, or `separate`) decides whether the cross-family notice rides on the reply or follows it as its own message; see [Provider fallback footer](../channels/overview.md#provider-fallback-footer). The global modes are `off` by default, `redacted` without routing identifiers, and `detailed` with requested and served provider/model identifiers. See [Model fallback notices](../channels/overview.md#model-fallback-notices) for configuration and audience privacy tradeoffs.

The channel orchestrator resolves this policy from the current live `Config` at outbound delivery rather than snapshotting it into a long-lived channel handle. Existing config publication and reload paths apply changes to a running daemon. The notice decorates outbound content after the assistant response enters history, so it does not become prompt history or change the serving-attempt record. Safeguard notices retain their separate behavior.

In event-instrumented turn paths, per-attempt accounting lives in the `usage_by_provider` ledger, not in that record. Every billable attempt in those paths, accepted or rejected, emits `TurnEvent::Usage` carrying its serving `provider_ref`/`model` and an `accepted` flag; the gateway done frame derives `cost_usd` as the sum of the ledger. Standalone one-shot queries without an event sink, including skill reflection, may be cost-tracked without entering this ledger. This resolves [issue #9470](https://github.com/zeroclaw-labs/zeroclaw/issues/9470) (incorrect usage and cost attribution across rejected attempts and stale fallback notices after stream recovery). Do not infer per-attempt cost accuracy from the final fallback notice or requested provider identity alone; read the ledger.

Content refusal and safeguard fallback is also a separate proposed contract from transport reliability. [Tracker #9293](https://github.com/zeroclaw-labs/zeroclaw/issues/9293) coordinates that work across provider, configuration, channel, gateway, and web surfaces. The serving-identity and per-attempt ledger work in [PR #8966](https://github.com/zeroclaw-labs/zeroclaw/pull/8966) closes the Reliable cost-attribution gap; content-refusal fallback remains tracked separately.

## Change checklist

For provider-routing changes, answer these before reviewer sign-off:

- Does the change affect agent dispatch, hint selection, reliability fallback, or an external router? Name exactly one owner for each decision.
- If a hint targets any provider profile, does its model handling match the target construction? Compare the primary target with the active/default pin. For a non-primary target with a configured model, compare the route model with that pin. If the profile omits `model`, confirm that the route model should flow through and that the profile's `fallback_models` will not be materialized.
- Does every fallback profile retain its own endpoint, credentials, model, headers, and capability overrides?
- What is retryable, what advances immediately, and what error is returned after exhaustion?
- Can a request be replayed after any output that a user or immutable consumer already observed?
- What exact signal does each provider parser accept as completion? Does EOF before that signal fail as truncated?
- Are requested and served provider/model identities preserved separately?
- Are usage, cost, logs, and user notices derived from the same serving attempt, or is the limitation explicitly tracked?
- Do streaming and non-streaming tests cover the same failure boundary where the behavior is intended to match?

## Source pointers

- Provider trait and stream events: `crates/zeroclaw-api/src/model_provider.rs`
- Route selection: `crates/zeroclaw-providers/src/router.rs`
- Profile model pinning: `crates/zeroclaw-providers/src/model_pin.rs`
- Retry, cooldown, fallback, and fallback notices: `crates/zeroclaw-providers/src/reliable.rs`
- Provider construction and fallback-graph materialization: `crates/zeroclaw-providers/src/lib.rs`, `crates/zeroclaw-providers/src/factory.rs`
- Provider stream completion guard: `crates/zeroclaw-providers/src/stream_guard.rs`
- Runtime stream replay and partial-output handling: `crates/zeroclaw-runtime/src/agent/turn/provider_call.rs`, `crates/zeroclaw-runtime/src/agent/turn/stream_consume.rs`
- Operator guides: [Provider configuration](../providers/configuration.md), [Routing](../providers/routing.md), [Streaming](../providers/streaming.md)

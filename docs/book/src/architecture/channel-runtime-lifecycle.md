# Channel runtime lifecycle

Channels sit at the edge of ZeroClaw. They talk to chat platforms,
webhooks, editors, and event sources, then hand normalized work to the
agent runtime.

Use this page when a change touches channel listeners, gateway webhooks,
message dispatch, reply intent, streaming drafts, per-channel reload,
health/backoff behavior, or the boundary between platform-specific adapters
and runtime-owned turn processing.

## Target boundary and current transition

The target boundary is simple:

- Channel adapters own platform-specific I/O.
- Runtime-owned code owns the agent turn lifecycle.
- Gateway webhook handlers own generic HTTP transport details, then enter the
  same channel turn lifecycle as long-running listeners.

The current code is still in transition. `zeroclaw-channels` contains a
large `orchestrator` module with `ChannelRuntimeContext`,
`run_message_dispatch_loop`, and `process_channel_message`. That code
currently performs runtime-sized work: message routing, hooks, self-loop
guards, passive context, media/link enrichment, autosave, memory recall,
reply intent, tool-loop invocation, draft updates, cancellation, receipts,
cost tracking, and final delivery.

That is working code, not a reason to block every channel change. The review
rule is narrower: new channel, webhook, or streaming work should reuse this
shared lifecycle where possible and should not add another local
mini-orchestrator.

## What owns what

| Surface | Owner | Review rule |
| --- | --- | --- |
| Platform listener or channel inbound adapter | Channel module or channel plugin | Keep signature checks, payload decoding, platform retries, provider verification, challenge handling, and `ChannelMessage` construction local to the transport adapter. |
| Built-in gateway webhook route | Gateway handler | Keep route hosting, proxying, timeout behavior, fast acknowledgement, and generic HTTP response policy local to the gateway. Do not grow new platform-specific parsing there except as documented transition debt. |
| Channel-plugin webhook route (`/plugin/{path}`) | Gateway handler, core plugin webhook ingress, and channel plugin | The gateway keeps HTTP concerns, the core ingress owns admission, queueing, the deadline, and dedup, and the plugin owns vendor authentication and parsing. See [Channel-plugin webhooks](#channel-plugin-webhooks). |
| Normalized inbound message | `ChannelMessage` from `zeroclaw-api` | Preserve sender, reply target, channel, alias, thread, attachments, subject, passive context, and conversation scope. Add structured metadata rather than hiding routing signals in user-visible text. |
| Agent ownership for a channel alias | `start_channels` / `AgentRouter` and active channel bindings | Resolve the owning agent from configured bindings. Do not silently fall back to an unrelated agent when a channel is unowned or disabled. |
| Message dispatch and cancellation | Shared channel dispatch loop | Reuse in-flight tracking, `/stop`, sender/thread cancellation, max in-flight limits, and worker concurrency. |
| Turn processing | Shared runtime/channel lifecycle | Hooks, self-loop guard, passive context, media/link enrichment, runtime commands, model routing, autosave, memory recall, reply intent, tool execution, receipts, cost, and delivery should live in one path. |
| Gateway webhook acknowledgement | Gateway handler | Fast-ack transports may return HTTP 200 before the model finishes, but the background work should still enter the shared channel lifecycle. |
| Channel health and reconnect | Listener supervisor | Retryable listener failures use bounded exponential backoff and cancellation-aware shutdown. Non-retryable failures should stop or surface clearly. |
| Runtime reload | Daemon reload and channel restart path | A config save is not enough. Long-running listeners adopt channel/provider/scheduler changes only when the daemon reloads or the process restarts. |

## Inbound shape

Channels with durable ingress can implement `Channel::admit_inbound`,
`inbound_runtime_bound`, and `inbound_returned`. The dispatch queue admits the
original message before hooks or agent effects, then binds that receipt to the
runtime-selected agent/history before turn processing. Hook rewrites must not
replace the original receipt identity. Admission failure or an existing receipt
stops dispatch; history-binding failure stops the turn. The return callback
records only that shared processing returned, not successful tools, persisted
history, socket delivery, or a human receipt. Interrupted admitted work remains
unknown and must not be blindly replayed. Channels without durable ingress keep
the default no-op callbacks. `requires_individual_ingress` opts durable messages
out of debounce coalescing, preserving a history link for each executed input.
`inbound_control_returned` records dispatcher control processing separately when
there is no agent turn, without inventing an agent/history reference. Known
pre-turn drops/refusals and per-turn queued cancellation record terminal control
outcomes too; aborting a generation or crashing does not assert completion.

Long-running channels and webhook-backed channels have different transport
entry points, but they should converge on the same message shape:

```mermaid
flowchart LR
    A["Platform event"] --> B["Transport adapter"]
    B --> C["ChannelMessage"]
    C --> D["Channel dispatch loop"]
    D --> E["Agent turn lifecycle"]
    E --> F["Channel send / draft / reply"]
```

Adapters should keep the work that only the platform can understand:

- route and alias resolution;
- body size limits and decoding;
- signature or token verification;
- platform-specific parse rules;
- pairing, allowlist, or sender identity extraction;
- provider challenge or verification endpoints;
- immediate acknowledgement policy.

After that, hand off a normalized `ChannelMessage`. Do not copy the rest of
the lifecycle into the adapter unless the exception is narrow, documented,
and tested.

Shared channel dispatch stamps an `IngressContext` from adapter metadata:
message id, channel family and alias, sender identity, external source, and
untrusted classification. Pairing or allowlist admission does not make the
content trusted, and message text cannot override those fields. Nested
delegate, SOP, skill-review, and spawned sub-turns inherit that envelope
instead of becoming trusted because they were dispatched internally.
Background and parallel delegates restore the parent envelope after spawn,
because task-locals do not cross that boundary. The
default ingress policy remains `Loop`. Channel dispatch still passes
`steering: None`; wiring mid-turn channel messages into the steering
pipeline is [#10893](https://github.com/zeroclaw-labs/zeroclaw/issues/10893).
CLI, cron, daemon, and embedded `Agent::turn` entries still use their
constructor placeholders until those families migrate.

## Runtime turn responsibilities

Channel turns use the shared runtime's result-aware recovery policy. Recovery
evidence belongs to one logical turn and survives an in-turn model switch;
unchanged successful polling is advisory, while repeated identical completed
failures receive a correction and one final retry. Tool approval and dispatch
remain subject to the existing policy.

On timeout or cancellation, the channel requests cooperative cancellation and
allows at most five seconds for executor closeout. With tool-context retention
enabled, the runtime's canonical current-turn messages are saved to the existing
session backend before the interruption marker. Native tool pairs and paired
prompt-mode results both survive a later session reload. This is a transcript
checkpoint, not an automatic retry or crash-resumable job: an operation without
a recorded result can have an uncertain outcome and must be checked before it
is repeated. Checkpoint writes use the fallible exchange writer under the sender
lock. If a result cannot be saved, accepted rows are rolled back where possible
and the cache mirrors any rows that remain durable. Closeout reports an incomplete
checkpoint instead of saving a terminal marker or delivering a successful reply.
The processing deadline is not extended by a model switch. With tool-context retention enabled, completed tool rows are persisted before the outbound hook; a hook that cancels the reply suppresses delivery but does not remove those rows.

The shared lifecycle should own behavior that must be consistent across
channels:

- hooks such as message-received and message-sent;
- self-loop protection through `Channel::self_handle()` and
  `drop_self_messages`;
- passive-context recording without model/provider side effects;
- early acknowledgement reactions and no-reply cleanup;
- media and link preprocessing before the provider call;
- runtime commands such as `/new`, `/model`, `/models`, `/config`, and
  `/stop`;
- autosave and session history keys;
- memory recall and history trimming;
- reply-intent classification for group and ambient channels;
- streaming draft updates and multi-message behavior;
- tool approval, execution, receipts, observer events, and cost tracking;
- cancellation, timeout, rollback, and final reply delivery.

If a PR changes one of those responsibilities for only one channel, reviewers
should ask whether it belongs in the shared lifecycle or in typed channel
capability metadata.

The first message of a conversation, including the first one after `/new`,
renders the system prompt again from the current workspace files (`SOUL.md`,
`USER.md`, `MEMORY.md` and the others) and skills. Later turns reuse that text,
so a workspace file edit during a conversation does not invalidate the
provider's prompt cache. The edit takes effect after the next `/new` or restart.
The rendered prompts live in a bounded in-memory cache. When a conversation's
entry was evicted, its next message renders the prompt once from the current
files and keeps the result, so eviction is also a refresh boundary.
Skills can refresh earlier: a conversation routed to a different model than the
startup one reloads them on each turn.

Speculative speech preparation waits when hook handlers are installed. An
enabled but empty hook runner does not defer preparation. Permanent narration
flushes and final replies still cross the outbound hook and leak-detection
boundary.

## Gateway webhooks

Gateway webhooks have one legitimate special requirement: the HTTP request may
need to return quickly even when the agent turn is slow. Nextcloud Talk is the
clearest example because slow local models can exceed provider webhook
timeouts.

That fast acknowledgement requirement should not make the gateway own a
separate agent lifecycle. The current gateway-backed handlers still use a
gateway-specific post-verification dispatch path. Treat that as migration debt
and transition context, not as the target pattern for new webhook-backed
channel work. A webhook handler follows a fixed order:

1. verify the request;
2. decode the payload;
3. parse one or more `ChannelMessage` values;
4. choose synchronous or background dispatch;
5. return the transport-appropriate HTTP response.

For message-dispatching channel webhooks, steps 1 and 4 are structural, not
conventional. The gateway's `webhook_ingress` module owns an
authenticated-ingress contract:

- every message-dispatching webhook adapter declares its authentication mode
  in one registry (`MESSAGE_DISPATCHING_WEBHOOKS`), and drift-guard tests
  reconcile the gateway route table against that registry;
- `authenticate` enforces the fail-closed credential policy. A missing,
  blank, or unresolved required secret refuses the request with `401` before
  any payload byte is parsed. The provider-specific signature algorithm and
  header format stay with the transport handler, as a closure that runs only
  after the credential resolves;
- a successful check mints a `VerifiedWebhookIngress` proof that carries the
  verified bytes. Consuming `parse_messages` gives the parser those exact bytes
  and returns a private `VerifiedWebhookMessages` value. Neither proof can be
  constructed or cloned elsewhere;
- `dispatch_verified_webhook` is the shared gateway-webhook helper for the
  current inbound log, session key, autosave, agent dispatch, quickstart
  fallback, reply/error delivery, and synchronous or fast-ack execution. It
  consumes the parsed proof, so webhook content cannot enter agent dispatch
  without a verification result and parsing step bound to the same request.

That helper removes the duplicated gateway `parse -> autosave -> chat -> send`
chains and gives authenticated ingress one enforced chokepoint. It still calls
the gateway chat path, however, so it is not the shared channel turn lifecycle
described above. Gateway webhooks still need to converge on that lifecycle for
hooks, self-loop control, passive context, media/link handling, runtime
commands, cancellation, reply intent, receipts, and cost tracking. That future
convergence must preserve the authenticated-ingress proof and each transport's
synchronous or fast-ack response behavior.

Every message-dispatching webhook adapter in the registry declares a required
per-alias credential and is refused before parsing when that credential is
missing, blank, or unresolved. The registry has no optional-verification mode:
silent fall-through is not an authentication mode. An adapter with no inbound
credential mechanism therefore cannot be registered as message-dispatching
today; adding one would require extending the registry with an explicit
refuse-only policy rather than relaxing verification.

When reviewing webhook changes, compare synchronous handlers and fast-ack
handlers separately:

- synchronous handlers must preserve existing status codes, invalid-signature
  behavior, autosave keys, and reply delivery;
- fast-ack handlers must prove the HTTP acknowledgement happens before the
  model call can block the provider timeout;
- while the gateway-specific path remains, both shapes must enter dispatch
  through `dispatch_verified_webhook` rather than adding another
  `parse -> autosave -> chat -> send` chain. A pinned callsite inventory fails
  the build when a handler bypasses the authenticated funnel. This requirement
  does not make the helper the target channel lifecycle.

### Channel-plugin webhooks

Channel plugins that declare webhook ingress do not go through the built-in
handlers or `dispatch_verified_webhook`: their verified messages enter the
shared channel dispatch loop through the plugin channel's listener. Three
owners split the request:

- the gateway hosts `/plugin/{path}` and keeps the HTTP concerns: the shared
  webhook rate limit, the 64 KiB body ceiling, the `GET`/`POST` method check,
  and the mapping from each outcome to a fixed status and body;
- the core plugin webhook ingress (`zeroclaw_infra::plugin_webhook`), one per
  daemon generation, owns route admission against the routes the channel
  supervisor publishes, each route's bounded queue, the request deadline, and
  message dedup for that generation;
- the channel plugin owns vendor authentication, payload parsing, and
  challenge replies in its `parse-webhook` export.

The [Gateway HTTP API](../gateway/api.md#channel-plugin-webhook-ingress) lists
the public responses, and the
[Plugin protocol](../developing/plugin-protocol.md#channel-webhook-ingress)
describes the guest contract.

## Reload and listener lifecycle

Channel config can be saved before the running listener sees it. The daemon
owns the long-lived subsystem graph, so channel listener changes apply when
the daemon reloads or restarts the relevant subsystem. Standalone gateway
starts may require process restart for channel listener changes.

Review reload-sensitive changes by checking:

- whether the changed value is saved to `config.toml`;
- whether the running channel context reads the new value immediately, on
  reload, or only after restart;
- whether listener tasks stop through cancellation rather than orphaning old
  connections;
- whether active channel bindings remain the source of truth for which agent
  owns which channel alias.

## Streaming, drafts, and cancellation

Streaming is a capability boundary. A channel may support draft edits,
multi-message streaming, typing indicators, or only final-send behavior. The
shared lifecycle decides how those capabilities are used during a turn.

Review streaming changes by asking:

- does the channel declare the capability instead of hardcoding behavior in
  the turn loop?
- are draft messages finalized, cancelled, or replaced on every success,
  no-reply, failure, and cancellation path?
- does `/stop` cancel the correct sender/thread scope?
- do interrupted turns avoid persisting a partial assistant response as if it
  were complete?
- does the user-visible behavior stay consistent across direct messages,
  group chats, and threaded replies?

### Speculative speech

The shared draft updater calls `Channel::prepare_voice_draft` only for sanitized,
leak-checked text in the current assistant phase and only when no hook handlers
are installed. This optional capability prepares audio without sending it. The
pacing wrapper forwards preparation immediately; it still paces final delivery.
Telegram owns one worker per draft identity. Finalization must compare with the
authorized final text and cancellation must drop the worker. Turns with installed
hook handlers prepare speech only after final approval. See
[Telegram voice preparation](../channels/telegram.md#streaming-voice-preparation).

## Health and backoff

Long-running listeners must fail in a way operators can understand. Retryable
platform failures should back off and retry; non-retryable configuration or
authentication failures should surface clearly instead of looping forever.

For listener changes, prove the relevant path:

- healthy listener shutdown on cancellation;
- retryable API failure backs off and resumes;
- non-retryable failure stops or reports a durable configuration problem;
- one stalled channel does not wedge sibling listeners or observer delivery.

## Reviewer checklist

For channel, webhook, or channel-runtime changes, answer these before reviewer
sign-off:

- What transport-specific work remains in the adapter, and why?
- Where does the code first create or receive a `ChannelMessage`?
- Which agent owns the channel alias for this message?
- Does the change reuse the shared dispatch and turn lifecycle?
- If it adds channel-specific lifecycle behavior, what shared hook or
  capability was considered and why is it not enough?
- How are self-loop, addressedness, passive context, and reply intent carried?
- Are media, links, attachments, and tool outputs bounded before they enter
  provider-visible context?
- Does fast acknowledgement, if any, still preserve the same background turn
  behavior as synchronous dispatch?
- What happens on reload, listener cancellation, provider timeout, `/stop`,
  no-reply, and send failure?
- Which focused test or manual smoke proves the boundary that changed?

## Source pointers

Canonical docs:

- [Request lifecycle](./request-lifecycle.md)
- [Runtime state and persistence](./runtime-state-and-persistence.md)
- [Memory and payload lifecycle](./memory-payload-lifecycle.md)
- [Config lifecycle](./config-lifecycle.md)
- [Channels overview](../channels/overview.md)
- [Gateway HTTP API](../gateway/api.md)
- [FND-001: Intentional architecture](../foundations/fnd-001-intentional-architecture.md)
- [Plugin protocol](../developing/plugin-protocol.md)

Key code entry points:

- Channel trait and message shape: `crates/zeroclaw-api/src/channel.rs`
- Ingress context ABI: `crates/zeroclaw-api/src/ingress.rs`
- Channel dispatch and turn lifecycle:
  `crates/zeroclaw-channels/src/orchestrator/mod.rs`
- Runtime turn loop: `crates/zeroclaw-runtime/src/agent/turn/`
- Runtime generic process entry point:
  `crates/zeroclaw-runtime/src/agent/loop_.rs`
- Gateway webhook/chat path: `crates/zeroclaw-gateway/src/lib.rs`
- Channel-plugin webhooks: `crates/zeroclaw-gateway/src/plugin_webhook.rs`
  (HTTP adapter) and `crates/zeroclaw-infra/src/plugin_webhook.rs` (core
  ingress)

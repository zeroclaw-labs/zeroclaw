# History management

The runtime keeps conversation history for each agent session and sends a
provider-facing working history to the model. Two complementary limits operate
on different representations:

1. **Token-budget trimming** acts on the provider-facing `ChatMessage` working
   history and drops oldest whole turns until the estimated context fits the
   token budget.
2. **Whole-turn retention** applies the runtime profile's configured history
   limit to structured `Agent::history` (`ConversationMessage`) and the
   provider-facing `ChatMessage` history used by the legacy agent loop.

Both limits retain turns atomically. A turn starts at a real user message and
includes the assistant response and any tool calls and tool results before the
next user message. Trimming therefore does not split a tool call from its
result. A user message whose text happens to begin with `[Tool results]` is
treated as part of the turn before it, not as a new turn.

## Recalled memory in interactive sessions

The interactive CLI sends recalled memory to the model for the current turn,
including retries. Before reusing the chat history or saving it with
`--session-state-file`, the CLI removes the block it inserted into that turn's
user message. Text you typed or quoted stays in the history. This does not
rewrite messages saved by earlier versions.

## Whole-turn retention

`history_trim::trim_to_recent_turns` enforces the token budget.
`history_trim::trim_to_recent_turn_count` and
`history_trim::trim_conversation_to_recent_turns` enforce the configured turn
limit for the two history representations. Each keeps the newest complete turn
even when the configured value is `0`. This is intentional: preserving a
complete current turn is safer than dropping its newest messages or breaking a
tool exchange.

Leading system messages are retained. When no trim is needed, message order and
shape are left unchanged.

## Token budget

The token budget comes from `ResolvedRuntime::effective_context_budget()`:

- Existing profiles retain the historical 32,000-token budget when neither
  `max_context_tokens` nor `context_compact_ratio` is set, capped by the
  selected model's configured capacity when that capacity is smaller.
- `max_context_tokens` remains an absolute budget. An explicit value of `0`
  disables proactive token-budget trimming.
- Setting `context_compact_ratio` opts into a model-relative budget: the
  selected provider alias/model's `context_window` (or a 32,000 fallback when
  its capacity is unknown) multiplied by the ratio. Values outside `(0.0, 1.0]`
  are treated as unset. When both settings are present, `max_context_tokens`
  is a downward cap on the ratio-derived budget.
- When `history_pruning.enabled` is set with a positive
  `history_pruning.max_tokens`, that value pulls the budget down (never up),
  letting operators trim earlier.
- Every positive effective budget is capped by the selected model's
  *configured* capacity. The 32,000 fallback is a compatibility stub, not
  model truth: when the provider profile declares no `context_window` and the
  runtime profile sets a positive `max_context_tokens`, that budget is honored
  and also becomes the window operand (so a ratio applies to it) instead of
  being clamped down to 32,000. The explicit zero sentinel remains zero and
  continues to disable proactive trimming.

The effective budget is a proactive trimming target, not a hard request limit.
After dropping all eligible older turns, the runtime retains the newest complete
turn even if it remains above that target. It sends the request when the prepared
messages, images, hooks, and tool schemas fit the resolved model context window.
A request that still exceeds that capacity fails before provider dispatch; raising
the proactive target alone cannot make it fit. This capacity check also applies
when proactive trimming is disabled (`max_context_tokens = 0`) and to the final
summary request after the tool iteration limit is reached.

When the system prompt and tool definitions alone reach the budget, no trim can
meet it. The request is still sent if it fits the model context window, but only
the newest turn goes with it, and a warning in the runtime trace names both
numbers. Raise `max_context_tokens` or enable fewer tools to keep older turns.

Capacity and budget are resolved together for the active provider/model route.
Classifier hints and explicit session switches use the same route selection as
provider dispatch, so the next model call, proactive trim, overflow diagnostic,
cost attribution, and client context meter use the selected provider/model and
its resolved pair. If the selected model does not match the model configured on
that provider profile, capacity is treated as unknown instead of borrowing the
profile's metadata for a different model. The internal 32,000 compatibility
fallback remains available for safety calculations, but wire clients receive no
`model_context_window` value for an unknown capacity.

Token counts are estimated by `history::estimate_history_tokens`: roughly four
characters per token plus four framing tokens per message. This is a heuristic,
not a provider tokenizer. Loadable `[IMAGE:...]` markers are charged a fixed
per-image cost only in messages whose images are dispatched: user turns and the
tool results of the current user turn. A tool result's images are the
attachments the tool declared, not marker text in its output. Older tool
results are priced as their message bytes, and system and
assistant text is priced as text.

Proactive token-budget trimming runs before the first provider call of a turn
when history already exceeds the effective budget and at provider-call
boundaries between tool-loop iterations. If a provider reports a context-window
overflow, the existing reactive recovery path retries after trimming to two
thirds of the current estimated history size. It does not derive a new recovery
target from model capacity. Both paths retain whole turns, so neither splits a
tool exchange.

## Whole-turn limit

`max_history_messages` is the legacy name of the history setting in an agent's
runtime profile. In structured agents and the legacy agent loop, its unit is a
complete user turn rather than an individual message row. Tool calls and tool
results remain part of their surrounding turn and do not consume independent
slots.

The default is `50` turns. An explicitly configured value is authoritative,
including `0`; the newest complete turn is still retained. The field name is
kept for schema compatibility and can be renamed in a future schema version.

Channel sender caches remain a separate exception: they count individual
message rows and preserve their existing `0`-means-default behavior.

## Visible trimming

Whenever token-budget trimming or the whole-turn limit drops older turns, the
runtime:

1. Inserts a breadcrumb before the first retained turn so the model knows that
   earlier context was omitted.
2. Emits `HistoryTrimmed` with the number of dropped messages, retained turns,
   and a reason identifying the token budget or turn limit.

The event is surfaced through the active client transport and through the
observer path used by dashboards and event subscribers. Trimming is therefore
not log-only and is not silent to either the model or connected clients.

### Client context in the breadcrumb

A chat message on the gateway's operator WebSocket (`/ws/chat` with the paired
operator token) may carry an optional `trim_context` string next to `content`:

```json
{"type": "message", "content": "…", "trim_context": "Sources read so far: …"}
```

If that turn trims history, the breadcrumb carries the text after its notice,
so it stays in front of the model for the rest of the turn and for later turns,
including a trim that happens between two tool calls of the same turn. A later
trim in a turn that sends `trim_context` replaces the text in the existing
breadcrumb. A turn without it leaves the breadcrumb as it is. The text is
stored with the breadcrumb in the session history.

A [summary compaction](#summary-compaction) counts as a trim here. Its summary
takes the breadcrumb's place and the text follows it: the text this turn sent,
or else the text the breadcrumb already carried. The text is not part of what
the summarizer reads. Beside a summary, a `</summary>` in the text is written as
`&lt;/summary>`, because that marker ends the summary.

Nothing is added to requests until a trim happens. The trim has already changed
the start of the request at that point, so the text costs no extra prompt-cache
miss. The client owns the text, and it is treated like the user's own message
content. The field is limited to 16 KiB. A value that is not a string, or that is
too large, is rejected with `INVALID_TRIM_CONTEXT` or `TRIM_CONTEXT_TOO_LARGE`,
and the turn does not run. A message sent while a turn is running steers that
turn; it does not change the turn's `trim_context`.

The text counts toward the token budget like the rest of the breadcrumb. When
only the newest turn is left, a large `trim_context` can push that request over
the model's context window, and the turn then fails as an oversized newest turn
does today. Keep the text well below the window.

The text stays in the client's own conversation. Delegated agents, subagents,
SOP steps run by another agent and other separate agent runs started during the
turn write their own plain breadcrumb. An SOP step the same agent runs on the
conversation itself keeps the text. A signed-in dashboard chat runs through the
core, which has no breadcrumb context, so it refuses a non-blank value with
`TRIM_CONTEXT_UNSUPPORTED`. On both sockets an absent, null or blank value means
no context.

The legacy `agent::run` path in `loop_.rs` reports count-based trimming through
logs only, without the breadcrumb or `HistoryTrimmed` event. This path serves
interactive use as well as one-shot and non-interactive daemon, cron, subagent,
and SOP callers.

## Summary compaction

In an interactive `zeroclaw agent` session, type `/compact` on its own line
to summarize the turns between the protected opening and the newest turn.
The command works even with automatic summaries off and below both automatic
thresholds. It uses the active model and can incur a provider charge. If no
eligible turns remain, the CLI skips the call. On success it reports the
message count and estimated tokens before and after, and immediately updates
`--session-state-file` when supplied. The summary replaces the original rows
in that file. Keep a copy first if you need the full transcript. For a short
exchange, the summary and its header can take more tokens than the original.

Both manual and automatic summaries use the runtime profile's
`context_compression.protect_first_n`. This example protects the first two
whole turns and leaves automatic summaries off.

```toml
[runtime_profiles.default.context_compression]
enabled = false
protect_first_n = 2
```

The default is `3`. Set `protect_first_n = 0` to allow summarizing from the
first turn. The count starts after the system prompt and any existing summary
or trim notice. Protected turns retain their tool calls and results and stay
out of the summary request. They count toward both retention targets. The
newest turn always has a slot, so at most `max_history_messages - 1` opening
turns are protected, or none for a cap of zero. Regular trims can still
remove opening turns to enforce history limits. Protection applies to the
turns still present when compaction runs.

Automatic summaries are off by default. With `context_compression.enabled = true`,
the runtime checks after a turn's final answer. It runs when the greater of
reported and estimated input tokens reaches `threshold_ratio` of the token
budget, or the conversation exceeds `max_history_messages` whole turns.
When the provider omits usage, the estimate alone determines token pressure.

1. For the token trigger, the runtime targets 80% of the threshold, reserving
   space for the system prompt, tool schemas, summary and protected opening.
   It reduces the target proportionally when reported usage exceeds the
   estimate. For the count trigger, it targets 80% of `max_history_messages`
   including the opening. It keeps the newest whole turns that fit both
   active targets, always keeping at least the newest turn.
2. The runtime sends eligible turns to the active model as a plain-text
   transcript, with no tool definitions, so every provider accepts it. Tool
   results are cut to `tool_result_retrim_chars`, and the transcript is limited
   to its newest `source_max_chars`. The summarizer is told to treat the
   transcript as data, not instructions.
3. It replaces those turns with one summary row in the breadcrumb slot,
   before the protected opening. Later compactions pass the existing summary
   back as `<previous-summary>` and update that same row. The summary is
   capped at `summary_max_chars`. The later
   whole-turn count trim keeps that summary row, and interactive CLI plus
   structured Agent session restore keep it when the persisted breadcrumb
   provenance flag is restored with the transcript.
4. It emits `HistoryTrimmed` with the summarized reason.

With cost tracking configured, the summary call uses the same budget checks
and usage accounting as other model calls. It honors cancellation and gives
up after `timeout_secs` (`0` disables the deadline). If the call fails, times
out, is cancelled or returns nothing, compaction leaves history unchanged.
The regular token-budget and turn-count trims still enforce the hard limits.

When the token budget is `0`, the token threshold applies to the model's
configured context window; with an unknown window the token trigger does not
run. The turn-count trigger still runs whenever compaction is enabled.

Compaction applies to structured agent sessions and the interactive CLI, which
both keep the rewritten history for the next turn. Channel conversations,
one-shot runs and other callers rebuild history from their own stores, so they
keep whole-turn trimming only. Compaction ignores `protect_last_n`,
`max_passes`, `summary_provider`, `identifier_policy` and
`tool_result_trim_exempt`. Setting these to non-default values produces a
`context_compression_unsupported` warning.

## Tool context retention

`keep_tool_context_turns` (runtime profile, default `2`) is the number of
completed turns before the running one whose tool-call and tool-result rows are
still sent to the model. Every older turn is sent as its user prompt and its
closing assistant reply, so the model still sees what was asked and what was
answered without the raw tool output, and user and assistant rows keep
alternating on every provider. A turn that no reply closed (it ended on a call
or a result) is sent as its prompt and one
`[Tool exchange: N tool call(s) — results collapsed]` summary row, so the model
sees that calls were made rather than a prompt answered by nothing. The running
turn is always sent whole because the model needs its own results, so `0` keeps
tool context for the running turn only; the local-model preset's `1` keeps it
for one prior turn as well, and the `unbounded` preset uses `8`.

This is a request-time bound, not a transcript edit. The tool loop builds each
provider request from a collapsed copy; the working history and every store an
owner persists from it (channel sender cache, ACP transcript, CLI session file)
keep all their rows, so raising the value later shows older tool rows again. The
summary row is the pruning marker the providers already recognise, and it only
ever follows a user prompt, so no route sees two assistant rows in a row.

A turn collapses as a unit, in both native (`role=tool`) and prompt-mode
(`[Tool results]` carrier) shapes, so no orphan call or result is created. A
turn that ended on a call or a result keeps only its prompt and the summary. An
assistant row counts as a tool-call carrier when it names a tool the loop can
execute, the same test the loop applies before it runs a call, so an interrupted
exchange (a call whose results never arrived) is still summarised; a reply whose
JSON merely contains a `tool_calls` array naming no such tool, such as a quoted
API trace, executed nothing and is kept whole as the turn's reply.
Leading system messages and the trim breadcrumb are copied through. Rows the
loop itself appends inside a turn belong to the turn they interrupt and do not
open a new one for retention: its mid-turn feedback row (`[Tool call parse
error]`, user-role because no tool call id exists to attach it to) and the
prompt of each live SOP step (`[SOP: …]`), so a caller that resumes after its
steps still sends the tool round that opened its turn. Two loops that run on the
caller's own history as part of the caller's turn never collapse: live SOP steps
and the skill-review fork, since each step or review prompt is a user row and
the caller's turn would otherwise look older from inside them. The first request of a turn that collapses anything logs a `Tool
context collapsed` record with the row and turn counts; no `HistoryTrimmed`
event is emitted because no turn is lost.

On channels the same key also decides whether the current turn's tool rows are
persisted into the sender cache at all (`0` skips them).

## Pairing safety

Whole-turn retention is the primary tool-pairing guarantee: a tool call and its
result belong to the same turn and are retained or dropped together. The orphan
sweep remains a final safety net for histories that were already inconsistent,
such as restored or externally modified sessions.

Tool-result length limits are separate. `max_tool_result_chars` bounds an
individual result when it is recorded; it does not trim conversation history.
Provider-side context enforcement is also separate, though a provider overflow
can trigger the runtime's reactive token-budget trim.

## Scheduled jobs bound to a conversation

An agent cron job with `session_target = "main"` belongs to the conversation
it was created from. When `cron_add` creates such a job during a channel turn,
the runtime records that conversation beside the job. The record comes from
the turn the tool call is running in. No tool argument can set or change it,
and it does not appear in what `cron_list` or the cron API return.

Each scheduled run of a bound job then does two things:

- It loads the conversation's history as context, between the system prompt
  and the job's own message, in the same cleaned form a channel turn sends.
  When the history ends with a message nobody has answered yet, the job's
  message is joined to it, as consecutive user messages are in a channel
  turn. Work after the run (skill creation and skill review) still sees only
  the job's own message: the earlier text stays with the turn it came from.
- When the run completes with something to say, it appends one exchange to
  the conversation: the job's message, prefixed `[cron:<id> <name>]`, and the
  reply. The append goes through the writer the channel's own turns use, so
  nothing is lost when a channel turn is in progress at the same moment, and
  the next message in that conversation sees what the job said.

The binding selects history only. Where the result is delivered is still the
job's `delivery` settings, and the job gains no access to any other
conversation or to another agent's conversations. Four rules keep it that
way:

- **Manual runs.** A manual run returns the job's output to whoever triggered
  it, so it uses the conversation only when it is triggered from that same
  conversation (`cron_run` during one of its turns). Triggered anywhere else,
  including the gateway and RPC, the job runs without the conversation.
- **Output.** A run's output can repeat what was said in the conversation, so
  the agent's cron tools show it only there. `cron_runs` leaves out the
  output of every run tied to a conversation (any `persistence` other than
  `not_bound`) and marks it `output_withheld`, unless the call is made from
  the conversation the job is bound to. `cron_list` and the answer of
  `cron_update` do the same for a bound job's `last_output` and mark it
  `last_output_withheld`. When a job loses its binding, its `last_output` is
  cleared, and the output of its earlier bound runs stays withheld from every
  conversation. A run that started before the binding was removed leaves no
  `last_output` behind. Status, timing and the outcome fields stay visible
  everywhere. Rescheduling or
  resuming a bound job from elsewhere keeps the binding and can make it run
  sooner, but its output still reaches only the conversation and the job's
  delivery target. The operator surfaces (the CLI, the gateway cron API and
  RPC) show run output in full.
- **Edits.** Changing what a bound job is told, what it may use, or where its
  output goes (`prompt`, `name`, `delivery`, `model`, `allowed_tools`,
  `uses_memory`, `session_target`) from anywhere other than its conversation
  removes the binding. Pausing, resuming, and rescheduling keep it.
- **Ownership.** The conversation belongs to the agent the job is stored
  under, on the channel it arrived on. If configuration later hands the job
  to a different agent, or hands that channel to a different agent, the job
  no longer reaches the conversation.

A `main` job with no recorded conversation still runs, without conversation
context. That covers jobs declared in configuration (declaring an existing
job there removes its binding), jobs created outside a channel conversation
(the gateway, the CLI, ACP), jobs created before this behaviour existed, jobs
switched to `main` by `cron_update`, and jobs that lost their binding to an
edit. The runtime does not pick a conversation on
the job's behalf. `isolated` jobs are never bound.

A run that finishes while a channel turn is still in progress in the same
conversation lands between that turn's message and its reply. Both are kept;
the conversation then reads as the two exchanges interleaved, as it does when
two channel turns overlap.

Each run records the result in the `persistence` field of its run record:

| Value | Meaning |
| --- | --- |
| `not_bound` | No conversation applies to this run. |
| `persisted` | The run's exchange was appended to the conversation it ran with. |
| `skipped` | The run had its conversation but left nothing to record: it failed, or it deliberately said nothing (`NO_REPLY`, or an empty reply). |
| `failed` | A conversation is recorded for the job, but it could not be reached before the run or written after it: the agent is not serving that channel in this process, the job now runs under a different agent, or the history could not be read or written. |

The scheduler and the channels start independently. For the first 60 seconds
after the scheduler starts, a scheduled run of a bound job waits for the
agent's channels to start serving, so a job that is overdue when the daemon
starts still runs with its conversation. After that window a run does not
wait: if the agent's channels are not serving, it runs without the
conversation and records `failed`.

## Settings with no effect

These runtime profile settings are accepted for compatibility but nothing in
the runtime reads them, so changing them does not change what is sent to the
model:

| Setting | Status |
|---|---|
| `history_pruning.keep_recent` | No effect. No runtime path reads it. |
| `history_pruning.collapse_tool_results` | No effect. No runtime path reads it. Use `keep_tool_context_turns` to control how much tool output older turns carry. |
| `context_compression.protect_last_n`, `max_passes`, `identifier_policy`, `tool_result_trim_exempt` | No effect. [Summary compaction](#summary-compaction) does not read them. |

`history_pruning.enabled` and `history_pruning.max_tokens` are not in this list:
together they can lower the token budget, as described in
[Token budget](#token-budget). To bound context, use `max_context_tokens`,
`context_compact_ratio`, `max_history_messages`, and `keep_tool_context_turns`.

`context_compression.summary_provider` is not in this list. Summary compaction
does not read it either, but it selects the provider that writes dashboard
conversation titles for an agent that sets no `summary_provider` of its own.

Config validation reports a `context_compression_unsupported` warning for each
of those four `context_compression` fields, and for `summary_provider`, that a
profile sets to a non-default value. Enabling summary compaction does not
produce it. The warning is logged when the config loads and returned to
dashboard callers. The two `history_pruning` settings above produce no warning.

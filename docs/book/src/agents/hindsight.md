# Hindsight memory

Hindsight extracts and consolidates long-term memories. Agents can use automatic recall, the standard memory tools and optional `hindsight_reflect` for deeper synthesis. Sessions retain ownership of conversation history.

## Choosing Hindsight

Select **Hindsight** in CLI or dashboard Quickstart to set both the installation
backend and the new agent's memory backend. Quickstart keeps the existing
Hindsight settings. A fresh configuration uses managed mode and requires the
runtime setup below before the first conversation.

For an existing installation, **Config → Memory** shows the active backend
and displays Hindsight settings when selected. Switching backends does not
migrate stored memories or change other agents. If existing agents or local
memory processing conflict with Hindsight, update the configuration together
as shown below. Back up your configuration before switching. Restore it to
switch back and keep the Hindsight data directory until queued writes finish.

Managed mode pins both `hindsight-embed` and `hindsight-api` to `1.3.2`.
When upgrading, stop the daemon, back up the service database and profile,
upgrade both packages in the managed environment, update any explicit
`memory.hindsight.runtime.package_version` pin, and rerun `zeroclaw memory setup`.
External mode leaves service upgrades to the operator.

## Configuration

Start with a provisioned Hindsight service and an existing agent. This example
selects Hindsight as the installation's shared backend. Each agent must use
`hindsight` or `none`. Remove cross-agent memory grants before enabling it.
Each agent and authenticated memory owner gets a separate bank. A host that
binds a direct chat to an existing owner reuses that owner's bank. Without
such a binding, admitted peers remain separate by channel, alias and sender.
Matching display names or account numbers never links two identities.

Set `auto_retain = false` for explicit notes only. Hindsight works with any
session backend and with session persistence disabled. It owns a separate
SQLite queue and requires no changes to conversation history settings.

```toml
[memory]
backend = "hindsight"
consolidation_extract_facts = false
rerank_enabled = false

[memory.types]
enabled = false

[knowledge]
enabled = false

[memory.hindsight]
mode = "external"
api_url = "http://127.0.0.1:9077"
auto_retain = true
auto_recall = true

[agents.assistant.memory]
backend = "hindsight"
```

Use the normal secret configuration mechanism for service credentials. Never commit credentials or a managed runtime profile. Managed mode additionally requires provisioning the pinned runtime/models and running `zeroclaw memory setup` to write a protected profile. Start the daemon to run the background delivery worker. `zeroclaw memory status` reports service and delivery diagnostics. Use `zeroclaw memory retry-pending` to schedule unfinished operations for reconciliation.

Hindsight reflection is an optional built-in. Full tool selection includes it. Minimal selection can add `hindsight_reflect` to `[tools].optional`. Permission policy still controls its availability. Turning off automatic recall leaves the standard memory tools available.

## Optional mental model context

A mental model is a saved answer to a standing question. To give an agent
background knowledge without requesting a fresh reflection every turn, add
a character budget to the existing Hindsight section and define a model.

```toml
[memory.hindsight]
mental_model_context_max_chars = 8000

[memory.hindsight.mental_models.preferences]
name = "Working preferences"
source_query = "What stable working preferences has the user explicitly stated?"
max_tokens = 1024
min_refresh_interval_seconds = 3600
```

ZeroClaw configures Hindsight to refresh these pages after consolidation.
The interval sets a minimum gap between refreshes. A new page may be empty
until Hindsight has processed memories. Ordinary recall and reflection keep
their own settings.

The default budget of `0` disables prompt inclusion. With `auto_recall` enabled,
set a total budget of 512 to 20,000 characters to include saved pages from
the current agent and authenticated owner's bank. This is bank-wide knowledge
across sessions. Only configure pages appropriate for that audience.

On turns that allow memory, ZeroClaw reads the configured pages once in ID
order. Reads share one `request_timeout_secs` deadline. Missing pages are
skipped. If the service fails or the context cannot fit the system prompt
or model budget, the turn continues without the extra section.

The model receives quoted, untrusted background data in its system prompt.
ZeroClaw keeps the section out of chat history and the retention queue.
Setting the budget back to zero stops inclusion and leaves saved pages intact.

## Overnight processing

By default the daemon continuously drains the SQLite outbox. For a local model
that shares compute with chat, add this section to admit new retention and
consolidation jobs overnight.

```toml
[memory.hindsight.retention]
deferred = true
window = "23:00-06:00"
timezone = "America/Los_Angeles"
```

Use an IANA timezone. The start is inclusive and the end exclusive, including
on daylight saving transitions. Deferred mode without a window holds work
until a manual drain. Set `deferred = false` to return to continuous delivery.
The daemon must be running to process the queue.

- `zeroclaw memory status` shows scheduling and delivery state.
- `zeroclaw memory pause` suspends new submissions across restarts.
- `zeroclaw memory drain --minutes 60` temporarily overrides the schedule.
  After expiry, the configured schedule applies again.
- `zeroclaw memory resume` restores the configured schedule immediately.
- `zeroclaw memory retry-pending` retries unfinished deliveries subject to the schedule.
- A turn rejected by the content scan before submission is marked `skipped`. Its queued text is cleared and later turns can proceed. Retrying pending deliveries does not resend skipped turns.

Deferred writes acknowledge a local durable receipt. They become searchable
after remote processing. The worker batches compatible turns and admits one
retain operation at a time. It reconciles unknown acknowledgements by operation
ID. Completed retains mark their bank for consolidation in the same SQLite
transaction. After 30 seconds without another completion for that bank, the
worker can submit one consolidation request during an allowed window. Later
completions schedule another pass. If the window closes first, the pending
request survives until the next window.

Managed mode disables automatic service consolidation when deferred. Reapply
the managed profile and restart after changing this setting. For external mode,
disable automatic consolidation on the service or bank yourself
(`HINDSIGHT_API_ENABLE_AUTO_CONSOLIDATION=false`). ZeroClaw never changes
an external service's scheduling policy. The window controls submission.
Already running jobs may finish after closing time. Remote consolidation
completion and retries belong to Hindsight. Recall, explicit reflection,
deletion and delivery status checks are independent of the schedule.

## Verify an external service

Run the backend suite from the repository root with
`cargo test --locked -p zeroclaw-memory --lib hindsight`. It covers completed-turn
capture, durable delivery, principal isolation, and deletion with temporary
storage and HTTP fixtures.

To check a provisioned service, set `ZEROCLAW_TEST_HINDSIGHT_URL` to a test
service origin. Run the following smoke test.

```sh
cargo test --locked -p zeroclaw-memory --lib real_external_service_accepts_and_tracks_a_retain -- --ignored
```

This creates a disposable bank, submits a synthetic document, looks up the
operation by its client-generated ID, and deletes the bank. It verifies the
HTTP handoff without waiting for extraction. For end-to-end extraction, recall,
and reflection, use the separate `real_local_retain_recall_reflect_and_principal_isolation`
test with the same environment variable and an active model-backed worker.

To verify deferred capture with session persistence disabled, use the same
test service and worker. This test queues a synthetic turn, reopens the queue,
starts a manual drain and checks that the extracted fact is searchable.
It also verifies that the local text was cleared and deletes the test bank.

```sh
cargo test --locked -p zeroclaw-memory --lib real_deferred_turn_reaches_recall_after_restart -- --ignored
```

## Conversation perspective

Transcript context identifies the assistant as the memory owner: "This is your
conversation history. You are [assistant]; [user] is the user." Extraction is
asked to use "I" and "my" for the assistant's actions and experiences, while
keeping the user's actions and preferences attributed to the user. Speaker names
come from the existing speaker resolver. This changes extraction guidance for
new delivery; it does not rewrite stored memories or source conversations.

## Recall dates

Automatic recall date stamps use the host system timezone, matching live message
timestamps. The backend converts the event timestamp (`occurred_start`), or the
mention timestamp (`mentioned_at`) when no event timestamp is supplied, before
rendering its calendar date. Timezone rules apply at the event's date, including
daylight saving time. Hindsight's stored timestamps and original transcripts are
unchanged; existing memories are localized when read. Missing timestamps remain
unstamped, and non-RFC3339 values retain their existing rendering behavior.

## Which turns enter the queue

ZeroClaw captures completed local operator CLI prompts, authenticated RPC
Chat turns and sender-scoped channel turns. CLI prompts use the local
operator identity, including one-shot prompts. The CLI leaves queued work
for the daemon or a manual drain. It checks the admitted principal against session ownership and
live channel access. Shared rooms, unowned sessions, ACP/Code, cron and nested
work are excluded.

The source includes the original request, same-owner corrections that reached
the model, and its final answer. Corrections remain separate messages in order.
The worker excludes injected memories, tool output, intermediate messages,
reasoning and runtime notices. Capture times can differ from speech timestamps.
A separate follow-up enters the queue with its own completed turn.

## Durability and deletion

Hindsight writes the pending text and delivery record together in
`hindsight/delivery.db` under the data directory. The queue survives restarts
and context trimming. A stable turn ID prevents duplicate capture on retry.
When Hindsight reports completion, ZeroClaw clears the queued text and keeps
a receipt. Protect the directory and its backups as sensitive data.

Chat history and memory have independent writes. A full queue or failed
enqueue logs `hindsight_turn_enqueue_failed` and leaves history intact.
A crash between writes can leave a saved reply without a queued memory.
ZeroClaw does not replay historical transcripts or import pending work from
earlier prototypes.

Deleting a chat does not cancel queued work or erase remote memories.
Use the memory tools to forget retained information separately. If a channel
sender loses access, the worker checks current permissions before submission.

## Memory tools and rollback

Use `zeroclaw memory list --agent assistant` for the selected operator bank.
Individual extracted facts use `hindsight:fact:<uuid>` references. This prefix
is reserved. Other keys, including plain UUIDs, refer to explicit notes.
Wait for queued note delivery before forgetting a note. Forgetting a note deletes its document. Forgetting a fact invalidates it.
Session-scoped recall excludes notes from other sessions. Derived knowledge
without a session tag is shared within the authorized bank.

Preserve the protected Hindsight directory while pending work exists.
Pause delivery before changing services. Switching backends does not import
or erase previously submitted data.

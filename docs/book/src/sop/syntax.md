# SOP Syntax Reference

SOP definitions are loaded from subdirectories under `sops_dir`, which is unset by default, so runtime SOP execution is off until an operator opts in. Set `sops_dir` to a directory to enable it: a relative value resolves against the install root (the directory holding `config.toml`), so the documented `shared/sops` yields `<install>/shared/sops`, the same directory the SOP author writes to. An absolute or `~`-prefixed value is used as-is. Setting it back to `""` (or leaving it unset) disables runtime SOP execution; CLI commands still fall back to `<install>/shared/sops` for offline inspection.

## 1. Directory Layout

```text
<shared>/sops/
  deploy-prod/
    SOP.toml
    SOP.md
```

Each SOP must have `SOP.toml`. `SOP.md` is optional, but runs with no parsed steps will fail validation.

## 2. Authoring Boundary

The file-backed representation still contains a manifest file plus `SOP.md`.
This page intentionally does not enumerate manifest fields or provide
hand-authored manifest examples.

Use this page for the syntax that remains visible when reviewing, validating, or
debugging SOPs: `SOP.md` step bullets, trigger field summaries generated from
the runtime schema, and `condition` expressions. Before running a generated or
checked-in SOP, validate it with `zeroclaw sop validate <name>`.

`SOP.toml` carries the SOP's identity (`name`, `description`, `version`), its
`triggers`, its owning `agent`, and its execution knobs.

`agent` names the configured agent alias that `execute` steps run as; an
individual step's own `agent` overrides it, and the resolved alias must be a
configured agent with `enabled = true`. **A SOP with any headless trigger
(cron, mqtt, webhook, amqp, filesystem, calendar, peripheral, channel) must
resolve an owner for every `execute` step**, from one level or the other:
validation blocks the save otherwise. Those triggers fire with no agent turn to
inherit an identity from, and an unowned step is refused at dispatch rather than
run as an unrelated agent.

`manual` triggers are the one case validation only warns about, because they
start from both sides: through `sop_execute` the calling agent owns the run, so
no `agent` is needed, while the dashboard's run endpoint starts the same
procedure with no agent behind it. That endpoint refuses an unowned procedure
(see [Manual](./fan-in/manual.md)), so declare `agent` on any SOP you intend to
start from the dashboard.

The concurrency-admission fields govern what happens when a trigger arrives
while this SOP's execution slots are full:

| Field | Default | Effect |
|---|---:|---|
| `max_concurrent` | `1` | Maximum runs of this SOP *executing* at once. A run parked at a HITL approval or a deterministic checkpoint releases its slot, so it does not count against this. |
| `admission_policy` | `parallel` | How a trigger that cannot admit right now is handled (see below). |
| `max_pending_approvals` | `0` (unlimited) | Upper bound on runs of this SOP parked at a HITL approval simultaneously. Past the bound, further triggers are deferred (backpressure), never silently dropped (except under `drop`). |

A global ceiling applies on top of `max_concurrent`: `max_concurrent_total` in the
`[sop]` config section (default `4`) caps executing runs across **all** SOPs. A run
starts only when both its SOP's `max_concurrent` and the global cap have a free
slot, so raising a SOP's `max_concurrent` above `max_concurrent_total` admits no
more runs. Parked runs release their slot under both limits, unless their parked
state could not be saved, and need a free slot under both again to resume. An approval that finds them full is refused and leaves
the run parked, so approve it again once a slot frees. Under the default
`approval_timeout_action`, nothing retries it for you.
The refusal a trigger gets at capacity (`execution slots full`) names the SOP but not
the limit, and `zeroclaw sop show` reports only the SOP's own `max_concurrent`. If
fewer runs of that SOP hold a slot than its `max_concurrent`, the global cap is
the one in effect. See the [config reference](../reference/config.md) for the
`[sop]` settings.

An optional `[decision]` table lets a decision model gate each matched event
and choose the run's execution mode. See [Decision models](./decision-models.md).

`admission_policy` values (`SopAdmissionPolicy`, snake_case):

- `parallel` (default) - admit up to `max_concurrent`; a trigger that cannot admit
  now is **deferred** (surfaced for backpressure/redelivery on the trigger's
  transport), never silently dropped. Best for independent work (e.g.
  PR-approval SOPs).
- `hold` - serialize: admit only when no run of this SOP is active or parked;
  other triggers are deferred. For pipelines whose pre-approval steps must not
  overlap.
- `coalesce` - collapse a concurrent trigger onto the already-in-flight run (the
  in-flight run's latest state already covers it).
- `drop` - legacy fire-and-forget: a trigger that cannot admit is dropped.
  Explicit opt-in only; never the default.

A deferred trigger's recovery is transport-dependent - there is no in-engine
durable pending-trigger queue in this version (that is a separate follow-up):

- **AMQP** (`durable_ack = true`, SOP-only dispatch): the delivery is nacked
  (`requeue = true`) so the broker retries it once there is room.
- **AMQP combined `sop_and_agent_loop`**: the agent side already consumed the
  delivery, so a backpressured SOP overflow is logged loudly and ACKed (not
  redelivered), to avoid double-running the agent side.
- **MQTT / cron / filesystem / channel-router** (and any other headless source
  that only logs its dispatch results): no per-message redelivery, so a
  deferred trigger is dropped after a loud log (the next
  scheduled/published/observed trigger is the only recovery).

```toml
[sop]
name = "deploy-prod"
description = "Production deploy with approval"
version = "1.0.0"
max_concurrent = 1
admission_policy = "hold"
max_pending_approvals = 8

[[triggers]]
type = "manual"
```

Approval broker groups and policies live in the main ZeroClaw config, not in
per-SOP `SOP.toml` files. A step can reference a configured policy by name with
`- policy: prod` in `SOP.md`:

```toml
[sop.approval.groups.release]
members = ["http:<paired-token-subject>", "agent:release-bot"]

[sop.approval.policies.prod]
required_group = "release"
quorum = 2
escalation_route = "oncall"
```

`[sop.approval.groups.*]` members are approval identities, not account names.
Members may be source-qualified (`http:<subject>`, `ws:<subject>`,
`agent:<alias>`) to grant approval rights on one transport only, or bare
(`ZeroClawOperator`) to grant any source carrying that identity. HTTP and WebSocket
approval surfaces use the paired-token subject; the current CLI approval path
(`zeroclaw sop approve`) is anonymous and cannot satisfy `cli:<user>`
membership yet.

The paired-token subject is the lowercase SHA-256 hex digest of the bearer
token. After pairing, copy the digest from the canonical
`gateway.paired_tokens` entry, or compute it from the bearer token without
putting that secret in shell history. Rotating a paired token creates a new
subject, so update every approval-group membership that references the old
digest as part of the same rotation.

## 3. `SOP.md` Step Format

Steps are parsed from the `## Steps` section.

```md
## Steps

1. **Preflight** — Check service health and release window.
   - tools: http_request

2. **Deploy** — Run deployment command.
   - tools: shell
   - requires_confirmation: true
   - policy: prod
   - input: {"type":"object","required":["version"],"properties":{"version":{"type":"string"}}}
   - output: {"type":"object","required":["digest"],"properties":{"digest":{"type":"string"}}}
   - next: 3
```

Routing and approval bullets can be combined in the same `SOP.md` steps:

```md
## Steps

1. **Classify event** — Inspect the incoming payload.
   - output: {"type":"object","required":["severity"],"properties":{"severity":{"type":"string"}}}
   - when: $.steps.1.severity == "critical"
   - next: 2

2. **Prepare summary** — Build the operator-facing remediation plan.
   - depends_on: 1
   - on_failure: retry:2
   - next: 3

3. **Approval gate** — Require explicit approval before changing state.
   - kind: checkpoint
   - requires_confirmation: true
   - next: 4

4. **Apply remediation** — Execute the approved action.
   - tools: shell
   - allow-tools: shell
   - on_failure: goto:5

5. **Notify operator** — Send a failure notice for follow-up.
   - tools: http_request
```

Parser behavior:

<!-- >>> generated:sop-parser-behavior by `cargo generate sop-syntax` - do not edit <<< -->
- The `## Steps` section is parsed until the next level-two heading.
- Numbered items (`1.`, `2.`, ...) define step order.
- Leading bold text (`**Title**`) becomes the step title; the remaining text becomes its body.
- `- tools:` maps to `suggested_tools` and provides advisory tool names for the step.
- `- allow-tools:` (or `- allow_tools:`) defines an explicit per-step tool allow-list.
- `- deny-tools:` (or `- deny_tools:`) defines an explicit per-step tool deny-list.
- `- requires_confirmation: true` enforces approval for that step.
- `- kind:` accepts `execute` (default), `checkpoint`/`approval`, or `capability`; a checkpoint pauses deterministic execution, while `requires_confirmation: true` requires approval in any execution mode.
- `- capability:` names the deterministic capability used by a `kind: capability` step.
- `- with:` supplies the structured input for a capability step.
- `- input:` attaches a JSON Schema-like input contract to the step boundary.
- `- output:` attaches a JSON Schema-like output contract to the step boundary.
- `- when:` is evaluated against accumulated completed-step outputs after the current step finishes. A false guard bypasses `switch` and explicit `next`, taking the linear successor or completing when the step is terminal or has no successor. With a true or absent guard, a non-empty `switch` takes precedence over `next`; without a switch, an explicit `next` is used before terminal or linear routing.
- `- next:` routes to an explicit successor only when the top-level `when` allows routing and no `switch` ports are declared; ineligible routed steps are marked `skipped` and leave the run `pending` instead of dispatching.
- `- terminal: true` completes the run instead of advancing to another step; the final step also completes when it has no linear successor.
- `- depends_on:` (or `- depends-on:`) lists prerequisite steps for a non-linear run.
- `- switch:` defines ordered `name>condition>step` ports for multi-branch routing. With a true or absent top-level `when`, the first matching port wins; an unmatched switch completes the run, and `next` plus the linear successor are ignored. A false top-level `when` bypasses switch evaluation.
- `- on_failure:` (or `- on-failure:`) accepts `fail`, `retry:<count>`, or `goto:<step>` and is enforced for reported step failures and output-schema failures.
- `- mode:` overrides the SOP execution mode for that step.
- `- agent:` overrides the parent agent alias for that step.
- `- call:` adds a JSON planned tool call to the step when the value parses as a planned call.
- `- prompt:` sets the approval-gate notice template.
- `- policy:` names an approval-broker policy in `[sop.approval].policies`; the policy gates approval through required-group membership and quorum. An absent policy fails closed rather than clearing on a single approval, while omission leaves the gate unpoliced.
- `- edit:` opts a checkpoint into editing the named field before resume.
- `- decide:` makes the step a conditional part: a yes/no question the SOP's `[decision]` model answers about the triggering event when the run starts. The step runs only on yes; on no it is recorded as skipped and the run continues. If the model cannot answer, or its gate or mode answer is unusable, the step runs.
- `- unless_decided: N` skips the step when step N's `decide` question was answered yes, so one decision can switch between alternative sets of steps.
- Unrecognized sub-bullets and other non-empty continuation lines are appended to the step body.
<!-- >>> end generated:sop-parser-behavior <<< -->

### Copyable conditional-routing example

This complete `SOP.md` routes critical alerts through an approved remediation
step while recording other alerts without remediation:

```md
# Alert triage

Classify an incoming alert, remediate critical alerts, and notify the operator.

## Steps

1. **Classify alert** - Normalize the incoming alert severity.
   - output: {"type":"object","required":["severity"],"properties":{"severity":{"type":"string"}}}
   - when: $.steps.1.severity == "critical"
   - next: 3

2. **Record routine alert** - Add the non-critical alert to the incident log.
   - tools: shell
   - next: 4

3. **Remediate critical alert** - Run the approved remediation command.
   - tools: shell
   - requires_confirmation: true
   - on_failure: retry:2
   - next: 4

4. **Notify operator** - Send the outcome to the operations channel.
   - tools: http_request
```

When step 1 outputs `{"severity":"critical"}`, its guard matches and `next`
jumps to step 3. Any other severity falls through to step 2, whose explicit
`next` skips remediation and joins the critical path at step 4.

The loader only discovers a directory that also contains a `SOP.toml`, so pair
the steps above with this manifest in `<sops_dir>/alert-triage/`:

```toml
[sop]
name = "alert-triage"
description = "Classify an incoming alert, remediate critical alerts, and notify the operator."

[[triggers]]
type = "manual"
```

Then run `zeroclaw sop validate alert-triage`, which reports the SOP as valid.

### `[sop.approval]` policies and route delivery

A policy may also route its approval out of band to a channel, so an approver can
act without watching the surface that started the run:

```toml
[sop.approval.policies.prod]
required_group = "release"
quorum = 2
# Delivered when a run PARKS at a gate this policy governs.
request_route = "discord.ops:123456789012345678"
# Delivered only if that gate later TIMES OUT (a distinct second route).
escalation_route = "discord.oncall:987654321098765432"
```

Both routes are `channel:recipient`: `channel` is a configured channel's map key
(`<channel>.<alias>`, or bare `<channel>` for a singleton) and `recipient` is that
channel's addressee (a Discord channel id, a chat id, ...). Delivery is best-effort
and never blocks or clears the gate - the approval itself still comes back through
an authenticated approve/deny surface whose principal can satisfy the policy's
group and quorum requirements. Routes fire only in the daemon (where channels are
configured); leave them unset (or empty) to notify only the originating surface,
which is the default.

Route delivery has no durable retry queue. A daemon exit before the asynchronous
send completes, or a channel send failure, can lose the notice without changing
the parked gate. Operators can inspect pending runs with `zeroclaw sop pending`
and contact an eligible approver through an authenticated approval surface.

Approval groups that grant channel-native approvers must use the channel-qualified
member form `channel:<channel-key>:<sender>`, for example
`channel:discord.ops:123456789012345678`. Unscoped members such as `channel:123` or
bare `123` do not match channel approvals because sender ids can overlap across
platforms and channel aliases.

### Deterministic checkpoints: approval and resume

A deterministic run paused at a `kind: checkpoint` step is resolved by the SAME
approve/deny surfaces as an approval gate (`zeroclaw sop pending` lists both,
distinguished by `kind`). On approve, the engine resumes the run and drives any
following `kind: capability` steps headlessly to the next pause or completion -
so a `checkpoint -> capability` tail (e.g. posting an approved draft) executes
without a live agent turn. On deny, the run is cancelled. Both resolutions are
recorded in the approval ledger. A checkpoint step may carry `- policy:`; the
same policy's required-group membership and quorum apply before the checkpoint
decision resolves. If that policy names `request_route`, the daemon sends the
out-of-band checkpoint notice there. `escalation_route` remains the timeout route
for timed approval gates; checkpoint pauses do not currently schedule a
checkpoint-specific escalation timeout.

Two further checkpoint resolutions let a reviewer shape the draft instead of
just gating it (both ledger-audited like approve/deny):

- **Edit (amend)** - opt-in via an `- edit: <field>` bullet on the checkpoint:
  the approver may replace that field of the piped value with their own text
  before the run resumes (on Discord, an Edit button opens a modal pre-filled
  with the current value). The checkpoint's recorded output carries the
  human-approved text; the predecessor step keeps the model's original for the
  audit trail. The ledger row records `decision: amend`.
- **Revise** - offered automatically when the checkpoint's predecessor is an
  `llm.generate` step: the approver sends guidance, the engine re-runs that
  step with the guidance framed as reviewer feedback (`revision_feedback`,
  carried in the step's static config plane - the untrusted payload framing is
  unchanged), replaces the draft, and re-presents the gate. Every gate
  presentation the run makes carries a unique revision (each revise bumps it,
  and so does each later checkpoint's first park); prompt references become
  `<run_id>#<rev>`, and an answer on a superseded prompt - an older draft, or
  an earlier gate's leftover buttons - is refused. Capped at 3 revisions per
  gate; a failed re-draft keeps the previous draft parked and answerable. The
  ledger records `decision: revise` with the guidance as the reason.

### Injected-adapter capabilities

Two `kind: capability` steps perform real side effects through adapters the daemon
injects at engine build; without a daemon (CLI validation, tests) they fail closed
with a clear message, like `shell.exec`:

- **`llm.generate`** - one bounded model call as a pipeline step (no tools, no
  agent loop), on the default agent's resolved model provider. Authored fields in
  `with:` - `instruction` (required), `system`, `output_key` (default `text`),
  `echo` (payload fields copied into the output for downstream piping). The piped
  event payload is delivered inside an explicit untrusted-content frame and is
  never read as configuration. Inside a Goal, its model call is charged to the
  Goal and ordinary spending limits; a Goal stop ends the run without routing
  through `on_failure`.
- **`forge.comment`** - posts a comment to a git-forge issue/PR through the git
  channel's outbound path (provider-agnostic: GitHub / Gitea / Forgejo). Input
  fields: `repo` (`owner/repo`), `number`, `body`, and optional `channel`
  (`git.<alias>`; defaults to the single configured git channel).

Together with a checkpoint they form a headless review pipeline:

```md
1. **Draft** - kind: capability / capability: llm.generate
   - with: { instruction = "...", output_key = "body", echo = ["repo", "number"] }
2. **Approve** - kind: checkpoint / policy: triage
3. **Post** - kind: capability / capability: forge.comment
```

**Where the adapters are wired.** The real adapters (`llm.generate`'s model
provider, `forge.comment`'s git channel, and a checkpoint policy's out-of-band
approval route) are injected only on the **daemon / channel-start** path, which
is the only path with a configured channel map and model of record. Standalone
agent runs and CLI SOP execution build the engine without them, so these
capabilities and routes are **fail-closed** there: `llm.generate` /
`forge.comment` report a clear "requires an injected adapter" failure rather than
acting, and a checkpoint's route notice is a log-only no-op. This is the same
fail-closed model as `shell.exec`; run a pipeline that needs these capabilities
under the daemon.

An `llm.generate` adapter must implement `generate_goal_accounted` to run
inside a Goal. An adapter without Goal usage reporting fails the step without
sending a model request.

### Step Contract Enforcement

Step contracts are optional. When present, `input` and `output` accept a compact
JSON object with `type`, `required`, `properties`, and `items` fields. The
supported primitive types are `object`, `array`, `string`, `number`, `integer`,
`boolean`, and `null`.

The `[sop]` config controls enforcement:

| Field | Default | Effect |
|---|---:|---|
| `step_schema_enforce` | `true` | Validate declared step input/output schemas at engine boundaries. |
| `step_scope_enforce` | `false` | Treat per-step tool scopes as enforced filters instead of advisory hints. |
| `step_mandatory_tools` | `["sop_advance", "sop_approve", "sop_status"]` | Keep lifecycle tools available while scope enforcement is enabled. |
| `max_step_visits` | `256` | Stop routed runs that revisit one step too many times. |
| `max_step_retries` | `2` | Limit retries requested by a step failure policy. |
| `untrusted_payload_max_bytes` | `8192` | Cap untrusted trigger topic/payload text at a UTF-8 character boundary; `0` disables the cap. |
| `untrusted_input_guard` | `"warn"` | Prompt-guard action for untrusted trigger input: `warn`, `block`, or `sanitize`. |
| `untrusted_guard_sensitivity` | `0.7` | Sensitivity used by prompt-guard screening and outbound redaction. |
| `untrusted_frame_warning` | `true` | Include explanatory warning text in the untrusted-content frame. Frame boundaries remain enabled. |
| `untrusted_outbound_redact` | `true` | Enable shared outbound redaction for SOP content-safety consumers. |
| `procedural_memory_enabled` | `false` | Register the `sop_workshop` tool for proposal capture, review, and explicit SOP write-back. |

Schema enforcement fails closed: invalid step input prevents the step from
starting, and invalid step output is routed through the step's `on_failure`
policy. Routing enforcement replaces linear `current_step + 1` advancement in
LLM and deterministic runs. Tool-scope enforcement narrows the live step turn's
available tools and blocks scoped-out calls at dispatch.

Untrusted trigger topic and payload text is capped, normalized, screened, and
framed before it reaches step context. Framing is always on; the warning text can
be hidden, but raw external trigger text is not interpolated into the model
context.

Procedural memory is opt-in. When enabled, `sop_workshop` can create and inspect
stored SOP proposals, capture completed run context into a candidate procedure,
and apply an approved proposal to `SOP.toml`/`SOP.md`. Write-back only happens
through the explicit `apply` action. To update an existing SOP, use the name
from its manifest, including names written entirely in non-Latin scripts.
The update goes to the directory from which the SOP was loaded.

For `propose`, supply `sop_name` and `procedure_markdown`. A complete
`manifest_toml` provides its own description. If the manifest is missing or
blank, supply `description` to generate a manifest with a manual trigger.

### Run Durability

The `[sop]` config also controls whether run state survives a daemon restart:

| Field | Default | Effect |
|---|---:|---|
| `persist_runs` | `true` | Persist run state - including runs parked at a HITL approval or a deterministic checkpoint - so they survive a restart. Set `false` for an in-memory-only, non-durable engine. |
| `run_store_backend` | `"sqlite"` | Durable backend when `persist_runs` is true. `sqlite` writes `runs.db` under the run-state dir. |

`persist_runs = true` is the default so a parked HITL approval is not lost on
restart (`build_sop_engine` falls back to an in-memory store with a loud log if
the durable backend cannot open, so this is default-safe); `persist_runs = false`
is the documented opt-out for an ephemeral engine.

**Mixed-version upgrades.** Opening an existing `runs.db` with the updated
SQLite store installs a trigger and preserves the run history. From then on,
an older daemon or CLI sharing the file receives a SQLite constraint error if
it tries to mark a finished run active again. The run stays terminal.

## 4. Trigger Types

{{#sop-trigger-index}}

For the live-versus-unwired status of each source and the transport details, see [SOP Fan-In](./fan-in/overview.md).

## 5. Condition Syntax

Trigger `condition` fields and step `when:` guards use the same expression
grammar. Trigger conditions evaluate against the event payload. Step `when:`
guards evaluate against accumulated completed-step outputs in this shape:

```json
{
  "steps": {
    "1": {
      "severity": "critical"
    }
  }
}
```

Evaluation is fail-closed for invalid conditions, missing payloads, unresolved
JSON paths, and direct numeric comparisons whose payload or comparand is not a
number. An empty condition matches unconditionally.

### JSON Path Form

A condition beginning with `$` compares a value inside a JSON payload:
`$.path.to.field <op> <value>`.

| Expression | Payload | Matches |
|---|---|---|
| `$.value > 85` | `{"value":90}` | yes |
| `$.value >= 85` | `{"value":85}` | yes |
| `$.temp < 25` | `{"temp":20}` | yes |
| `$.temp <= 25` | `{"temp":25}` | yes |
| `$.status == "critical"` | `{"status":"critical"}` | yes |
| `$.status != "error"` | `{"status":"ok"}` | yes |
| `$.count == 42` | `{"count":42}` | yes |
| `$.data.sensor.value > 85` | `{"data":{"sensor":{"value":87.3}}}` | yes |
| `$.readings.1 == 20` | `{"readings":[10,20,30]}` | yes |
| `$.active == "true"` | `{"active":true}` | yes |
| `$.nonexistent > 0` | `{"value":90}` | no |

Path rules:

- Use dot-separated segments. Array elements use a numeric segment such as
  `$.readings.1`; bracket syntax is not supported.
- Missing keys, out-of-range array indexes, invalid JSON, and empty payloads
  fail closed.
- There are no wildcards, filters, recursive descent, or built-in variables.

### Direct Numeric Form

A condition with no leading `$` compares the whole payload as a number. This is
useful for scalar event payloads.

| Expression | Payload | Matches |
|---|---|---|
| `> 0` | `1` | yes |
| `> 0` | `0` | no |
| `>= 5` | `6` | yes |
| `< 100` | `50` | yes |
| `== 42` | `42` | yes |
| `!= 0` | `1` | yes |
| `> 3.14` | `3.15` | yes |
| `> 0` | `not a number` | no |

### Operators

A comparison uses one operator. The source-owned authoring catalog is:

<!-- >>> generated:sop-condition-operators by `cargo generate sop-syntax` - do not edit <<< -->
- `==`: is
- `!=`: is not
- `>`: is greater than
- `>=`: is at least
- `<`: is less than
- `<=`: is at most
<!-- >>> end generated:sop-condition-operators <<< -->

The parser matches operator tokens longest-first. JSON-path comparisons try
numeric comparison first. If both sides parse as numbers, they compare
numerically; otherwise values compare as strings.
Surrounding double quotes on the comparand are stripped, so quote string
literals: `$.status == "critical"`. Direct numeric conditions are numeric-only:
if either side does not parse as a number, there is no match.

The condition evaluator converts JSON booleans to the strings `true` and
`false`, so compare them as quoted strings, for example `$.active == "true"`.

A condition is a single comparison. Logical combinators such as `AND`, `OR`,
and `NOT` are not supported.

## 6. Validation

Use:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw sop validate
zeroclaw sop validate <name>
```

</div>

Validation warns on empty names/descriptions, missing triggers, missing steps, and step numbering gaps.

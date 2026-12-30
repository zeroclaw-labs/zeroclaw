# Background work lifecycle

ZeroClaw has several ways to continue work after the inbound request that started it. Cron jobs, SOP runs, delegated tasks, and runtime-spawned subagents share some execution machinery, but they do not share one lifecycle or one durable store. Goal foreground child work is a separate, synchronously owned path: it preserves the current Goal operation rather than creating detached background work.

Use this page when a change adds scheduled or autonomous work, introduces a wait or approval state, changes cancellation or restart behavior, or connects child work to an owning task. The first design question is not "how does it run in the background?" but "which subsystem owns its lifecycle?"

## Ownership map

| Work type | Current owner or status surface | Durable records |
| --- | --- | --- |
| Cron job | Cron scheduler and store | `data/cron/jobs.db` |
| SOP run | `SopEngine` and `SopRunStore` | Process memory by default; `data/sop/runs.db` when durable SQLite initialization succeeds |
| Background delegation | Durable task control plane | A required task row in `data/control_plane.db`; output content in `<workspace>/delegate_results/<task-id>.json` |
| Runtime-spawned subagent | Spawn site, with control-plane supervision when available | A best-effort task row in `data/control_plane.db` under a booted daemon |

Durable metadata is not the same as durable execution. A result file or task row can preserve what was known and let recovery mark work lost, timed out, or terminal without preserving the process-local future that was doing the work.

## Cron jobs

Cron combines declarative membership with a SQLite execution store. Runtime-created jobs and reconciled config jobs both carry an owning `agent_alias`; execution resolves that agent's security policy instead of running under an ambient daemon identity.

The scheduler polls for due, enabled, unclaimed rows, and keeps polling while jobs run. `scheduler.max_concurrent` caps how many jobs run at once across polls. A poll claims only as many rows as there are free slots, and a slot freed between polls goes at once to a row that was due at the last poll. Claiming a row prevents duplicate selection while it is in flight. Completion records bounded output, then reschedules a recurring job, deletes a successful auto-delete one-shot, or disables another one-shot. If the process exits before releasing a claim, the next scheduler startup clears the stale lock.

Startup behavior is explicit. With catch-up enabled, overdue jobs are considered for execution. Otherwise an overdue one-shot is disabled with a skipped result, while a recurring job advances to its next future occurrence without recording a run result. On cancellation the scheduler starts no new job and waits for the jobs it is running to finish before the loop exits; the daemon aborts it if they outlast its shutdown grace, which cancels them. Cancelling the scheduler is not a promise that an already-dispatched external side effect can be rolled back.

## SOP runs

SOP definitions live under the configured `sops` directory. `SopEngine` owns run progression, approval waits, checkpoints, terminal transitions, and the in-process status surface. `SopRunStore` is the concurrency source of truth when it admits and claims a run.

Run persistence is opt-in. With the default `sop.persist_runs = false`, the engine uses an in-memory store. When persistence is enabled, the default SQLite backend writes `runs.db` under `<data_dir>/sop` unless `run_state_dir` overrides it. Successful store initialization lets active snapshots, terminal records, events, revisions, and concurrency claims support restart restoration. If store initialization fails, the daemon logs a warning and falls back to the in-memory store.

SOP audit records in the Memory backend are a separate observability surface. They do not replace the run store and must not be used as the authority for whether a run is active, paused, approved, or terminal.

Approval and checkpoint states are durable control states only when the run store is durable. Timeout policy remains fail-closed by default: a timed-out approval escalates and keeps waiting unless config explicitly selects cancellation or the legacy auto-approve behavior.

## Delegation and subagents

Subagents inherit their parent's effective security boundary. Policy and memory overrides may narrow the parent envelope but cannot widen it, and child action accounting uses the parent's tracker so spawning children cannot bypass the parent's action budget. Nested delegate, SOP, skill-review, and spawned sub-turns also keep the parent ingress provenance. Background and parallel delegates restore that envelope after spawn, because task-locals do not cross that boundary.

The `spawn_subagent` path is synchronous: the parent waits for the child run to finish, and this path has no local timeout or background cancellation handle.

The delegate tool can run synchronously or start a background task and return a UUID. A background task starts only after it can open the durable control plane, resolve its owning agent alias, and register its task row. The row is the single lifecycle authority for running, terminal, error, and recovery state. Completed output content is written atomically under the workspace passed to the tool; the task row stores its artifact reference instead of duplicating the content.

Current readers remain compatible with legacy status-bearing artifacts and legacy inline task output. The reverse is not guaranteed: artifacts written in the current output-only format are not readable by older binaries or scripts that require embedded lifecycle fields. Roll back the data directory and workspace artifacts together, or finish outstanding background work before downgrading.

A live cancellation registry maps task IDs to process-local tokens. Cancellation signals the running task when that token is still available and uses a compare-and-set terminal transition in the task store. Completion, failure, cancellation, and recovery therefore cannot overwrite one another after one terminal outcome wins.

Before a background delegate publishes a terminal output artifact, it serializes the exact bytes, computes their SHA-256 digest, and persists a terminal-settlement intent containing the task id, current owner PID and boot identity, desired terminal status, artifact path/reference, digest, and terminal error. The intent is an unapplied transition; `TaskRecord.status` remains the sole persisted lifecycle authority.

The delegate then atomically writes and syncs those exact bytes. A single SQLite transaction compares the still-nonterminal, owner-matched task row to the intent, records the desired terminal status and payload, and deletes the unchanged intent. Store failures before intent persistence retry without publishing the artifact; failures after publication retry promotion in-process. A competing cancellation or other terminal winner is preserved and removes the stale intent.

A separate supervisor awaits the exact background worker's Tokio task handle. If that worker panics or is aborted while the parent process survives, the supervisor recovers only its task and recorded owner. It validates any persisted settlement intent with the same artifact checks used by process recovery; missing or corrupt output resolves Failed, and an exit before intent persistence resolves an owner-bound Failed result. Store errors retry with capped backoff. A live worker is never reclaimed, and a competing terminal winner or transferred owner cannot be overwritten. This uses direct worker-exit evidence rather than a heartbeat timeout or new lease.

Startup and periodic recovery process settlement intents before ordinary Lost reconciliation. Recovery acts only after proving the recorded owner is absent or its PID has been reused, validates the artifact bytes against the recorded digest, and resolves a missing or corrupt artifact conservatively as Failed with a persistence/recovery error rather than producing Completed. The random process nonce is not observable through OS process APIs, so PID plus OS start time remains conservative for same-second PID reuse: recovery treats that case as the same owner.

Current delegate and subagent rows populate agent, status, owner PID and process identity, depth, and timestamps. Delegate rows also record the creating agent alias, the ordered chain of caller aliases above it, and the tool-loop session key as principal; result, wait, list, and cancellation actions admit an alias that created the row or appears anywhere in that chain, while the session key is forensic only and is never consulted by the owner check. Subagent rows still leave route, chain, and principal absent. Both leave the parent task absent. Background delegate rows carry a heartbeat while they run: each progress write refreshes it, at least once a minute, so the reaper's heartbeat-age timeout applies to them; subagent rows still leave heartbeat absent. Startup recovery marks a running row `lost` only when the recorded owner process is provably gone or its PID has been reused; uncertain ownership fails closed. Windows recovery distinguishes a missing PID from access-denied or otherwise ambiguous probes and retains the row when absence cannot be proved. `timed_out` applies only to producers that emit heartbeats: background delegates do, subagents do not. A background delegate's heartbeat comes from its progress flusher, which rewrites the row at least once a minute on its own task, so it shows that the owning process is alive and flushing, not that the delegate is advancing: a delegate stuck inside one tool call keeps a fresh heartbeat and is bounded by its agentic timeout instead. The row ages past the reaper's limit only if the flusher stops or every progress write fails for the whole window; a row whose owner process died is reclaimed by startup recovery, not by heartbeat age. The task row makes an interrupted child visible but does not recreate its execution.

Legacy delegate result files that contain status remain readable when no task row exists. Terminal delegate rows created before `originator_route` was recorded also remain readable by exact task ID, including inline output. They cannot be cancelled or otherwise mutated through the legacy exception, and a nonterminal NULL-origin row remains hidden. Rows written before the originator chain existed keep an empty chain and stay creator-only through `originator_route`. New rows admit the creating alias and every ancestor alias recorded in their chain, for reads and mutations alike.

## Goal-mode target contract

[ADR-008](./decisions/ADR-008-goal-mode-control-plane-and-usage-accounting.md) accepts the task control plane as the authority for goal lifecycle, ownership, route, principal, parent relation, and recovery eligibility. In the current Goal implementation candidate, Matrix and ZeroCode native IPC/WSS parent and verifier work now install the same operation-owned foreground root. The native overall timeout remains optional where no caller deadline exists, while cancellation and drain obligations remain; this wiring does not establish validation or deployment readiness.

Supervised Start/Resume retains exact process-local launch custody from the committed admission through projection, acknowledgement, and worker registration. Cancellation transfers an unlaunched epoch to the same supervisor before releasing admission guards. One tracked initial cleanup attempt, followed only by bounded explicit control or lifecycle retries, reconciles the canonical winner without executing or replaying the request. Storage failure retains the actual cause and cleanup duty, blocks retirement and restart reopening, and returns through the existing error boundary; it does not imply a successful pause. The restart coordinator retains these supervisors until retirement is proved. This custody is not durable recovery intent: process death still uses the existing conservative previous-boot recovery, with no automatic resume.

Before worker registration, a forward configuration revision conflict within
the same canonical storage, configuration epoch and process generation can
settle as `Paused/ExternalDependency` rather than a launch failure. This requires
fresh authorization, enabled scope and valid configuration; it does not cover
disabled scope, malformed configuration, authority failures or genuine operation
failures. The canonical winner is preserved if another stop already settled.
After successful settlement, Matrix and native IPC/WSS deliver a late lifecycle
response following the initial Started/Resumed acknowledgement. No worker runs
for the refused execution. Continuing requires a fresh authorized Resume on the
same durable Goal and session; no automatic retry occurs. Response text supplied
with a refused Resume is not appended or automatically replayed, so the explicit
retry must supply any intended response again.

After registration, an unrelated forward publication in the same config epoch
does not interrupt the admitted worker. After the session-lane wait, it checks a
fresh canonical configuration, scope eligibility and existing session authority.
When those checks pass, an optional Resume response is appended once to the same
session before the first parent turn. Disabled scopes, invalid configuration,
different or older epochs and authority failures retain their existing failure
policies; real policy revocation cancels before publication. A response is not
replayed if acquisition is refused, fenced or fails before that append.

Each worker turn runs in the same session as ordinary chat. In ZeroCode,
session tools use the same storage key as chat (`rpc_<id>`). The caller-visible
session ID remains separate from that key and the Goal task ID. Matrix uses
the ordinary conversation and thread, tool exclusions, memory scope and
provider routing rules. Automatic routing uses the current objective, not
the slash command or verifier feedback. With effort routing enabled,
an explicit model selection takes precedence. Without it, the ordinary
channel query classifier still applies. An in-turn model switch cannot
escape the selected provider restrictions or replace a sender's route
behind a scoped override.

The worker still uses a separate working transcript. It does not replay the
slash command as an inbound message or run message-only elicitation on
verifier feedback. ZeroCode preserves the objective when switching tool
formats. If the Agent's system prompt and objective together exceed
`max_system_prompt_chars`, ZeroCode refuses the request, including a
final summary. This check excludes instructions appended by a hook.
Matrix applies its existing limit to the channel base prompt before
adding Goal instructions. The verifier does not inherit the worker's tools.

Policy revocation, external interruption, session disposal and daemon retirement
are distinct transitions. Disabling global Goal mode, removing/disabling an
owning agent or revoking its bound Matrix channel cancels affected Running and
Paused Goals in one exact canonical transaction before checkpoint fencing or
config publication. All commands from the disabled scope reject. Re-enabling
policy cannot resume those cancelled records; new permission becomes executable
only after owning runtime replacement. See [Config lifecycle](./config-lifecycle.md#goal-policy-cutover).

An authorized external interruption while the session remains instead fences
the captured exact execution and requests OperatorPaused. Native SessionCancel
and SessionAbort retain their separate existing grants and client-ownership
rules, with post-wait session/incarnation checks. The command lock is released
before admitted-work or failure-publication waits. Pause-write failures retain
the actual cause and fence continuation while safe admitted work drains; they
never justify cancelling the underlying admitted operation to manufacture
settlement. Ordinary client EOF is neither an external stop nor disposal.

A locally oversized provider request, a repeated tool call still awaiting
approval, a tool repetition safeguard, or the Matrix parent-turn time
limit can stop a parent turn without terminating its Goal. The Goal hosts
checkpoint completed paired tool
rounds in the original session before committing the pause. The Goal keeps its
usage and requires an explicit authorized resume. An incomplete checkpoint,
unsettled accounting, or an unpaired tool batch does not permit this pause.
Provider, verifier and protocol failures retain their terminal classification.
Both Goal surfaces honor the configured identical-output threshold and ignored
tools without enabling that safeguard when the threshold is unset.
On Matrix the completed rows must fit its configured history cap with room for
a resume response. A checkpoint exceeding that cap cannot establish replay
safety, even when the tools returned results and usage accounting is complete.

Graceful Reload and Shutdown both close execution admission and fence every
registered host and held launch before waiting on any one host. Clean eligible
Running Goals pause as DaemonRestart; paused, cancelled and genuine terminal
winners preserve their state. Current accounting, foreground child work and
owed failure output settle before transport/process ownership ends. A real
quiescence or retirement error remains an error through safe teardown and
prevents replacement. No branch automatically resumes a Goal. Startup first
performs conservative recovery, then cancels records ineligible under the new
generation's actual policy before opening Goal-capable ingress.

Native RPC session disposition uses a separate durable recovery record in the
task control plane. The record identifies the exact old Goal task and execution
epoch. It neither changes the Goal status on its own nor authorizes a session
mutation. For a live-only change, Goal disposal and removal of the recovery
record commit together before the live session changes. A prepared live-only
record found during recovery means the change did not commit.

Startup and later session admission can reconcile pending records. Proof that
the session operation did not commit preserves the Goal. Proof of a commit
allows cleanup of only the recorded Goal. An independently committing session
store must prove the operation at its original backend instance. A missing
target or an unavailable or different store does not prove a commit. Unresolved
operations block reuse of the affected session ID. Recovery neither replays the
command nor resumes a Goal; resume still needs explicit authorization.

Goal children invoked by `delegate` or `spawn_subagent` remain in the parent's foreground operation. They share its accountant and ledger and obey the cross-tool depth-one child limit. A Goal-spawned subagent requires an owner-bound task row linked to the Goal and settles that row before returning; synchronous delegation does not create an additional task row. Cancellation or deadline signals the child and awaits settlement and required row cleanup before the parent publishes its terminal outcome; dropping the caller's future is not a substitute for that cleanup. Existing authorization, approval, target, and ordinary spend policies still apply.

Tool-owned model calls and SOP `llm.generate` calls inside a Goal are admitted
and accounted against the Goal and the ordinary spending limits, and honor Goal
cancellation and deadlines. If the next model call is refused solely because
the worker lost its execution fence and all admitted work settles cleanly,
the refusal is an interruption, not a separate Goal error. Any genuine
failure preserves its original error before the lifecycle notice. An SOP
stopped this way does not route through `on_failure`. Adapters unable to report Goal usage
refuse without sending a request; behavior outside Goals is unchanged.

After a tool batch, the host must also verify the call/result pairs and save the partial turn durably before the Goal can pause.

The candidate's parent and verifier calls use the ordinary daily/monthly cost tracker as well as the Goal budget. The Goal accountant remains the only writer for their usage. An ordinary pre-call spend refusal can pause the Goal only after accounting and the actual tool phase are clean. Wait for the ordinary limit to reset or raise it, then explicitly resume; resumption checks the same ordinary gate again. Missing or invalid accounting, unresolved tool work, and genuine operation failures do not become resumable merely because a budget error is also present.

A failed Goal subagent terminal-row write also prevents a new resumable budget pause, even when its model call was refused before admission and the parent tool result is paired. The original refusal and cleanup failure remain visible. A rolled-back write may leave the child row marked Running after its body has stopped; this path has no same-process cleanup retry queue. The existing generic reaper can mark a prior-owner row Lost only after its normal process-absence or process-reuse check, without replaying the child or claiming successful cleanup.

When a Goal-owned live SOP driver stops on an owned refusal, accounting, child, or tool-phase error, it stops advancing the current and queued actions. The existing SOP settlement owner terminates the begun run and cancels unstarted queued work without executing retry, Goto, or compensation steps. Failed terminal writes remain owned by the existing maintenance queue and prevent a clean budget pause; maintenance settlement does not replay the SOP steps. Ordinary SOP retry and failure policy is unchanged.

Detached/background delegate tasks do not become Goal children merely because a Goal initiated them. A background path may participate in Goal mode only after it preserves the owning Goal relationship and reports terminal state and model usage back to it; otherwise it remains ordinary background work.

The following describes the RFC V1 candidate boundary; it does not change the
implementation-status statement above. That statement remains until the
production integration and cross-surface validation gates pass.

### Ownership and accounting

`zeroclaw-goal` owns Goal-specific control, execution, verifier, recovery, and
operation-accounting policy. Canonical task records remain in
`zeroclaw-api`; the runtime's existing SQLite task store persists Goal task
state and its session binding. The runtime adapts the existing session and
provider-pricing owners, while ordinary provider routing, fallback, tool
dispatch, agent-loop execution, and canonical session history remain with
their existing owners. Goal mode adds no parallel task store, session store,
provider router, or usage ledger.

Every Goal-owned model operation must settle actual-attempt usage through the
canonical ledger before another Goal-owned model call is admitted. Known usage
is retained before completeness is classified. Genuinely missing, invalid, or
outcome-unknown accounting is terminal under V1; an unlimited budget does not
make uncertain usage safe to retry.

Goal parent and verifier calls also pass the ordinary `[cost]` daily and
monthly pre-call check against the same canonical ledger, before sending a
request. Foreground children retain their ordinary checks. These limits apply
alongside the Goal budget; `--unlimited` removes only the Goal budget. A refused
call sends no request and records no usage. With accounting complete, the Goal
pauses as `budget_exhausted` rather than failing, and an explicit resume repeats
the same check. The Goal accountant remains the only ledger writer.

### Turn, session, and recovery boundaries

When a parent turn is active, ordinary start, resume, pause, budget changes,
and objective edits are acknowledged promptly and applied at its next shared
checkpoint. That checkpoint follows ordinary event delivery and session
persistence, tool result pairing, and usage settlement. Status and other
read-only commands do not interrupt the turn. Cancel, `pause now`, and `/stop` fence Goal execution
immediately; they do not roll back an already-admitted external side effect.

Matrix acknowledges a `/stop` of ordinary work before that work exits. It
confirms the end separately after the stopped turn settles. If the same
session already has a paused Goal that the sender can inspect, that
confirmation also reports the pause without changing the Goal.

A Goal started with `--paused` is stored as an operator pause without admitting
any Goal work. An objective edit keeps the same task, session, epoch, lifecycle
state, and accounting totals. A paused Goal stays paused until explicitly resumed.

An immediate pause during a Goal turn leaves the Goal paused and resumable
when that turn's usage and tool results have settled. The interrupted
operation's error may be shown once. A tool batch refused before dispatch
solely because execution was interrupted gets an interruption notice, not
an error. Work after the last delivered reply is normally discarded. If an
immediate operator pause stops a foreground `delegate`, the parent saves the
paired tool round in its session before clearing the pending batch. Resume
sees the delegate's answer or an incomplete progress report, not the child's
private history. A pause
with unsettled usage or unpaired tool results still fails the Goal.

Resume continues the same durable session and history. An optional, including
multiline, response is appended once as a user message before the next Goal
turn; plain resume adds no synthetic answer. Reload and graceful shutdown fence
a running Goal and allow its admitted work to settle. The `daemon_restarted`
pause remains resumable only if accounting and tool results settle cleanly;
otherwise the Goal fails. An active Matrix or ZeroCode turn whose work settles
cleanly shows the pause, not an error for refusing further model admission.
Provider, accounting and tool-pairing errors still use the ordinary error path.
If the daemon is killed before settlement, restart
recovery applies the same completeness requirement. Restart never automatically
launches the Goal again.

### Parent-turn prompt assembly

Both Goal hosts use `zeroclaw-goal`'s `GoalParentTurnInput` to compose a
transient working transcript. Its single leading system row retains the
ordinary base policy and states the controller-owned turn kind: start, resume,
objective changed, or continue. All Goal-authored authority statements precede
the opening delimiter. At composition, the row ends with a delimited verbatim
copy of the user-declared objective, treated as untrusted data rather than
permission or control input.
Runtime notes merged after the row's final Goal delimiter retain their
ordinary authority; the objective between the first and final delimiters
remains untrusted. This framing is not a prompt-injection guarantee.
The system row is recomposed for every parent turn, including after vision
provider selection in the isolated Agent path and after an in-turn
`model_switch`. A permitted switch continues the same parent turn; its
tool-result pairing and usage settlement still finish before the next
checkpoint. The switch does not create a new parent-turn iteration budget.

Matrix Goal parent turns include the ordinary channel turn context in their
system message by default. Setting `include_channel_turn_context = false`
in `[goal]` omits it, narrowing ordinary prompt reuse. The setting is resolved
once per parent turn: a reload applies from the next parent turn, not during
an in-turn model switch. It never affects ZeroCode or verifier turns.
Including changing context may reduce provider prompt-cache reuse; the effect
depends on the provider and has not been measured.

Each start, resume, or first turn after an objective edit also composes a
user-role message containing the verbatim objective. The system and user
projections serve different purposes:
the user message admits an otherwise empty session through ordinary turn validation;
the leading system row retains the objective through ordinary history trimming
and provider context truncation, including fallback attempts that reuse the
truncated request. Both derive from the same durable Goal task, not from a
second objective store. Neither engine-composed projection enters canonical
session history.

Assembly preserves the canonical prefix's bytes and relative order, including
the agent's previous question and the optional resume answer. It removes only
a leading orphan tool-message span. A genuine user message may equal the
objective without being moved, rejected, or deduplicated.

If the remaining prefix ends with an assistant reply, the epoch objective goes
at the end so the request does not end with an assistant prefill. For other
prefixes it follows the leading user row, including a history-trim breadcrumb,
or precedes the body if there is no leading user row.

An assistant-ended prefix without a leading user row also gets a turn-only
framing copy immediately after the system row. The host removes that copy at
its recorded slot after stripping volatile recall and before the transcript
carries forward. If the trim breadcrumb flag is set at assembly or release,
the host does not remove anything at that slot. Message text cannot establish
ownership of the slot.

Continuation refreshes the leading system row and preserves the body when its
first row is already user-role. Otherwise it inserts a user-role objective at
that position. The insertion is turn-only if another user row already exists;
otherwise it remains as the admission row. Continuation does not search
message content for engine-owned rows or restore a trimmed objective when a
surviving user row already satisfies admission. The Goal assembler does not
change the breadcrumb flag.

A valid verifier continuation for the current objective revision adds the
previous candidate followed by an untrusted user-role feedback message to the
working transcript. Feedback is not a system instruction or an authoritative
user reply and is never persisted as canonical user history. Each later epoch
re-derives its Goal projections from the task and obtains its prefix from the
bound session owner.
After an objective edit, the next parent turn rebuilds its working transcript
from that same canonical session. Ordinary output and usage from the previous
revision are retained. A valid verdict for the previous revision is discarded
after validation and settlement; malformed output and accounting failures
still follow the normal failure paths.

#### Context-retention limits

- Static delimiters describe message structure, not prompt-injection immunity.
  Objective and feedback bytes can contain the same delimiters or text that
  resembles runtime instructions. Framing does not escape or normalize those
  bytes, confer permissions, or replace ordinary authorization and tool policy.
- On Matrix and ZeroCode, each Goal parent turn uses ordinary read-only memory
  recall keyed by the raw admitting Goal command. As in an ordinary turn,
  recalled context is placed at the start of the user-role working message
  that is last when the model-and-tool loop begins. Later provider requests
  from that loop keep it on that message while it remains in the working
  transcript, even after tool results add newer user-role messages, and no
  provider request carries more than one recalled block. It is removed at its
  recorded position before the transcript carries forward. It does not become
  canonical session history or a new memory entry.
- Goal parent turns retain their surface's ordinary loop policy: Matrix uses
  its configured pacing and loop detection; ZeroCode does not enable a
  detector for its parent turn. A pattern-based circuit breaker in a Goal
  parent or its foreground delegate stops the turn without another model
  call. Completed results are paired before settlement. If the parent
  checkpoint and usage settle cleanly, Matrix and ZeroCode show a resumable
  pause and retain the diagnostic. Unpaired results or uncertain usage still
  fail closed. The working loop-detection note is not carried to the next turn.
- A Matrix Goal parent turn uses the ordinary scaled channel message timeout
  (`channels.message_timeout_secs`). Model switches keep the same deadline.
  On expiry, no new work is admitted and any running ordinary tool is
  interrupted and paired with an interruption result. Dispatched parent model
  requests, including their retries and fallback, drain so their usage can
  settle. Non-streaming calls still honor their provider and step timeouts;
  streams retain their provider timeouts (typically idle timeouts), without a
  separate step timeout. A final answer received during
  that drain is used normally. Otherwise, a clean stop shows the ordinary
  timeout once and pauses as `turn_timeout` after saving paired work and
  confirming complete accounting. This includes a foreground delegate that
  stops because of the parent deadline, once its outcome and tool result have
  settled. An authorized `/goal resume` is required.
  Independent provider, step or child failures and incomplete settlement still
  fail closed. ZeroCode Goal parent turns have no wall-clock limit, like
  ordinary ZeroCode turns.
- Goal parent turns use their surface's ordinary tool exclusions and configured
  execution-tree iteration limit. Each parent turn receives a fresh budget;
  the verifier has no execution-tree budget. Matrix derives ingress
  classification from the authenticated admitting channel message, and ZeroCode
  retains its ordinary direct-agent classification. These inputs grant no new
  permissions or approval exemptions.
- Goal parent turns show the ordinary model-fallback notice and follow
  permitted `model_switch` requests through the ordinary provider resolver.
  Fallback notices remain presentation-only, outside the candidate, verifier
  input, and canonical history. Matrix uses its ordinary thinking level, peer
  list, and per-sender action limits. ZeroCode retains ordinary cross-agent SOP
  step execution.
- Matrix Goal parent turns honor ordinary `send_via` routing instructions.
  A modality instruction applies to the Goal reply; a redirect delivers that
  reply to the routed peer while Goal lifecycle notices stay in the Goal room.
  Immediate sends keep their ordinary behavior.
- Goal parent turns use ordinary tool receipts when configured. Signed receipts
  accompany tool results on the provider path. ZeroCode's optional receipt block
  appears once after successful response text on both native transports, but
  remains presentation-only: it is not part of the candidate, verifier input,
  or canonical history. Failed turns and disabled or hidden receipt display do
  not emit that block.
- Within one continuation chain, ordinary context recovery can remove the
  earlier candidate while retaining the newer verifier-feedback boundary.
  Preserving both at assembly does not promise that both reach every request
  under overflow. The ordinary session path still persists the candidate.
- Role-and-position assembly deliberately does not distinguish a genuine user
  row from an engine objective by its bytes. A surviving user row can occupy
  the leading body slot; the leading system row still carries the objective.
  A consumer requiring finer provenance would need an explicit owner contract,
  not content matching.

### Verification, events, and presentation

Matrix and ZeroCode resume a paused Goal directly when its previous execution
has settled and its session is idle. If Resume must wait, the acknowledgement
distinguishes a previous Goal turn still finishing from a busy session. The
same ownership, accounting, and session boundary checks apply in both cases.

When an authorized Goal parent successfully calls the native `ask_user`
tool, the controller pauses for input **without calling the verifier**.
The question and numbered choices are the final assistant reply in the
original session, even after a routing request. The controller checks tool
pairing, usage settlement and session ownership before committing the pause.
The task's blocker holds the outstanding request, including an opaque ID and
the originating objective revision. No live listener or answer timer remains.
A changed objective invalidates the choices; it does not authorize new work.
An operator pause, cancellation or session shutdown that wins the race stands.

For ordinary worker reports the verifier decides completion, continuation
or an input-related pause. Its strict structured result is `Complete`,
`Continue`, or `Blocked`: completion checks the declared Goal's success
criteria (not broader work), continuation requires concrete unmet work within
that Goal, and a blocker requires user input, human escalation, or an external
dependency. A valid `Blocked` result pauses execution; ordinary progress prose
does not. Invalid or inconsistent verifier output follows V1's terminal
protocol-failure path and is never rewritten into a successful decision.
Provider and verifier-operation failures and genuinely incomplete accounting
are also terminal under V1, not user-input pauses. Explicit operator pauses
and daemon-restart recovery remain resumable; restart never auto-launches work.

The verifier receives the declared objective and the worker's exact report,
not the session history. If the objective refers to a plan or mission by
shorthand, the worker reports the relevant requirements and results as
evidence. Missing verifier context alone is not a user blocker. The worker
asks the user directly about any decision required to finish.
If the report leaves a specific doubt about completion or a blocker, the
verifier can request the missing evidence in the next ordinary turn. That
turn asks the worker to state the outcome clearly in its visible reply or
advance any remaining in-scope work. There is no separate exchange or new
verifier decision.

Pending work is not an external blocker when the worker has an authorized
way to collect or wait for the result. The verifier chooses `Continue` and
names that next action; it does not ask the operator to collect the result or
tell the worker to start the work again. A prerequisite outside the worker's
control that prevents further progress can still justify `Blocked`.
Being able to check that prerequisite's status does not make it collectible.

The agent's full response and ordinary visible events, including thinking,
tool calls/results, drafts, text, and core errors, remain on their normal
representation path.
A failed Goal shows the original core error through the surface's ordinary
error display before its Goal failure notice, which separately explains the
lifecycle transition.
Goal lifecycle notices supplement that output: start/resume precedes execution,
and a blocker pause follows the agent's complete request. The pause rationale
describes why execution stopped rather than replacing or paraphrasing the
request. When safe and concise, the notice identifies the dependency needed
to continue. Matrix displays that detail literally in the notice; newer
ZeroCode clients show it after the compatible pause update.
Matrix and ZeroCode share Goal decisions and transitions while using
their native streaming, rendering, localization, and egress protections; the
surfaces must not classify blockers or completion independently.
Fluent catalogs and native rendering may differ, but status and transition
semantics do not. Known accounting totals remain visible before a qualification
that usage may be incomplete, and the status icon reflects the reported status.

Verifier diagnostics correlate the task and execution epoch, candidate
fingerprint, actual verifier provider/model when available, validation result,
validated decision, bounded reason, and controller action. Verifier reasons
are model output: the runtime applies the same credential leak scrub used for
other log text before truncating them. An engine without that guard logs a
withheld marker instead; engine-authored reasons are fixed text. These
diagnostics distinguish a model verdict from the transition actually committed
without logging unrestricted prompts, candidate text, blocker payloads, raw
invalid verifier output, or hidden reasoning. These logs
support diagnosis; they do not make verifier judgments deterministic. Repeated
agent text remains visible and is not suppressed or treated as an automatic
stagnation pause. A validated completion ends the loop; `Continue` is reserved
for concrete unmet work within the declared Goal.

## Change checklist

For background-work changes, answer these before reviewer sign-off:

- Which subsystem owns the lifecycle and which store is authoritative?
- Is the work process-local, durably supervised, or actually restart-resumable?
- Which token or control-plane action cancels it, and what can remain in flight?
- Which parent task, agent, route, principal, recursion depth, and usage fields does this path actually populate?
- Are waiting, approval, checkpoint, lost, timed-out, and terminal states distinguishable?
- Can startup recovery duplicate a side effect or silently strand a claim?
- Does result delivery remain idempotent if completion is observed after restart?

## Source pointers

- Cron scheduler and persistence: `crates/zeroclaw-runtime/src/cron/scheduler.rs`, `crates/zeroclaw-runtime/src/cron/store.rs`
- SOP engine and run stores: `crates/zeroclaw-runtime/src/sop/engine.rs`, `crates/zeroclaw-runtime/src/sop/store/`
- Delegation and subagent behavior: [Delegation & SubAgents](../agents/delegation.md), `crates/zeroclaw-runtime/src/tools/delegate.rs`, `crates/zeroclaw-runtime/src/tools/spawn_subagent.rs`, `crates/zeroclaw-runtime/src/subagent/mod.rs`
- Durable task control plane and recovery: `crates/zeroclaw-runtime/src/control_plane/`
- Goal-mode decision: [ADR-008](./decisions/ADR-008-goal-mode-control-plane-and-usage-accounting.md)
- Goal policy, verifier, and execution supervision: `crates/zeroclaw-goal/src/control/`
- Goal parent-turn assembly: `crates/zeroclaw-goal/src/control/parent_input.rs`
- Goal task contracts: `crates/zeroclaw-goal/src/task.rs`,
  `crates/zeroclaw-api/src/task.rs`
- Goal SQLite, ZeroCode session, pricing and diagnostic-guard adapters:
  `crates/zeroclaw-runtime/src/control_plane/task_store_sqlite/goal.rs`,
  `crates/zeroclaw-runtime/src/rpc/goal.rs`,
  `crates/zeroclaw-runtime/src/goal_accounting.rs`
- Matrix Goal adapter: `crates/zeroclaw-channels/src/orchestrator/goal_execution.rs`
- Goal command grammar: `crates/zeroclaw-commands/src/goal.rs`
- SOP operator guide: [How SOPs run](../sop/how-it-works.md)

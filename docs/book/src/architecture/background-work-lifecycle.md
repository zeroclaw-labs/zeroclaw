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

Tool-owned model calls and SOP `llm.generate` calls inside a Goal are admitted and accounted against the Goal and the ordinary spending limits, and honor Goal cancellation and deadlines. A Goal refusal or failure stops the Goal and preserves its original error before the lifecycle notice. An SOP stopped this way does not route through `on_failure`. Adapters unable to report Goal usage refuse without sending a request; behavior outside Goals is unchanged.

After a tool batch, the host must also verify the call/result pairs and save the partial turn durably before the Goal can pause.

The candidate's parent and verifier calls use the ordinary daily/monthly cost tracker as well as the Goal budget. The Goal accountant remains the only writer for their usage. An ordinary pre-call spend refusal can pause the Goal only after accounting and the actual tool phase are clean. Wait for the ordinary limit to reset or raise it, then explicitly resume; resumption checks the same ordinary gate again. Missing or invalid accounting, unresolved tool work, and genuine operation failures do not become resumable merely because a budget error is also present.

A failed Goal subagent terminal-row write also prevents a new resumable budget pause, even when its model call was refused before admission and the parent tool result is paired. The original refusal and cleanup failure remain visible. A rolled-back write may leave the child row marked Running after its body has stopped; this path has no same-process cleanup retry queue. The existing generic reaper can mark a prior-owner row Lost only after its normal process-absence or process-reuse check, without replaying the child or claiming successful cleanup.

When a Goal-owned live SOP driver stops on an owned refusal, accounting, child, or tool-phase error, it stops advancing the current and queued actions. The existing SOP settlement owner terminates the begun run and cancels unstarted queued work without executing retry, Goto, or compensation steps. Failed terminal writes remain owned by the existing maintenance queue and prevent a clean budget pause; maintenance settlement does not replay the SOP steps. Ordinary SOP retry and failure policy is unchanged.

Detached/background delegate tasks do not become Goal children merely because a Goal initiated them. A background path may participate in Goal mode only after it preserves the owning Goal relationship and reports terminal state and model usage back to it; otherwise it remains ordinary background work.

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
- SOP operator guide: [How SOPs run](../sop/how-it-works.md)

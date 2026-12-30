# Background work lifecycle

ZeroClaw has several ways to continue work after the inbound request that started it. Cron jobs, SOP runs, delegated tasks, and runtime-spawned subagents share some execution machinery, but they do not share one lifecycle or one durable store. Goal mode defines a related target contract that is not yet wired end to end.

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

Cron combines declarative membership with a SQLite execution store. Schedule computation, job types, the SQLite store, and the scheduler live in `zeroclaw-cron`; execution admission remains owned by the kernel. Runtime-created jobs and reconciled config jobs both carry an owning `agent_alias`; execution resolves that agent's security policy instead of running under an ambient daemon identity.

The scheduler polls for due, enabled, unclaimed rows, and keeps polling while jobs run. `scheduler.max_concurrent` caps how many jobs run at once across polls. A poll claims only as many rows as there are free slots, and a slot freed between polls goes at once to a row that was due at the last poll. Claiming a row prevents duplicate selection while it is in flight. Completion records bounded output, then reschedules a recurring job, deletes a successful auto-delete one-shot, or disables another one-shot. Scheduled claims and operator-triggered manual runs share per-run tokens, so they do not execute the same job concurrently. Declarative execution resolves its owner from the admitted config membership; imperative jobs retain their stored owner. Before a run begins, the claimed database row must still match the selected execution fields and the admitted declarative config. A versioned SHA-256 receipt of the complete declaration and its unique owner is committed with each reconciled row; it is a comparison witness, not a policy source. Missing, incompatible, or mismatched receipts withhold declarative work from scheduled and manual execution until reconciliation succeeds; operator reads can still inspect it. Reassigning a declarative job clears its last-run summary without transferring prior agents’ run history. A same-owner refresh keeps the summary. Operator-triggered manual runs execute on an owned worker task, so disconnecting the HTTP or RPC caller does not cancel the run or strand its claim; normal completion persists the result and releases the token. Cancellation before execution releases the claim immediately; if an in-flight scheduler future is aborted (for example, on a daemon reload exceeding the shutdown grace window), its guard unregisters the live claim token so the replacement scheduler’s startup recovery clears the stale lock without requiring a process restart while preserving claims held by still-running manual workers. Aborting a `cron_run` tool call releases its tokened claim on drop.

A declarative job may set `[cron.<alias>.pre_hook]` with `command` and optional `timeout_secs` (1–86,400, default 30). The hook runs in the daemon data directory under the admitted agent's shell policy and shared action budget, without implicit approval. Exit 0 proceeds, exit 10 records `skipped_precondition` without delivery or broadcast, and any other exit, denial, or timeout records `precondition_failed`. The hook is evaluated once per run, before job retries. A skipped one-shot is retained but disabled. The store records the skipped scheduled occurrence independently of the latest run summary and bounded history, so a later manual run cannot rearm it during reconciliation or startup catch-up. A changed declaration or an explicit resume can rearm it. When upgrading a database from before this receipt existed, disabled declarative one-shots with a declaration receipt are conservatively kept disabled even if their latest result no longer proves a skip; explicitly resume them or change their declaration to rearm them. Older binaries cannot enforce this receipt, so finish or explicitly rearm skipped work before downgrading. Hook execution currently supports native Unix only; Windows and Docker fail closed with a precondition failure rather than silently skipping the gate. On Linux, when the hook shell exits, its still-owned process group is signalled before the job body proceeds, including children that closed their output pipes. On other Unix platforms, early-exit children that close their pipes may outlive the hook. Cancellation and timeout also signal that group. This cannot undo an external effect or guarantee termination of a process that detached into another group.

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

[ADR-008](./decisions/ADR-008-goal-mode-control-plane-and-usage-accounting.md) accepts the task control plane as the future authority for goal lifecycle, ownership, route, principal, parent relation, and recovery eligibility. The repository contains goal storage and control-plane APIs, but production goal admission and execution are not yet wired end to end.

A background path may participate in goal mode only after it preserves the owning goal relationship and reports terminal state and model usage back to it. Until then, that path is ordinary background work rather than goal-mode execution.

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

- Cron scheduler and persistence: `crates/zeroclaw-cron/src/scheduler.rs`, `crates/zeroclaw-cron/src/store.rs`
- SOP engine and run stores: `crates/zeroclaw-runtime/src/sop/engine.rs`, `crates/zeroclaw-runtime/src/sop/store/`
- Delegation and subagent behavior: [Delegation & SubAgents](../agents/delegation.md), `crates/zeroclaw-runtime/src/tools/delegate.rs`, `crates/zeroclaw-runtime/src/tools/spawn_subagent.rs`, `crates/zeroclaw-runtime/src/subagent/mod.rs`
- Durable task control plane and recovery: `crates/zeroclaw-runtime/src/control_plane/`
- Goal-mode decision: [ADR-008](./decisions/ADR-008-goal-mode-control-plane-and-usage-accounting.md)
- SOP operator guide: [How SOPs run](../sop/how-it-works.md)

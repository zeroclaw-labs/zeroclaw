# Live changes to an agent's model (proposal)

An operator moves Research from a cloud model to a local model while Research is streaming and Support is waiting for tool approval. Both turns should finish once. Support should keep accepting work. Research's next turn in the same conversation should use the local model. This is the proposed v0.10 contract for a model edit submitted to a running, supervised daemon. [RFC #13258](https://github.com/zeroclaw-labs/zeroclaw/issues/13258) · [Roadmap to v1.0.0](https://github.com/zeroclaw-labs/zeroclaw/issues/12712)

## Current behavior

The daemon already publishes a typed config with a revision. RPC can refresh the provider for selected sessions. Two dispatcher tests simulate a busy turn by holding its provider-update lock. One asserts that editing another agent's selection succeeds. The other asserts that an edit requiring the held lock returns `SESSION_BUSY` within the client's timeout. The lock wait is bounded at three seconds. A full reload keeps the process ID while it rebuilds daemon components and rebinds listeners. [RPC tests at the proposal baseline](https://github.com/zeroclaw-labs/zeroclaw/blob/23d4bbf035bf807259ebe32d1d7b5a0463b665c7/crates/zeroclaw-runtime/src/rpc/dispatch.rs#L44264) · [Config lifecycle](./config-lifecycle.md)

## What a model edit would change

The proposed V5 registry stores reusable connections and separately named models. A connection owns endpoint and credential settings. A model selects a connection and carries its options. An agent selects an exact model key, such as `chat.local`. Keys can contain literal dots. This layout comes from the provider-registry series. [Original proposal](https://github.com/zeroclaw-labs/zeroclaw/pull/9809) · [Registry and runtime binding PR](https://github.com/zeroclaw-labs/zeroclaw/pull/12450)

At turn admission, resolve the effective selection using the existing override and routing rules. The turn holds its complete binding, including connection, options, permitted routes and fallback order, through streaming, retries and tool continuations. An authorized explicit in-turn switch selects a new binding for subsequent calls. An edit to the agent's default preserves a session's explicit selection. If that selection disappears, its owner must reselect or clear it before the session starts another turn. Authorization and revocation continue at their existing enforcement points. [Provider routing lifecycle](./provider-routing-lifecycle.md)

Prepare affected bindings before taking the shared writer lock. Under the existing admitted write, recheck the base revision, target incarnation, overrides and dependencies. Refuse a stale candidate or prepare it again. Compare the on-disk source to the editor's base and reject a detected external edit before replacing the file. A failed preflight or save preserves the previous publication. For the supervised RPC path, publish the saved revision and install its prepared handle at one admission boundary. A turn racing the edit sees the complete binding for the side of the boundary on which it was admitted. A running stream keeps its previous handle. Preparation and publication must allow unrelated targets to admit work.

## What the saved revision means

Return the receipt when the saved revision and its admission rule are visible. Use the existing per-target application status and access rules. The runtime must keep enforcing the admission decision even after a diagnostic record is evicted. [Generation-scoped config application](./decisions/ADR-012-generation-scoped-live-config-apply.md)

| Target state | Behavior for new turns |
| --- | --- |
| Applied | The consumer can admit the intended binding. Normal provider availability and explicitly configured fallback still apply. |
| Pending | An asynchronous consumer can return a retryable admission result while installing the binding. A missed deadline rejects that target. |
| Rejected after commit | Refuse new turns for the rejected target. A cloud-to-local switch must never silently send a new turn to the old cloud provider. Report the saved revision and how to repair it. A corrected edit can restore admission. |
| Queued for reload | Existing selections may continue on the installed connection after an ordinary credential or endpoint edit. A new selection requiring the queued connection revision waits for reload or a corrective edit. |

Check dependencies through shared presets, routes and fallbacks, including across later edits. A stale completion must never acknowledge a successor session or a newer revision of the same session. A pre-dispatch retry has no provider or tool side effects. Direct file edits retain their explicit reload path, and the standalone gateway retains its restart path. The initial live guarantee covers supervised CLI/RPC edits. Each additional consumer needs equivalent proof.

## Acceptance before the V5 cutover

1. Use two local test providers. Keep Research's original stream open past the current timeout and change its configured selection to the local model through the supervised CLI. Observe the write commit before releasing the stream. The original turn finishes once. With cloud fallback disabled, the next Research turn reaches only the local provider.
2. Let a second Support session finish a turn during the edit, then approve the original tool and verify it executes once. Preserve session identity, listener connection and daemon epoch. Check actual provider requests. Repeat with a shared fallback that makes Support an affected target.
3. Exercise a stale writer, a cancelled requester, session replacement and a late acknowledgement after a newer revision. Remove a session's explicit override target and verify that its owner can clear or reselect it. Induce post-commit refusal on an asynchronous consumer before claiming live support for it. Verify that a corrective edit restores admission and that status is visible only to an authorized caller. Queue a shared credential rotation and change an unrelated field. Existing selections should remain usable. A later selection that needs the queued revision must stay blocked until reload or repair.
4. Rehearse V4 migration, a second migration, editor round-trips and downgrade with the original owner-only backup. Preserve dotted keys, secret references, encrypted values and environment overrides. Verify parsing, embedding identity and effective fallback behavior. The first released V5 format must include structural conversion and working consumers.
5. Repeat edits while measuring idle memory, turn-admission latency and live client counts on a lightweight build. After turns complete or are cancelled, retired bindings should release their resources. The release decision belongs on the roadmap after independent review and the upgrade rehearsal.

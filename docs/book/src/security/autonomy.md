# Autonomy Levels

Autonomy is a per-agent setting that lives on a named risk profile: `[risk_profiles.<alias>].level`. Each agent references one risk profile via `agents.<alias>.risk_profile = "<profile-alias>"`. Three settings; `supervised` is the default.

`readonly` / `supervised` / `full` are the only accepted values; `read_only` (with an underscore) is rejected at config load. See the canonical [Minimal working example](../providers/configuration.md#minimal-working-example) for how the profile slots into a complete config.

## The three levels

### `readonly`

The agent can observe but not change anything. Permitted tools are the ones with no side effects:

- `file_read`, `file_list`
- `memory_search`
- `http` (GET only; POSTs blocked)
- `web_search`
- `time`

Useful for: a public-facing Q&A agent, an analysis-only deployment, or as a way to vet a new tool configuration before letting it write anything.

### `supervised` (default)

Low-risk tools run automatically. Medium-risk tools trigger an operator approval prompt. High-risk tools are blocked.

Risk classification:

| Risk | Examples | Behaviour |
|---|---|---|
| Low | `file_read`, `http GET`, `memory_search`, `web_search`, `time` | Runs |
| Medium | `file_write` within workspace, `shell` with allowed commands, `http POST` to allowed domains | Asks operator |
| High | `shell` with unknown/denied commands, `file_write` outside workspace, destructive patterns | Blocks |

**Approval channel:** the approval prompt is delivered through whichever channel initiated the conversation. Telegram uses inline keyboard buttons; Slack Socket Mode uses Block Kit buttons; Discord, Signal, Matrix, and WhatsApp embed a short token in the prompt and wait for a `<token> approve|deny|always` reply. In the CLI, it's an inline prompt. In ACP, the agent issues a `session/request_permission` JSON-RPC *request* from agent to client (not a `session/update` notification); the client responds with `{"outcome": {"outcome": "selected", "optionId": "allow-once|allow-always|reject-once"}}` or `{"outcome": {"outcome": "cancelled"}}` to approve, always-approve, or deny. See [ACP → `session/request_permission`](../channels/acp.md#sessionrequest_permission-agent--client-outbound-request).

**Timeout:** unanswered approval requests expire after the channel's `approval_timeout_secs` (default 120 for most channels; see each channel's config block). Timeouts are treated as denials.

### `full`

Uncovered tool calls flagged low/medium/high run without asking. `always_ask` still prompts even under Full: an exact name or `"*"` returns an approval prompt on the CLI, routes a request through a channel back-channel, or fails closed on a non-interactive surface with no approver. `workspace_only` is implicitly disabled (the agent can access paths outside the workspace); `forbidden_paths` still blocks; the OS-level sandbox (`sandbox_enabled` + `sandbox_backend`) still applies.

This is appropriate for trusted local dev, CI, or SOPs that need to run end-to-end without a human in the loop. Keep sensitive tools in `always_ask` if you need Full for everything else but still want a prompt (or a fail-closed deny) for those tools. If you need `full` + no workspace constraints + no sandboxing, see [YOLO mode](../getting-started/yolo.md).

## Unattended runs

Cron agent jobs, heartbeat phases, headless SOP steps, and `spawn_subagent` children run with no operator to answer a prompt. They enforce the owning agent's risk profile the same way a channel turn does: a tool the profile auto-approves (or Full autonomy allows) runs, and anything that would need a decision is denied before the tool runs. That covers every `always_ask` entry and, under `supervised`, every tool outside `auto_approve`.

To let a scheduled agent use a tool unattended, add it to that profile's `auto_approve`. Keep tools that must never act without a person in `always_ask`.

Outside headless SOP steps, approving a tool does not approve the command it carries. If a cron agent job, heartbeat phase, or `spawn_subagent` child calls `shell`, `schedule`, `cron_add`, `cron_update`, or `cron_run`, the command is checked as unapproved, so on a `supervised` profile with `require_approval_for_medium_risk` (the default) a medium-risk command is refused even when the profile auto-approves the tool.

### Cron announce recipients

A cron job created or edited through `cron_add` or `cron_update` with `delivery = { mode = "announce", channel, to }` can only reach what the agent could reach with `send_via`. `to` must be either:

- the conversation on the exact channel instance serving the turn, using its configured key such as `telegram.work`, or
- an `external_peers` entry of a `[peer_groups.*]` group that lists the agent in `agents` and covers `channel`, unless the same group lists it under `ignore`.

A group scoped to a bare channel type (`channel = "email"`) covers every alias of that type, and a dotted group (`channel = "email.work"`) covers only that alias. A bare delivery `channel` resolves to whichever instance of that type is active when the job runs, so only a bare-type group covers it; to use a dotted group, name its alias. `to` must match the `external_peers` entry exactly, because delivery sends it unchanged: case and a leading `@` count, and Matrix room IDs are case-sensitive. Any other `to` is refused with an error that names the recipient and channel, and no job is stored or changed.

When `cron_add` creates an agent job from a supported channel turn, omitted delivery defaults to that conversation.
For a webhook reply, use the originating sender as `to` and the originating conversation ID as `thread_id`.

The check applies to agent-authored jobs only. Jobs created from the CLI, the gateway API, or declarative `[cron.*]` config are operator decisions and are not scoped to an agent's peer groups. Jobs that already exist are not re-checked when they run, so after upgrading, review any stored job whose `delivery.to` is not a conversation or peer group recipient, using `zeroclaw cron list`, and remove or recreate it.

A cron agent job and a turn on a surface with no originating conversation (for example ACP or the gateway WebSocket) have no default target, so they can only announce to a peer group recipient.

## Per-tool overrides

`auto_approve`, `always_ask`, and `excluded_tools` live as flat lists of tool names on the risk profile (not nested tables). `always_ask` outranks Full autonomy, `auto_approve`, and a session-level "Always" grant: a listed tool (or `"*"`) still prompts. `excluded_tools` is also available per-channel (`channels.<type>.<alias>.excluded_tools`) to hide tools from specific surfaces without changing the profile. The per-channel list adds to the profile's and, unlike the profile's, still applies under Full autonomy. It also follows the work a turn starts: a delegate or sub-agent launched from that channel cannot use the excluded tools either. Work the restriction cannot follow (cron and scheduled jobs, SOP steps, changes to what later work runs through `sop_workshop`, `skill_manage` and `model_routing_config`, peer and A2A messages, external agent CLIs, `execute_pipeline`) is refused on a channel that sets `excluded_tools`, unless `[channels] restricted_channels_allow_detached_work = true`. Reading SOPs and skills with `sop_list`, `sop_status`, `skills_list` and `skill_view` stays available. The list goes by tool name, so it does not cover a file tool such as `file_write` or `file_edit` editing a skill or SOP file inside the workspace; on a restricted channel, exclude those tools as well if the workspace holds skills or SOPs. One path is not covered: a plugin tool that wakes another agent is not refused, and the woken agent runs under its own profile without the channel's list. On a restricted channel, add such plugin tools to `excluded_tools` as well.

## Cross-channel approval routing

By default an approval prompt is delivered through whichever channel initiated the conversation. To send a profile's tool approvals to a **distinct** approver channel instead (for example, an agent driven from a public channel whose risky actions must be approved by a separate ops channel, or by a different principal), set `approval_route` on the risk profile:

```toml
[risk_profiles.frontline.approval_route]
approver_channel = "matrix.ops"     # a channel registry key, NOT the originator
approver_recipient = "!ops:example.org" # Matrix room ID; route-specific destination
on_no_approver   = "deny"           # default; or "inherit-originator"
timeout_secs     = 120              # default; bounds the approver's response window
```

- `approver_channel` is the channel registry key that receives the approval request. Keys are platform-qualified, `<channel>.<alias>` (for example `matrix.ops` or `telegram.default`); a bare platform name (e.g. `matrix`) resolves only when it is the single channel of that platform. An alias on its own is not a registry key and will fail closed. When the route is set, the approval gate asks **only** that channel, not the originating one.
- `approver_recipient` is the destination on that channel, not the originator's recipient. It is channel-specific: use a Matrix room ID such as `!ops:example.org`, a Telegram chat ID such as `-1001234567890`, a Slack channel ID such as `C0123456789`, or a Discord channel ID such as `123456789012345678`. The configured destination is used for the approver hop; the origin recipient is never reused for it.
- `on_no_approver` decides what happens when the approver does not answer decisively, is unreachable, is not a registered channel, or times out:
  - `deny` (the default) fails closed and denies the tool call.
  - `inherit-originator` falls back to the originating-channel prompt (today's behavior).
- A missing or blank `approver_recipient` makes the approver unavailable. It follows `on_no_approver`: the default `deny` fails closed, while `inherit-originator` explicitly permits the originating-channel fallback.
- `timeout_secs` (default 120) bounds how long the gate waits for the approver before applying `on_no_approver`, so a hung approver channel cannot stall a turn.

When `approval_route` is absent (the default), approvals behave exactly as described above: delivered through whichever channel initiated the conversation. The fail-closed default means a misconfigured or unreachable approver denies rather than silently self-approving.

> **Scope.** `approval_route` is honored on both turn paths: the interactive, channel-driven path (a turn that carries a live channel handle, e.g. a streamed agent chat) and the non-interactive path that runs without an originating channel (gateway chat/webhook dispatch and agent-to-agent peer messages). On the non-interactive path the approver must be a **live, registered channel** in the running daemon (it is resolved through the daemon's channel registry); if that registry is unavailable (for example a one-shot CLI run with no channels started) or the named approver is not live, the gate falls back to the profile's non-interactive default, which fails closed (denies) under the default `on_no_approver = "deny"`.

Independent agentic delegates can use the target risk profile's explicit route across foreground, background, and parallel execution. Both the channel and recipient must be configured. The child gets a fresh approval manager, so the caller's session grants and originating client channel are not inherited. An unavailable approver fails closed even under `inherit-originator`, because the child has no origin channel. See [Independent delegate approvals](../agents/delegation.md#independent-delegate-approvals) for configuration and grant lifetime. Bounded agentic delegates retain their existing no-operator approval rules.

## Command allow list

For the shell tool specifically: if `allowed_commands` is non-empty, it's strict: any command not listed is blocked. The shell-policy validator handles destructive-pattern detection on top of the allowlist.

## Path rules

`workspace_only = true` restricts reads and writes to `<workspace>/**`, plus any
configured `allowed_roots` for the requested access mode. Absolute workspace,
allow-root, and `forbidden_paths` entries use path-component prefixes. When
more than one entry matches, the most specific prefix wins; a forbidden entry
wins an equal-depth tie. A forbidden subtree can therefore block part of the
workspace or an allowed root, while a narrow operator allow can remain usable
beneath a broad default forbidden root such as `/home` or `/tmp`.

Resolved file checks compare all matching entries after resolving filesystem
aliases, so spelling a forbidden subtree through a symlink does not bypass the
deny. These are absolute-prefix rules: they do not provide glob matching or
workspace-relative ignore-pattern semantics.

## Sandbox

OS-level sandboxing fields live on the same risk profile. See [Sandboxing](./sandboxing.md) for backend selection per OS.

## Environment passthrough

The shell tool runs in a minimal environment by default; expose specific env vars via the risk profile. Secrets (`API_KEY`, `_TOKEN`, `_SECRET`, `_PASSWORD` patterns) are *never* passed through automatically; list them explicitly or fetch from the secrets store inside the command.

## Per-channel stricter autonomy

Autonomy is per-agent, not per-channel. To run a public-facing channel at a stricter level than your main agent, define a second agent bound to a stricter risk profile and route that channel to it. Per-channel `excluded_tools` (`channels.<type>.<alias>.excluded_tools`) is the cheaper knob when you only need to hide individual tools, no second agent required.

## Observability

Approval requests, grants, denials, and timeouts all emit structured events via the infra crate:

```
INFO autonomy:approval_requested tool=file_write path=/tmp/foo.txt channel=discord user=alice
INFO autonomy:approval_granted   tool=file_write path=/tmp/foo.txt channel=discord user=alice
WARN autonomy:approval_timeout   tool=shell command="git push" channel=telegram user=bob
WARN autonomy:blocked            tool=shell command="rm -rf /tmp" reason="forbidden pattern"
```

Blocked calls, denials, and timeouts are audit-worthy, but they are not tool receipts. They emit observability events; [tool receipts](./tool-receipts.md) attach to successful tool results when receipts are enabled.

## Why not just a binary "safe mode"?

Because the useful middle ground is big. A user who wants agents to run scripts automatically but not push to master needs something between "everything's allowed" and "nothing's allowed". Three-level autonomy + per-tool overrides + command allowlists gives that knob without fragmenting the config.

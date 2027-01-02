# Scheduled jobs (cron)

The scheduler inside `zeroclaw daemon` runs jobs on a schedule. A job is either
a shell command or an agent prompt, and every job runs as one configured agent:
that agent's risk profile gates the job's shell commands, and an agent job runs
as a turn of that agent.

SOPs have their own cron trigger, which the SOP maintenance tick drives instead
of this scheduler. See [SOP cron triggers](../sop/fan-in/cron.md).

## Scheduler settings

The `[scheduler]` section controls the loop itself:

| Field | Default | Effect |
|---|---:|---|
| `enabled` | `true` | When `false`, the scheduler does not start, so no job fires on schedule. The daemon reads this when it starts or reloads, so changing it on a running daemon takes effect at the next reload or restart. A job can still be [run by hand](#running-a-job-by-hand). |
| `max_tasks` | `64` | Maximum stored jobs taken in one polling cycle. |
| `max_concurrent` | `4` | Maximum jobs running at once across polling cycles. |
| `jitter_secs` | `0` | Maximum extra delay in seconds for scheduled cron starts and the first daemon heartbeat. See [Spread scheduled starts](#spread-scheduled-starts). |
| `catch_up_on_startup` | `true` | Jobs whose next run passed while the daemon was down fire once at startup. Set `false` to skip the missed run instead: a recurring job waits for its next scheduled occurrence, and a one-time job whose time has passed is disabled and marked skipped. |
| `max_run_history` | `50` | Number of run records retained for each job. At least one is kept, even at `0`. |

## Spread scheduled starts

When jobs across several agents are due together, give them a small window in
which to start. Set it in seconds and restart the daemon to apply it to both
workers. For example, to spread hourly jobs over the first 30 seconds after
the scheduler sees them due, use the following setting.

```toml
[scheduler]
jitter_secs = 30
```

Omit the setting or use `0` to keep the original timing. Choose a whole number
from 0 to 300, smaller than your shortest cron cadence. The scheduler does not
infer a minimum interval from cron expressions. With heartbeat enabled the
window must be shorter than its interval and, in adaptive mode, shorter than
its configured minimum too.

Each job gets a stable offset from the installation's data directory, agent
alias and job id. Installations with identical inputs can pick the same offset.
A job waits before claiming a running slot. Polls during the wait do not reset
its deadline. Startup catch-up spreads eligible missed jobs over one window
before normal polling begins. Cron parsing, next-run calculation, retry backoff
and manual runs keep their existing behavior.

The daemon shifts only the first heartbeat wake. Subsequent waits use the
usual fixed or adaptive interval. The setting also applies to heartbeat when
cron is disabled. It does not apply to interactive turns or SOP triggers.

At debug level, look for `Scheduled cron dispatch` and
`First daemon heartbeat dispatch`. The field `jitter_ms` gives the selected
offset. The field `elapsed_ms` gives the observed delay since the job was
selected or the first heartbeat was due. A busy scheduler can start a job
later than the window if all slots are occupied.

## Declarative jobs in config

A `[cron.<id>]` entry defines a job in config. The map key is the job's stable
id. An agent claims the job by listing that id in its `cron_jobs`:

```toml
[cron.morning-digest]
name = "Morning digest"
job_type = "agent"
prompt = "Summarize yesterday's open issues and list the three most urgent."
schedule = { kind = "cron", expr = "0 9 * * 1-5", tz = "America/New_York" }
uses_memory = false
delivery = { mode = "announce", channel = "telegram.ops", to = "-1001234567890" }

[agents.digest]
cron_jobs = ["morning-digest"]
# ...the agent's model_provider, risk_profile and other settings
```

| Field | Default | Effect |
|---|---|---|
| `job_type` | `"shell"` | `"shell"` runs `command`; `"agent"` runs `prompt`. |
| `schedule` | (required) | `{ kind = "cron", expr = "...", tz = "..." }` for a five-field cron expression with an optional IANA timezone, `{ kind = "every", every_ms = 3600000 }` for a fixed interval, or `{ kind = "at", at = "2030-01-01T09:00:00Z" }` for a run at an RFC 3339 time. A declarative `at` job can run again after a restart; see [One-time jobs in config](#one-time-jobs-in-config). |
| `command` | | Shell command. Required for a shell job. |
| `prompt` | | Agent prompt. Required for an agent job. |
| `name` | | Human-readable name, shown in the dashboard's job list and in the agent prompt prefix. `zeroclaw cron list` does not print it. |
| `enabled` | `true` | A disabled job stays defined but does not run on schedule. It can still be [run by hand](#running-a-job-by-hand). |
| `model` | | Model override for an agent job. See [Choosing the model](#choosing-the-model). |
| `allowed_tools` | | Tool allowlist for an agent job. See [Tools](#tools). |
| `uses_memory` | `true` | Whether an agent job recalls memory before it runs. See [Memory and sessions](#memory-and-sessions). |
| `session_target` | `"isolated"` | `"isolated"` or `"main"`. See [Memory and sessions](#memory-and-sessions). |
| `delivery` | none | Where to send the job's output. See [Delivery](#delivery). |
| `shell_output_format` | `"wrapped"` | Shell jobs only. See [Shell jobs](#shell-jobs). |

A new declarative job needs exactly one enabled agent to claim it. An entry
that no enabled agent claims, or that two enabled agents claim, is skipped with
a warning instead of being stored under an arbitrary agent.

When the scheduler starts, it reconciles declarative jobs into its job store.
The config entry wins over the stored copy, and removing an entry from config
deletes that job and its run history. The reconciliation leaves jobs created at
runtime alone, with one exception: a config entry whose id is the id of a
runtime job replaces that job, which is declarative from then on.

The stored owner is the exception to the config entry winning. A job already
in the store runs as its stored owner for as long as that agent is enabled,
even after its claim is moved to another agent, removed, or repeated under a
second agent in config. The claims are read again only when the stored owner is
disabled or no longer configured. The job then runs as the one enabled agent
that claims it. With no such agent it is refused, and the scheduler logs that
the job has no single owning agent.

### One-time jobs in config

A declarative `at` job is not remembered once it has run successfully on
schedule. Its stored copy is deleted after that run, though its run history is
kept, and the next time the scheduler starts, the reconciliation creates it
again from the config entry with the same time. That
time is now in the past, so with `catch_up_on_startup` on, which is the default,
the job runs again, once for every daemon start. Remove the entry from config
after it has run, or create one-time jobs at runtime with `zeroclaw cron once`
or `zeroclaw cron add-at`: those have no config entry to be created from again.

## Jobs created at runtime

The `zeroclaw cron` commands create and manage stored jobs. The commands that
create or update a job name its owning agent with `--agent`, which is required.
Without `--prompt`, the job argument is a shell command:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw cron add '0 9 * * 1-5' 'Summarize open issues' --agent digest --prompt --tz America/New_York
zeroclaw cron add-every 3600000 'df -h .' --agent ops
zeroclaw cron once 30m 'Check the deploy finished' --agent ops --prompt
zeroclaw cron add-at 2030-01-01T09:00:00Z 'Send the monthly report' --agent digest --prompt
zeroclaw cron list
zeroclaw cron update <id> --agent digest --expression '0 8 * * 1-5'
zeroclaw cron pause <id>
zeroclaw cron resume <id>
zeroclaw cron remove <id>
```

</div>

On `cron update`, `--agent` also reassigns a job created at runtime: the agent
it names becomes the job's owner. Name the job's current owner to leave
ownership unchanged. A declarative job cannot be reassigned this way, and
naming a different agent for one is refused.

Prompt jobs also accept `--allowed-tool` (repeatable) and `--uses-memory false`.
`--channel`, `--to`, `--thread`, and `--no-best-effort` configure delivery. The
[CLI reference](../reference/cli.md) lists every flag.

Agents can schedule jobs with the `cron_add` and `cron_update` tools, and the
gateway's `POST /api/cron` endpoint, which the dashboard uses, creates them over
HTTP. The tools and the endpoint accept a `model` override. The CLI has no
`--model` flag yet, so set a job's model in config, through a tool, or with the
endpoint.

To create a paused agent or shell job, include `"enabled": false` in the JSON
body of `POST /api/cron`. The scheduler skips the job until you resume it.
Omit `enabled` or send `true` to start enabled. The endpoint rejects non-boolean
values, including `null`. A paused shell job still has to pass the usual command
and approval checks.

## Agent jobs

An agent job runs its prompt as a turn of the owning agent. The prompt is
prefixed with `[cron:<id> <name>]` so the agent can tell a scheduled run from a
conversation.

### Choosing the model

By default, an agent job uses the owning agent's model provider and model. Set
`model` to run the job on another model. A plain model name replaces the model
only, and the provider stays the agent's `model_provider`. A `hint:<name>` value
is resolved through `[[model_routes]]` as it is anywhere else, and the route it
matches can name a different provider; see
[Hint-based model routes](../providers/routing.md#hint-based-model-routes).
Setting `model` also skips the agent's automatic effort routing for that run.

To run a job on a different provider without a route, such as a free local
model for a low-priority digest, configure a small agent whose `model_provider`
points at that provider and make it the job's owner.

### Tools

An agent job gets the agent's usual tools except the scheduler tools that
change or start jobs (`cron_add`, `cron_update`, `cron_remove`, `cron_run`, and
`schedule`), so a job cannot reschedule itself. The read-only `cron_list` and
`cron_runs` are not withheld, but the agent's approval rules apply to them as
to any other tool, and both refuse while `[scheduler] enabled = false`. Setting `allowed_tools` restricts the agent's
built-in and MCP tools to the listed ones. Tools that the agent's skills
contribute are added after that filter and stay available whatever the list
says. One of the five withheld scheduler tools is available only when
`allowed_tools` names it and the owning agent's own tool policy allows it, so
list one only when the job should manage jobs.

An empty list passed to `cron_add` or `cron_update` is not a restriction. It
clears the allowlist, and the job gets the agent's usual tools again.

### Memory and sessions

With `uses_memory = true`, the run recalls memory context before it starts. With
`uses_memory = false`, nothing is recalled from the memory backend and the
memory tools are removed. It does not take the workspace's `MEMORY.md` out of
the system prompt of an agent whose prompt includes that file. Use `false` for
stateless digest and report jobs. Cron runs never auto-save their conversation to memory.

`session_target` sets the session that a run's automatic memory recall is
scoped to. `"isolated"` gives each run a session of its own, and `"main"` makes
every run share one. It does not scope what a run saves: the `memory_store`
tool stores without a session, so one run can save something a later run
recalls. Neither value continues a conversation: every run starts from the
job's prompt with a new history.

## Shell jobs

A shell job runs `command` under the owning agent's risk profile, so a command
that profile does not allow is refused.

A shell job whose command fails is run again, up to `[reliability] scheduler_retries`
more times (default `2`), unless the security policy refused the command. A
command that has a side effect before it fails can therefore repeat it. A
failed agent turn is retried the same way. A run that fails only because its
announcement could not be delivered is not retried.

`shell_output_format` controls what the job returns:

- `"wrapped"` (default) returns stdout and stderr in a `status=... / stdout: /
  stderr:` envelope.
- `"raw"` returns trimmed stdout when the process exits zero. A non-zero exit
  still returns the wrapped envelope for diagnosis.

In both formats, a failure that never reaches a process exit (a security-policy
denial, a spawn failure, or a timeout) returns a plain error string. Setting
`shell_output_format` to `"raw"` on an agent job is a configuration error.

## Delivery

Every run's output is recorded in the run history, cut to 16 KiB when it is
longer. Without `delivery`, or with
`mode = "none"`, it is not sent to a channel. With `mode = "announce"`, it is:

| Field | Effect |
|---|---|
| `channel` | Channel as `<type>.<alias>`, for example `"telegram.ops"`. A bare type such as `"telegram"` resolves only while exactly one instance of that type is running, so prefer the aliased form. |
| `to` | Recipient on that channel, such as a Telegram chat id. |
| `thread_id` | Optional thread or conversation id, for channels that route on one. |
| `best_effort` | Default `true`: a failed delivery does not fail the job. Set `false` to mark the run failed when delivery fails. |

One case announces without being asked. When an agent calls `cron_add` for an
agent job, or with any non-empty `prompt`, from a conversation on Telegram,
Discord, Slack, Mattermost, Matrix, DingTalk, Lark, Feishu or Nostr, the delivery
fields the call leaves out default to an
announcement back to that chat or channel: `mode` becomes `"announce"`, and
`channel` and `to` are filled in. `thread_id` is not, so a job created inside a
thread or topic can post outside it. Pass `mode = "none"` to stop the
announcement.

`delivery` does not cover the dashboard. The daemon pushes the result of every
scheduled run, and of every run started from the dashboard or zerocode, to
every connected dashboard, and a dashboard with a chat open shows the output in
that conversation, whichever agent or job it came from. `mode = "none"` does not
prevent this, so do not rely on it to keep a job's output out of the dashboard.
A run started with the `cron_run` tool is the exception: its result is not
pushed.

A result that is only `NO_REPLY`, or that starts with `NO_REPLY:` or
`NO_REPLY[INFO]:`, is treated as nothing to report: it is recorded in the run
history but neither announced nor pushed to the dashboard.
For prompt jobs, a reply consisting solely of `HEARTBEAT_OK` is also quiet.
Shell jobs can still report that literal text.

## Running a job by hand

A job can be run once, immediately, outside its schedule. The web dashboard's
run action does this through the gateway's `POST /api/cron/{id}/run` endpoint,
and zerocode does it over RPC. Neither path
reads `[scheduler] enabled` or the job's own `enabled`, so disabling the
scheduler or a job does not stop a manual run. Agents can do the same with the
`cron_run` tool, which is refused while `[scheduler] enabled = false`. A manual
run does not change when the job next runs on schedule, and it does not use up
a one-time job.

## When a job does not run

- Confirm `zeroclaw daemon` is running and `[scheduler] enabled` was not `false`
  when it last started or reloaded.
- For a declarative job, confirm its owning agent is enabled. A job that is new,
  or whose stored owner is disabled or no longer configured, needs exactly one
  **enabled** agent listing its id in `cron_jobs`. The daemon log names jobs
  skipped or refused for having no single owner.
- Confirm the job has the `command` or `prompt` its `job_type` requires. An
  invalid declarative entry stops the reconciliation, which the scheduler logs
  as a warning.

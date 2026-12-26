# zerocode

zerocode is ZeroClaw's terminal interface for managing configuration,
chatting with agents, and monitoring your daemon. It connects over a local
IPC stream, a Unix domain socket on Unix or a named pipe on Windows, or
over WebSocket Secure (WSS) for remote use.

It is the primary way to operate a running ZeroClaw: the [Config](./config.md)
pane is the preferred path for changing settings, the Code and Chat panes drive
agents, and the connection works the same whether the daemon is local or on a
remote host.

- [Running zerocode](./running.md): local setup and CLI flags.
- [Config pane](./config.md): the preferred way to change settings.
- [Themes & terminal colours](./themes.md): named palettes and per-agent themes.
- [Remote setup (WSS)](./remote.md): connect to a daemon on another machine.
- [Environment pass-through](./environment.md): how env vars reach agent shells.

## Choose a provider for one session or the agent

In Code or Chat, type `/model-provider` and press Enter, or click the provider
in the session header. Select a configured profile with the arrow keys.

- **This session**. Press Enter or click a row to override the provider for
  this conversation. The saved agent default stays unchanged.
- **Save as agent default**. Press Space or click the default action. Check
  the agent and profile, then press Ctrl+S or click Save. Enter and Escape
  cancel the confirmation. Keys and clicks sent before it appears are ignored.
  Widen a small terminal if the target cannot fit. Current session overrides
  keep their priority.

These are the default shortcuts. The picker shows your configured bindings.
The default action writes `agents.<alias>.model_provider` through the daemon.
If any setting changes while the picker is open, nothing is saved. Reopen the
picker and check the selection again. A default that comes from an environment
variable cannot be saved here.

On a daemon with live switching, **Pending** means the session has yet to
adopt the saved selection. A running response finishes on its original model.
**Applied live** confirms that session's adoption. A save alone does not
confirm a live switch. Press **s** in [Config](./config.md) for the daemon's
recent results, including any separate daemon reload requirement. After a save
in Config, that view lists only the results of that save.

**Last reply** identifies the provider and model reported for the latest
completed turn. A fallback can serve one response without changing the saved
default. A provider you choose afterwards appears before it until the next reply
completes. The label is removed when a refreshed conversation has a newer
reply, because stored history does not record which provider served it.

## Transcript times

The transcript uses dividers before prompts after a day change or at least 15 minutes of inactivity. A finished turn that lasts at least one minute has a duration footer. Times use the viewer's local timezone, a 24-hour clock (`HH:MM`), and ISO dates (`YYYY-MM-DD`) in every locale. Labels such as "Today" and "Yesterday" and duration units use the selected language.

Live entries use the client's receive time. After an ACP history reload, the original prompt uses the daemon's recorded turn start time, and other rows use the finalization time. A later user row in the same checkpointed turn also uses the finalization time because its arrival time is not recorded. Clock skew between a remote client and daemon can therefore move dividers or footers after a reload. Recovered turns have no duration footer because the recovery time does not describe when the turn stopped.

Chat history omits times until the backend preserves individual message timestamps across transcript rewrites. History from older daemons without timestamps also has no time marks.

## Refresh a session

Press **F5** in Code or Chat to refresh the focused session after another authorized client completes a turn in it. This reads the daemon's current session state and durable transcript. It does not cancel a running turn or poll in the background. If the session is busy, wait for the turn to finish and press F5 again.

Refresh keeps your composer draft, attachments, queued messages, and pending approvals or questions. It retains selection and reading position by matching unchanged transcript entries. If selected content or a reading anchor no longer exists in the stored history, refresh keeps the current view and shows a retry notice instead of discarding it. Read failures also retain the last valid transcript. Refresh is a point-in-time read, not live mirroring of another client's output.

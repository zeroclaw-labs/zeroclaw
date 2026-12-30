# Service & Daemon

This page is the operations-side companion to [Setup → Service management](../setup/service.md); that page covers installing and uninstalling the service. This page covers running it: tuning, resource limits, graceful restarts, and multi-workspace setups.

## Choosing between user and system scope

| Scope | Good for | Downside |
|---|---|---|
| User | Laptop, single-user dev box, simple deployments | Only runs when the user is logged in (Linux with a desktop, macOS) unless you enable lingering |
| System | Headless servers, SBCs, VPSes, multi-user hosts | Needs root to install; gets its own user account |

On desktop Linux, enable user-service lingering so the user service persists across logouts:

<div class="os-tabs-src">

#### sh

```sh
loginctl enable-linger $USER
```

</div>

Without lingering, a user-scope systemd service stops when the last session closes.

## Restart behaviour

The installed systemd user unit (`~/.config/systemd/user/zeroclaw.service`) uses:

```ini
Restart=always
RestartSec=3
```

systemd restarts the daemon on any exit with a 3-second backoff. There is no exit-code allowlist, so a daemon that fails fast on a bad config will flap; fix the config and `systemctl --user restart zeroclaw` rather than relying on the service to give up.

On macOS, the LaunchAgent (`~/Library/LaunchAgents/com.zeroclaw.daemon.plist`) sets `RunAtLoad` and `KeepAlive` to `true`, so launchd keeps the daemon running and relaunches it whenever it exits.

On Windows, `zeroclaw service install` registers a Task Scheduler task triggered `ONLOGON` at the `LIMITED` run level. It starts the daemon at logon; it does not add an automatic restart-on-failure policy.

## Graceful shutdown

On Unix the daemon traps `SIGINT` and `SIGTERM`; on Windows it traps Ctrl+C (`ctrl_c`). Any of these triggers a clean shutdown: the daemon stops its channel server and the gateway listener and exits.

Before transport teardown, a graceful shutdown waits for each admitted Goal
operation to settle, as a reload does.

`SIGHUP` is ignored (the daemon stays running). A reload requested via the `/admin/reload` endpoint restarts the daemon loop in place rather than exiting.

An in-place reload starts a replacement generation over the same durable sessions, so it waits for the RPC connections the retiring generation accepted to finish, including any agent turn still unwinding after a forced teardown. If that wait runs out of budget, the reload is refused and the daemon shuts down instead. The refusal is deliberate: exiting is what keeps a replacement generation from overlapping work that the old one never retired.

How the daemon comes back after a refusal depends on what was running it:

- Under the installed systemd unit (`Restart=always`) or launchd LaunchAgent (`KeepAlive`), the service manager starts a fresh daemon process, as described under Restart behaviour.
- Under the Windows `ONLOGON` task, which has no restart-on-failure policy, the daemon stays down until you restart it manually or the next logon.
- When ZeroCode started the daemon itself, which it does by spawning an ephemeral daemon whenever it finds no local endpoint, ZeroCode owns that child and replaces it itself instead of waiting on a service manager. It makes a single automatic respawn attempt per disconnect, and flags the daemon as needing attention if that attempt does not come back.

Conversation memory is written to SQLite as it is produced, not buffered until shutdown, so a clean stop does not depend on a flush step. Session transcripts differ by surface. A channel conversation stores the inbound message when it arrives and the reply when the turn ends. A gateway WebSocket chat turn marks its session `running` when it starts and writes the transcript once, when the turn ends, including the prompt that started it. Tool receipts are in-band HMAC tokens in the conversation, not a separate on-disk log. A hard `SIGKILL` skips the clean teardown but does not corrupt already-committed data; what is lost is the turn that was in flight, and for a gateway chat turn that includes its prompt.

### Stop timeout

A stop request does not cut gateway work off. After `SIGINT` or `SIGTERM` the daemon stops admitting new agent turns, tears down its other components, and then waits for the gateway turns it had already admitted to finish and persist before it exits. That wait has no deadline of its own; while it lasts the daemon logs a warning every 30 seconds naming the agents with pending work. The service manager's stop budget is therefore what bounds it:

- systemd: the installed unit sets `TimeoutStopSec=600` (systemd's default is 90 seconds) and `KillMode=mixed`, so the stop signal goes to the daemon alone. With the default kill mode systemd would signal every process in the unit at once, including the MCP servers and shell commands the draining turns still depend on.
- OpenRC: the init script sets `retry="TERM/600/KILL/5"`.
- launchd: not changed. The LaunchAgent runs the daemon under a wrapper that forwards the signal and kills the daemon 10 seconds later, so a long turn is still lost on macOS.

When the budget runs out the service manager sends `SIGKILL`, and the in-flight turn is lost as described above. The cost of the larger budget is that a turn which never finishes delays a stop or restart by up to ten minutes, and `zeroclaw service stop` waits with it; an idle daemon stops as quickly as before. A service installed by an earlier version keeps its old settings until you run `zeroclaw service install` again, or, on systemd, add a drop-in with the values you want. The wait covers turns admitted through the gateway; channel turns follow the channel server's own teardown.

## Service control during an agent request

`service stop`, `service restart`, and `service uninstall` refuse to run inside a
scoped agent tool process. The existing `ZEROCLAW_SESSION_ID` environment marker
identifies that context; the check runs before service-manager commands or
service-file deletion. Finish and report the current operation first, then have
an independent operator run the service command after active work settles.
Status, logs, and ordinary independent operator service control remain available.
This prevents accidental self-interruption, not every possible daemon termination:
it is not a security boundary or proof of daemon ancestry and does not intercept
raw service-manager commands. Do not clear the marker to work around it.

When a channel transcript is restored with a trailing user request and no durable
final answer, recovery appends one interruption record while preserving the
original request. The record explains that tool effects may already have occurred
and that current state and operation receipts must be checked before any repeated
mutation. Repeated hydration does not append another record for that same turn;
a subsequent request remains a separate turn. Recovery neither automatically
replays tools nor proves that an interruption notice reached Discord or another
channel. A missing final answer is not evidence that the external action failed.

## Manual start for debugging

Skip the service and run the daemon directly:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw service stop     # free the gateway port if the service is running
zeroclaw daemon
```

</div>

`zeroclaw daemon` runs in the foreground, logs to stderr, and is the same process the service runs, just without the service harness. Useful when:

- Diagnosing startup failures that the service swallows
- Running under `gdb` / `lldb`
- Testing a config change before committing to it

Terminate with Ctrl-C, same graceful shutdown semantics as SIGTERM.

## Resource limits

### Linux: systemd

Add to a drop-in:

<div class="os-tabs-src">

#### sh

```sh
systemctl --user edit zeroclaw.service
```

</div>

```ini
[Service]
MemoryMax=2G
CPUQuota=200%            # two cores
LimitNOFILE=16384        # if opening many channel sockets
```

Reload and restart:

<div class="os-tabs-src">

#### sh

```sh
systemctl --user daemon-reload
systemctl --user restart zeroclaw
```

</div>

### macOS: launchd

Edit `~/Library/LaunchAgents/com.zeroclaw.daemon.plist`:

```xml
<key>SoftResourceLimits</key>
<dict>
  <key>NumberOfFiles</key>
  <integer>16384</integer>
</dict>
```

Unload + load the plist to apply:

<div class="os-tabs-src">

#### sh

```sh
launchctl unload ~/Library/LaunchAgents/com.zeroclaw.daemon.plist
launchctl load ~/Library/LaunchAgents/com.zeroclaw.daemon.plist
```

</div>

### Docker

Compose:

```yaml
services:
  zeroclaw:
    image: ghcr.io/zeroclaw-labs/zeroclaw:latest
    mem_limit: 2g
    cpus: 2.0
    ulimits:
      nofile: 16384
```

## Running multiple workspaces

Each ZeroClaw daemon owns one config directory (which contains its `data/` dir). To run two side by side, give each its own config directory via `--config-dir` (or the `ZEROCLAW_CONFIG_DIR` env var):

<div class="os-tabs-src">

#### sh

```sh
zeroclaw --config-dir ~/.zeroclaw-home daemon
zeroclaw --config-dir ~/.zeroclaw-work daemon
```

</div>

Each instance reads its own config, its own `data/` (memory, sessions), its own gateway port (set per config), and its own channel bindings. Memory stays separate; a Telegram bot in one config dir doesn't know about the other.

`zeroclaw service install` always installs a single unit pointed at the default config directory; it has no flag to name or parameterize instances. To run more than one as a persistent service, hand-author a second unit file (copy `~/.config/systemd/user/zeroclaw.service` to a new name) whose `ExecStart` passes `--config-dir <dir>`, then enable it separately.

Don't point two daemons at the same config directory. SQLite is single-writer; the second will fail on startup.

## Observing restarts and crashes

<div class="os-tabs-src">

#### sh

```sh
# Linux
journalctl --user -u zeroclaw --since "1 day ago" | grep -E 'Started|Stopped|failed'

# macOS
log show --predicate 'process == "zeroclaw"' --last 1d | grep -E 'start|stop|error'
```

</div>

If you're seeing repeated restarts, enable debug logging (`RUST_LOG=debug` via the unit file's `Environment=`) and let one more crash happen to capture the full trace.

## See also

- [Setup → Service management](../setup/service.md)
- [Logs & observability](./observability.md)
- [Troubleshooting](./troubleshooting.md)

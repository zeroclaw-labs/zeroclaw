# Service Management

Neuro ships with first-class service integration for systemd (Linux), launchctl (macOS), and Task Scheduler (Windows). All three are driven by one CLI surface:

<div class="os-tabs-src">

#### sh

```sh
neuro service install     # register the service
neuro service start       # start it
neuro service stop        # stop it
neuro service restart     # stop + start
neuro service status      # running / stopped, last exit code
neuro service uninstall   # remove it
```

</div>

The platform-specific backends are implemented in `crates/neuro-runtime/src/service/`. You don't have to think about them, but knowing what they produce helps when debugging.

## Linux: systemd

`neuro service install` writes a user-scoped unit at `~/.config/systemd/user/neuro.service`.

The unit:

- `Type=simple` with the agent process staying in the foreground
- `ExecStart={cargo-bin}/neuro daemon`
- `Restart=always` with `RestartSec=3`
- `Environment=HOME=%h` so headless browser tools can create profile/cache dirs
- `Environment=XDG_RUNTIME_DIR=/run/user/%U` and `Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/%U/bus` so the in-agent `/restart` command can queue a restart job via `systemd-run --user`
- `PassEnvironment=DISPLAY` so graphical browser tools can reach the user session
- `WantedBy=default.target`

`neuro service install` also enables lingering for the service user (see below), so a fresh install is restartable and survives logout without any manual step.

### Manual control (systemd)

<div class="os-tabs-src">

#### sh

```sh
systemctl --user start neuro
systemctl --user stop neuro
systemctl --user status neuro
systemctl --user enable neuro     # start on login
```

</div>

### Logs

<div class="os-tabs-src">

#### sh

```sh
journalctl --user -u neuro -f        # follow
journalctl --user -u neuro --since "1h ago"
```

</div>

### Environment overrides (systemd)

Use a user-service override when the daemon needs environment variables that are not present in your interactive shell:

<div class="os-tabs-src">

#### sh

```sh
systemctl --user edit neuro.service
```

</div>

For example, a Bedrock profile that uses `credential_process` needs `AWS_PROFILE` in the service environment:

```ini
[Service]
Environment=AWS_PROFILE=neuro-bedrock
```

After saving the override, reload and restart the user service:

<div class="os-tabs-src">

#### sh

```sh
systemctl --user daemon-reload
systemctl --user restart neuro
journalctl --user -u neuro -f
```

</div>

The generated user service sets `HOME=%h`, so provider code that reads files under the service user's home directory can resolve paths such as `~/.aws/config`. If an override references an executable, use an absolute path; systemd services often run with a smaller `PATH` than an interactive shell.

### Starting before user login

The CLI only ever writes a user-scoped unit (`systemctl --user`), which by default starts at login and stops at logout. To keep Neuro running on a headless box without an active session, lingering must be enabled for the service user.

`neuro service install` and `neuro service start` attempt this automatically (via passwordless `sudo -n loginctl enable-linger`, falling back to plain `loginctl`). If neither has the required privileges, the command prints a warning and you can run it yourself:

<div class="os-tabs-src">

#### sh

```sh
sudo loginctl enable-linger $USER
systemctl --user enable --now neuro
```

</div>

Verify it took effect:

<div class="os-tabs-src">

#### sh

```sh
loginctl show-user "$USER" --property=Linger   # expect Linger=yes
```

</div>

Lingering matters for more than boot: without it the user manager exits with your login session, so `systemctl --user` — and therefore the agent's `/restart` command — stops working.

### Restarting the daemon

The agent's `/restart` command does **not** require `sudo`. It queues a detached job with `systemd-run --user`, which restarts `neuro.service` from outside the unit's cgroup (a plain `systemctl --user restart` would be killed mid-flight by `KillMode=control-group`). This works because the generated unit exports `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS`.

If `/restart` fails, check:

<div class="os-tabs-src">

#### sh

```sh
systemctl --user status neuro            # is the user manager reachable?
loginctl show-user "$USER" --property=Linger
systemd-run --user --no-block --on-active=1s -- systemctl --user restart neuro.service
```

</div>

A `Failed to connect to user scope bus` error means the unit predates the current template — re-run `neuro service install` to regenerate it.

## Linux: system scope (servers)

The user-scope install above is the right default for a workstation, but on a server it carries two costs: the user manager must be kept alive with `loginctl enable-linger`, and `/restart` needs a reachable session bus. Both disappear if the unit lives in the system manager instead.

```sh
sudo neuro service install --system
sudo neuro service start
```

This writes a root-owned unit to `/etc/systemd/system/neuro.service` running as the dedicated `neuro` system account:

```ini
[Service]
User=neuro
Group=neuro
SupplementaryGroups=gpio spi i2c
WorkingDirectory=/var/lib/neuro
ExecStart=/usr/local/bin/neuro --config-dir /etc/neuro daemon
Environment=HOME=/var/lib/neuro
NoNewPrivileges=yes
PrivateTmp=yes
```

Runtime paths differ from the user-scope install:

| | User scope | System scope |
|---|---|---|
| Unit | `~/.config/systemd/user/neuro.service` | `/etc/systemd/system/neuro.service` |
| Config | `~/.neuro/config.toml` | `/etc/neuro/config.toml` |
| State / `HOME` | user home | `/var/lib/neuro` |
| Logs | `journalctl --user -u neuro` | `journalctl -u neuro` |
| Runs as | invoking user | `neuro` system account |
| Needs linger | yes | **no** |
| Needs session bus | yes | **no** |

Because the system manager is always running, `/restart` queues a plain `systemctl restart neuro.service` — no `systemd-run --user`, no session bus, no privilege escalation. The CLI detects which scope is active by probing for the system unit file, so `status`, `logs`, `stop`, `restart`, and `uninstall` all follow the installed scope automatically.

`--system` requires root and is systemd-only. On OpenRC hosts, `sudo neuro service install` already provisions a system-scope service with the dedicated `neuro` account, so `--system` is rejected there.

To migrate an existing user-scope install to system scope, run `sudo neuro service install --system`; the installer copies `config.toml` from the invoking user's config directory into `/etc/neuro` when that file does not already exist. Afterwards, remove the old user unit with `neuro service uninstall` (run as the original user, before the system unit exists) or delete `~/.config/systemd/user/neuro.service` and run `systemctl --user daemon-reload`.

### Preconditions the installer enforces

Two conditions are checked before the unit is written, because both produce a service that installs cleanly and then never starts. The installer fails with the repair command rather than leaving a broken unit behind.

**The binary must be reachable by the `neuro` account.** `ExecStart` points at the binary that ran the install. If that binary lives under `/home/<user>` — including `~/.cargo/bin/neuro` — the service account usually cannot traverse the path, because home directories default to mode `0750` or `0700`. systemd then fails the unit with `status=203/EXEC` before `ExecStart` runs. Install system-wide first:

```bash
sudo install -m 0755 "$(command -v neuro)" /usr/local/bin/neuro
sudo /usr/local/bin/neuro service install --system
```

The user-scope install only warns about this, because there the unit runs as the invoking user, who can traverse their own home.

**The `neuro` account's home must be `/var/lib/neuro` or `/nonexistent`.** The unit sets `HOME=/var/lib/neuro` and `WorkingDirectory=/var/lib/neuro`, so a passwd home pointing elsewhere means anything resolving `~` writes outside the directory the service account owns. `useradd -r` on Debian and Ubuntu defaults to `/home/neuro`, which trips this check. Repair with:

```bash
sudo usermod -d /var/lib/neuro neuro
```

### Reading the config as an operator

`/etc/neuro/config.toml` is mode `0600` owned by `neuro`, because it holds API keys. A non-root operator therefore cannot read it, and `neuro --config-dir /etc/neuro config list` fails with `Permission denied`. That is expected, not a broken install — prefix the command with `sudo`. Root reads the file through `CAP_DAC_OVERRIDE`, so `sudo neuro --config-dir /etc/neuro config list` works.

## Linux: OpenRC

Detected automatically when `/run/openrc` exists (Alpine, some Gentoo configs).

<div class="os-tabs-src">

#### sh

```sh
neuro service install   # writes /etc/init.d/neuro
rc-service neuro start
rc-update add neuro default    # start on boot
```

</div>

OpenRC keeps daemon output in `/var/log/neuro/access.log` and
`/var/log/neuro/error.log`. Each file retains recent output within an 8 MiB
bound. Reinstall and restart the service after upgrading so the generated init
script uses bounded logger processes.

## macOS: LaunchAgent

`neuro service install` writes `~/Library/LaunchAgents/com.neuro.daemon.plist` and loads it.

<div class="os-tabs-src">

#### sh

```sh
launchctl list | grep neuro
launchctl unload ~/Library/LaunchAgents/com.neuro.daemon.plist
launchctl load ~/Library/LaunchAgents/com.neuro.daemon.plist
```

</div>

Logs go to `<config-dir>/logs/` as `daemon.stdout.log` and `daemon.stderr.log` (for a default install, `~/.neuro/logs/`). Homebrew installs write to `$HOMEBREW_PREFIX/var/neuro/logs/` instead. Each launchd capture file retains recent output within an 8 MiB bound. Reinstall and restart the service after upgrading so the generated LaunchAgent uses bounded capture. `neuro service logs` tails whichever of the two files hold output, so a daemon that only writes to stdout still shows up; `--follow` watches both, so a failure written to `daemon.stderr.log` after startup still reaches a running viewer. When more than one file is shown, `tail` labels each block with a `==> path <==` header.

### Homebrew-managed

If installed via Homebrew, `brew services` is the preferred interface:

<div class="os-tabs-src">

#### sh

```sh
brew services start neuro
brew services restart neuro
brew services info neuro
```

</div>

Don't mix `neuro service` CLI commands with `brew services`, pick one. Both end up writing a plist; having both around confuses `launchctl`.

## Windows: Task Scheduler

`neuro service install` creates a per-user scheduled task named **Neuro Daemon**:

- Trigger: at logon (`/SC ONLOGON`)
- Run level: `LIMITED` (runs as the current user, not elevated)
- Action: runs `neuro.exe --config-dir <config-dir> service run-windows-daemon` directly; the internal runner owns the daemon child and its output capture
- Window: Windows currently attaches an empty console window to this interactive scheduled task. Leave it open while the service runs; closing it may stop the runner and daemon. Background launch without that window is tracked in [#10991](https://github.com/dimaneuron/neuro/issues/10991).

Verify in Task Scheduler GUI (`taskschd.msc`) under Task Scheduler Library → Neuro Daemon.

Logs go to `<config-dir>\logs\` as `daemon.stdout.log` and `daemon.stderr.log` (for a default install, `%USERPROFILE%\.neuro\logs\`). Each file retains recent output within an 8 MiB bound. To replace an existing task, including an older `.cmd` wrapper or this direct runner, first run `schtasks /Change /TN "Neuro Daemon" /Disable`, reboot Windows, then run `neuro service install`. Installation refuses to replace a task in any state except Disabled because Task Scheduler's Ready state does not prove that its processes exited; `neuro service stop` alone is insufficient. The installer checks that the task is Disabled but cannot verify that Windows rebooted, so complete that step before reinstalling. The old wrapper file may remain but is no longer used. The runner requires the config root and capture files to belong to the task account and rejects reparse-point paths while restricting their ACLs. Task Scheduler action paths containing literal `%` signs are not supported. `neuro service logs` prints whichever of the two files hold output, and `--follow` shows the others first and then streams `daemon.stdout.log`, or `daemon.stderr.log` when only that file holds output, because `Get-Content -Wait` tracks a single path. To read one directly:

<div class="os-tabs-src">

#### cmd

```cmd
type %USERPROFILE%\.neuro\logs\daemon.stdout.log
```

</div>

### Manual control (Task Scheduler)

The task is driven through `neuro service start|stop|status`, which wrap `schtasks /Run`, `/End`, and `/Query` against the **Neuro Daemon** task. You can also manage it directly:

<div class="os-tabs-src">

#### cmd

```cmd
schtasks /Run /TN "Neuro Daemon"
schtasks /End /TN "Neuro Daemon"
schtasks /Query /TN "Neuro Daemon" /FO LIST
```

</div>

The CLI installs only a per-user ONLOGON task; it does not register a `LocalSystem` Windows Service. For a true system service, wrap the binary with a third-party supervisor (e.g. NSSM) yourself.

## Config path resolution

The service reads config from whichever directory resolved at install time. Precedence (first match wins):

1. `$NEURO_CONFIG_DIR` (config lives directly under `$NEURO_CONFIG_DIR`)
2. `$NEURO_DATA_DIR`
3. `$NEURO_WORKSPACE` (**deprecated**, prefer `NEURO_DATA_DIR`; resolves either `$NEURO_WORKSPACE` or the legacy sibling `.neuro/`)
4. On macOS only, the Homebrew config dir (`$HOMEBREW_PREFIX/var/neuro/`) when installed via Homebrew
5. Default `~/.neuro/` (Linux/macOS) or `%USERPROFILE%\.neuro\` (Windows)

`NEURO_CONFIG_DIR` overrides everything; setting it alongside `NEURO_DATA_DIR` or `NEURO_WORKSPACE` logs a warning and ignores the others.

If your service seems to ignore config changes, check which path the daemon resolved against, `neuro status` reports the active config file, and the runtime logs a resolution-source line at startup:

<div class="os-tabs-src">

#### sh

```sh
neuro status
```

</div>

The output includes the config file path it resolved against.

## Auto-update

The service does **not** auto-update. That's deliberate; you pick when to take new code. Subscribe to the GitHub release feed or the Discord `#releases` channel (see [Contributing → Communication](../contributing/communication.md)).

## See also

- [Linux setup](./linux.md), [macOS setup](./macos.md), [Windows setup](./windows.md)
- [Operations → Logs & observability](../ops/observability.md)
- [Operations → Troubleshooting](../ops/troubleshooting.md)

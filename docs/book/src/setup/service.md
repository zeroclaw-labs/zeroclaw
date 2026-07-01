# Service Management

Rusty ships with first-class service integration for systemd (Linux), launchctl (macOS), and Task Scheduler (Windows). All three are driven by one CLI surface:

<div class="os-tabs-src">

#### sh

```sh
rusty service install     # register the service
rusty service start       # start it
rusty service stop        # stop it
rusty service restart     # stop + start
rusty service status      # running / stopped, last exit code
rusty service uninstall   # remove it
```

</div>

The platform-specific backends are implemented in `crates/rusty-runtime/src/service/`. You don't have to think about them, but knowing what they produce helps when debugging.

## Linux: systemd

`rusty service install` writes a user-scoped unit at `~/.config/systemd/user/rusty.service`.

The unit:

- `Type=simple` with the agent process staying in the foreground
- `ExecStart={cargo-bin}/rusty daemon`
- `Restart=always` with `RestartSec=3`
- `Environment=HOME=%h` and `PassEnvironment=DISPLAY XDG_RUNTIME_DIR` so headless browser tools can create profile/cache dirs and reach the user session
- `WantedBy=default.target`

### Manual control (systemd)

<div class="os-tabs-src">

#### sh

```sh
systemctl --user start rusty
systemctl --user stop rusty
systemctl --user status rusty
systemctl --user enable rusty     # start on login
```

</div>

### Logs

<div class="os-tabs-src">

#### sh

```sh
journalctl --user -u rusty -f        # follow
journalctl --user -u rusty --since "1h ago"
```

</div>

### Starting before user login

The CLI only ever writes a user-scoped unit (`systemctl --user`), which by default starts at login and stops at logout. To keep Rusty running on a headless box without an active session, enable lingering for the service user:

<div class="os-tabs-src">

#### sh

```sh
sudo loginctl enable-linger $USER
systemctl --user enable --now rusty
```

</div>

If you need a true system-scope unit (root-owned, `/etc/systemd/system/`, dedicated service account, or hardware groups via `SupplementaryGroups`), the CLI does not generate one; adapt the system-level template at [`scripts/rusty.service`](https://github.com/dimaneuron/rusty/blob/master/scripts/rusty.service) and install it yourself. On OpenRC hosts, `sudo rusty service install` does provision a dedicated `rusty` user and system paths (see below).

## Linux: OpenRC

Detected automatically when `/run/openrc` exists (Alpine, some Gentoo configs).

<div class="os-tabs-src">

#### sh

```sh
rusty service install   # writes /etc/init.d/rusty
rc-service rusty start
rc-update add rusty default    # start on boot
```

</div>

## macOS: LaunchAgent

`rusty service install` writes `~/Library/LaunchAgents/com.rusty.daemon.plist` and loads it.

<div class="os-tabs-src">

#### sh

```sh
launchctl list | grep rusty
launchctl unload ~/Library/LaunchAgents/com.rusty.daemon.plist
launchctl load ~/Library/LaunchAgents/com.rusty.daemon.plist
```

</div>

Logs go to `<config-dir>/logs/` as `daemon.stdout.log` and `daemon.stderr.log` (for a default install, `~/.rusty/logs/`). Homebrew installs write to `$HOMEBREW_PREFIX/var/rusty/logs/` instead.

### Homebrew-managed

If installed via Homebrew, `brew services` is the preferred interface:

<div class="os-tabs-src">

#### sh

```sh
brew services start rusty
brew services restart rusty
brew services info rusty
```

</div>

Don't mix `rusty service` CLI commands with `brew services`, pick one. Both end up writing a plist; having both around confuses `launchctl`.

## Windows: Task Scheduler

`rusty service install` creates a per-user scheduled task named **Rusty Daemon**:

- Trigger: at logon (`/SC ONLOGON`)
- Run level: `LIMITED` (runs as the current user, not elevated)
- Action: runs the install wrapper `rusty-daemon.cmd`, which launches `rusty daemon`

Verify in Task Scheduler GUI (`taskschd.msc`) under Task Scheduler Library → Rusty Daemon.

Logs go to `<config-dir>\logs\` as `daemon.stdout.log` and `daemon.stderr.log` (for a default install, `%USERPROFILE%\.rusty\logs\`):

<div class="os-tabs-src">

#### cmd

```cmd
type %USERPROFILE%\.rusty\logs\daemon.stdout.log
```

</div>

### Manual control (Task Scheduler)

The task is driven through `rusty service start|stop|status`, which wrap `schtasks /Run`, `/End`, and `/Query` against the **Rusty Daemon** task. You can also manage it directly:

<div class="os-tabs-src">

#### cmd

```cmd
schtasks /Run /TN "Rusty Daemon"
schtasks /End /TN "Rusty Daemon"
schtasks /Query /TN "Rusty Daemon" /FO LIST
```

</div>

The CLI installs only a per-user ONLOGON task; it does not register a `LocalSystem` Windows Service. For a true system service, wrap the binary with a third-party supervisor (e.g. NSSM) yourself.

## Config path resolution

The service reads config from whichever directory resolved at install time. Precedence (first match wins):

1. `$RUSTY_CONFIG_DIR` (config lives directly under `$RUSTY_CONFIG_DIR`)
2. `$RUSTY_DATA_DIR`
3. `$RUSTY_WORKSPACE` (**deprecated**, prefer `RUSTY_DATA_DIR`; resolves either `$RUSTY_WORKSPACE` or the legacy sibling `.rusty/`)
4. On macOS only, the Homebrew config dir (`$HOMEBREW_PREFIX/var/rusty/`) when installed via Homebrew
5. Default `~/.rusty/` (Linux/macOS) or `%USERPROFILE%\.rusty\` (Windows)

`RUSTY_CONFIG_DIR` overrides everything; setting it alongside `RUSTY_DATA_DIR` or `RUSTY_WORKSPACE` logs a warning and ignores the others.

If your service seems to ignore config changes, check which path the daemon resolved against, `rusty status` reports the active config file, and the runtime logs a resolution-source line at startup:

<div class="os-tabs-src">

#### sh

```sh
rusty status
```

</div>

The output includes the config file path it resolved against.

## Auto-update

The service does **not** auto-update. That's deliberate; you pick when to take new code. Subscribe to the GitHub release feed or the Discord `#releases` channel (see [Contributing → Communication](../contributing/communication.md)).

## See also

- [Linux setup](./linux.md), [macOS setup](./macos.md), [Windows setup](./windows.md)
- [Operations → Logs & observability](../ops/observability.md)
- [Operations → Troubleshooting](../ops/troubleshooting.md)

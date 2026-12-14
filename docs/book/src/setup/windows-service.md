# Windows Service (SCM)

`zeroclaw` can run as a real Windows service via the Service Control
Manager (SCM) instead of the user-scoped [scheduled task](./windows.md).
The service runs in Session 0 before any user logs on, survives disconnects,
and is restarted automatically on failure (5 s / 10 s / 30 s).

All verbs are built into the binary; no separate installer:

```
zeroclaw.exe svc-install   [--user NAME] [--config-dir DIR]
zeroclaw.exe svc-start | svc-stop | svc-status | svc-uninstall
```

Service name: `ZeroClaw`. Start type: automatic.

## Install

### As LocalSystem (default)

From an **elevated** prompt:

```bat
zeroclaw.exe svc-install
zeroclaw.exe svc-start
```

Config dir defaults to `%ProgramData%\ZeroClaw`.

### As a specific user

```bat
set ZCLAW_SVC_PASSWORD=<password>
zeroclaw.exe svc-install --user <name>
zeroclaw.exe svc-start
```

The password is never taken from argv (process listings and shell history
leak it); `ZCLAW_SVC_PASSWORD` enables unattended installs and the
installer prompts interactively when it is unset. The buffer is zeroized
after use. Config dir defaults to that user's `%LOCALAPPDATA%\ZeroClaw`
(profile resolved via HKLM ProfileList, so installing for another account
works).

What the installer does:

- Grants the account **Log on as a service** (`SeServiceLogonRight`) via
  LSA policy: `CreateService` does not do this, and without it the SCM
  start fails with error 1069.
- Warns if the executable sits under another user's profile: the service
  account must be able to read its own binary, or start fails with a
  misleading `Access is denied (5)`. Use a shared path such as
  `C:\Users\Public\...` or the account's own profile.
- Does **not** create the config dir. The daemon refuses to run when the
  dir owner is neither its token user nor its token owner (ACL-hardening
  guard), and an elevated installer would stamp it with
  `BUILTIN\Administrators`. The service creates its own dir on first
  start, so ownership is naturally correct.

## Layout

```
<config-dir>\config.toml        configuration (secrets encrypted with .secret_key)
<config-dir>\.secret_key        key material — must travel WITH config.toml if you move dirs
<config-dir>\data\              gateway state, sqlite sessions, gateway-admin.token
<config-dir>\logs\              daemon.stdout.log / daemon.stderr.log (ACL-hardened)
<config-dir>\state\             runtime-trace.jsonl and other runtime state
<config-dir>\zclaw-trace.log    SCM lifecycle breadcrumbs (rotates at 1 MiB)
```

The daemon re-hardens its config/logs ACLs on every start; manual grants
(e.g. giving an operator read access) are wiped on restart.

## Verify

```bat
zeroclaw.exe svc-status
curl http://127.0.0.1:42617/health
```

Headless start failures are invisible in the SCM, so the service writes a
step-by-step breadcrumb trail to `<config-dir>\zclaw-trace.log` (with
`%TEMP%` and `C:\` fallbacks for when the config dir itself is the thing
that failed) and a panic hook to the same place. Check that first, then
`logs\daemon.stderr.log`. While the daemon runs, log files are
share-locked; as the service user copy them with
`robocopy <config-dir>\logs <dst> /b /r:0 /w:1` (backup semantics bypass
the DACL; the zero-retry flags matter or robocopy spins on the locked file).

## Uninstall

```bat
zeroclaw.exe svc-stop
zeroclaw.exe svc-uninstall
```

The service is marked for deletion and disappears when handles close.
Config/data/logs are left behind; remove the config dir manually if wanted.

## Upgrading the binary

The SCM restart policy resurrects the process seconds after a kill, so a
file swap must start with an uninstall:

```bat
zeroclaw.exe svc-uninstall
taskkill /F /IM zeroclaw.exe
copy /y new.exe <path>\zeroclaw.exe
zeroclaw.exe svc-install ... && zeroclaw.exe svc-start
```

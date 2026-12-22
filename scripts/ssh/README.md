# Native task-owned SSH transports (Linux, opt-in)

This binary reuses OpenSSH transports within one logical task. A configured host
alias and its effective SSH configuration identify a transport; different aliases
never share a master. Concurrent commands take separate channels. Unexpected
connection failure is latched until the task ends; there is no reconnect or
unmanaged TCP fallback. Idle retirement permits a new transport after the idle
interval, but never expires an active lease.

Each task admits up to 64 active or pending commands. Additional requests receive
an immediate capacity error without starting their command, including requests
for other hosts. Wait for a command to finish before retrying. Existing commands
continue running; the broker does not queue excess requests for the client timeout.

## Requirements and installation

Requires Linux, OpenSSH 8.7 or later, util-linux `setpriv`, and an operator-owned
SSH agent/configuration. Build the default-off feature explicitly:

```sh
cargo build --locked --release -p zeroclaw-tools --features task-ssh-broker --bin zeroclaw-ssh-task
```

1. Install that native binary in a protected, non-writable executable directory.
2. Set `ZEROCLAW_SSH_TASK_HELPER` to its absolute path in the daemon environment.
3. Put an `ssh` symlink to that same binary first on the service's allowed PATH.
4. Configure `ZEROCLAW_SSH_IDLE_TIMEOUT_SECS` (default 1800, range 1–86400).
5. Restart the daemon and use explicit noninteractive `ssh HOST COMMAND` calls.

The runtime supplies `ZEROCLAW_SSH_TASK` and `ZEROCLAW_SSH_STATE_DIR` only for its
native runtime. Do not set these for agent turns yourself. The broker validates
ownership and 0700 permissions of its root, refuses symlinks/pre-existing sockets,
and checks Linux socket path lengths before binding. Shorten the configured state
root if the computed task/control path exceeds the platform limit.

OpenSSH children receive PATH without the wrapper directory, so `ProxyCommand ssh`
uses ordinary OpenSSH. The managed wrapper refuses git, scp, sftp, interactive SSH,
forwarding and `rsync -e ssh`; use the explicit command interface. Absolute system
SSH bypasses resource management and must not be advertised as the managed path.

Each turn starts its helper, including turns without SSH. A readiness failure
fails that turn. Configuring host task SSH refuses OS-sandboxed shell, coding CLI
and Git launches daemon-wide, including unrelated turns; they never run unwrapped.
Initialization emits the localized warning for an incompatible sandbox. Use
separate isolated runtimes when OS-sandboxed execution is required.

## Trust and credentials

A session-forwarded agent takes precedence; when none is supplied, the broker
inherits the daemon's `SSH_AUTH_SOCK`. Provision that service identity deliberately.
OpenSSH still owns identity selection and known-host verification. Agent forwarding,
identity/trust/multiplexing overrides and unmanaged transport fallback are refused.
Any same-UID process has that user's OS authority and can reach the broker;
logical task ownership is not a same-UID security boundary. Ordinary tool policy,
approvals, network policy and host authorization remain necessary.

Masters use a separate native supervisor/process group with a stdin lifetime
lease. Task EOF, cancellation, setup failure and idle retirement stop the owned
group; abrupt broker death closes the lease even when Rust Drop cannot run.
Post-KILL waits are bounded to three seconds. Reaped group IDs are never signalled.
Cleanup attempts every owned group before reporting failures. A failed cleanup
worker, supervisor wait or state removal makes the helper exit unsuccessfully;
idle retirement errors also end the broker after stopping the remaining masters.
An external SIGKILL of the supervisor itself can strand a proxy; service-level
containment is necessary for that failure mode. Processes deliberately leaving the
owned group are outside this cleanup contract.

OpenSSH stderr is continuously drained into an 8 KiB in-memory tail, cleared on
drop and never persisted or returned verbatim. Only fixed localized categories
(connection, authentication, host-key failure or already-latched failure) reach a
caller. Operator secrets and command fragments cannot be exposed as diagnostics.

## Migration, upgrade and rollback

The native helper replaces the Python runtime helper with one executable. Stop
accepting new turns, drain existing work, stop the daemon, install the feature-built
binary and repoint both the helper setting and PATH symlink to it. Restart, run two
commands to one disposable approved SSH alias, verify transport reuse, then close
the task and verify master/proxy cleanup. Repeat with cancellation and a short idle
interval. Keep host trust and the chosen service agent unchanged. Production
migration acceptance is separate from synthetic regression coverage.

Do not replace a running executable in place: if its old path disappears,
`current_exe` canonicalization fails closed and refuses new SSH children. For
rollback, stop/drain the daemon and restore the previously backed-up binary and
PATH link together, or disable the integration by removing the helper setting and
wrapper and restarting. Do not remove existing credentials or host trust.

## Validation and review boundary

```sh
cargo test --locked -p zeroclaw-tools --features task-ssh-broker --lib task_ssh_broker::tests
cargo test --locked -p zeroclaw-tools --lib task_ssh::tests
cargo check --locked -p zeroclaw-tools --features task-ssh-broker --bin zeroclaw-ssh-task
```

Required opt-in CI executes the native broker tests and binary check. Regressions
cover separate alias/configuration reuse keys, argument boundaries, latched setup
failure, bounded safe diagnostics, root/socket validation, fake sockets, real
TERM-ignoring proxy descendants, abrupt broker death, EOF, idle retirement and
bounded concurrent cleanup. #12518 tracks final parity/migration acceptance.
#11869 and the native replacement #12438 are merged. Their shared sandbox
wrapper and turn ownership live in `zeroclaw-kernel`, beside the existing
registrations.
Following the kernel extraction, #12266 is no longer a runtime-placement
prerequisite. No additional coding-CLI identity injection is introduced.

## Catalog extension (RFC-held)

To enable catalog-backed SSH credentials in the Rust broker:

1. Register an SSH key or OpenBao KV field in **Storage → Secrets** and grant
   the effective hostname, port and SSH login. Install the expected host key
   in the service user's configured known-hosts file.
2. Set `ZEROCLAW_SSH_CREDENTIAL_DIR` to the protected directory containing
   `config.toml` and its encryption key.
3. Invoke `ssh --credential ALIAS HOST COMMAND` through the managed wrapper,
   or set `ZEROCLAW_SSH_DEFAULT_CREDENTIAL` for a default alias. Keep the alias
   unset when rolling back to an agent-only binary.


The Rust broker uses the operator-configured SSH agent and existing OpenSSH
host aliases. It requires Linux, OpenSSH 8.7 or later, and util-linux setpriv. Configure the
native executable using the helper path described above.

The Rust broker reads the existing encrypted catalog with ZeroClaw's own
configuration and secret store. OpenSSH still owns transport and host-key
validation. Scoped credentials require OpenSSH 8.9 or newer. The signer
loads the key with a 20-second lifetime and a destination constraint derived
from the authorized effective user, hostname, port and host-key alias. It
uses the configured known-hosts files and refuses the scoped connection if
those files cannot establish the constraint. Use distinct, pinned host keys
for different servers. The SSH agent binds the constraint to host keys and
the username, while the catalog separately checks the effective port. The
broker terminates the signer before leasing the authenticated transport.

For OpenBao, the broker invokes the operator-managed `bao` CLI with discrete
arguments and a bounded lifetime and output. Its standard error is excluded
from user-facing diagnostics. Keep the CLI on the trusted service PATH and
configure service authentication and TLS through the CLI's normal settings.
Upgrading the CLI alongside OpenBao can accommodate protocol changes without
changing ZeroClaw, as long as the supported CLI commands and output contract
remain stable.

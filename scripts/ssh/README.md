# Task-owned SSH transports (Linux, opt-in)

For Linux operators provisioning SSH for trusted, explicitly opted-in agent
workloads, this adapter reuses an OpenSSH connection for commands addressed to the same
configured alias and identical effective OpenSSH configuration during one logical
turn. Distinct aliases never share a master, even when their resolved endpoint is
the same. Concurrent calls use separate channels over a matching connection.
Streamed steering rounds retain the same owner and cached failures. The task owner
closes its helper pipe on success, error or cancellation; the helper closes all
masters. Masters also receive a Linux parent-death signal if the helper dies.
The helper forces foreground operation for both masters and command clients,
including when a host alias enables SSH backgrounding.

The idle watchdog defaults to 1800 seconds. It expires a connection only when
no command leases are active. A running command is not idle merely because it
does not produce output. After idle expiration a later command may establish a
new transport. An unexpected transport failure is instead cached for that task;
there is no automatic reconnect or unmanaged TCP fallback.

## Dependencies and setup

Requires Linux, OpenSSH 8.7 or later, Python 3.10 or later, and util-linux `setpriv`
with `--pdeathsig`. Other platforms and existing installations are unchanged
when the helper is not configured. This initial implementation is for
noninteractive commands, not interactive logins, port forwarding or SCP.

1. Install `zeroclaw-ssh-task` in an operator-controlled, non-writable directory
   readable/executable by the ZeroClaw service account.
2. Set `ZEROCLAW_SSH_TASK_HELPER` to that executable's absolute path in the
   daemon's environment. Set `ZEROCLAW_SSH_IDLE_TIMEOUT_SECS=1800` or another
   interval between 1 and 86400 seconds there.
3. Provide a service-local PATH directory containing an `ssh` symlink to the
   helper, before the system SSH client. Ensure the shell tool's allowed PATH
   resolves to that directory. Existing host aliases and SSH agent configuration
   remain authoritative.
4. Restart the daemon and use the managed `ssh HOST COMMAND` command in shell
   tools. Absolute calls to `/usr/bin/ssh` bypass the adapter and must not be
   advertised by the operator's SSH skill. This is resource management, not an
   OS-level prohibition on all other SSH processes.

The runtime supplies `ZEROCLAW_SSH_TASK` and `ZEROCLAW_SSH_STATE_DIR` after
constructing the shell environment. Do not set them manually for agent tasks.
The helper uses a user-owned 0700 directory under XDG_RUNTIME_DIR or the private
temporary directory. No private keys are written there; it contains control
sockets and readiness state. Connection stderr is drained continuously into an
8 KiB in-memory tail, not an unbounded file. Connecting one key does not hold the
pool lock while waiting for the network; other keys and task shutdown proceed.

Setting `ZEROCLAW_SSH_TASK_HELPER` makes host task SSH and OS-sandboxed subprocess
execution mutually exclusive throughout that daemon. The shared launch wrapper
refuses shell, coding CLI and Git commands under an OS sandbox, including commands
from unrelated turns without an SSH owner and commands submitted before a broker
starts. Use separate isolated runtimes for those workloads. Disabling the helper
requires removing its environment setting and PATH wrapper and restarting the daemon.

Foreground parallel delegates awaited by the current turn reuse its SSH task
owner. Tokio workers restore the captured task identity before entering their
loop, so they do not silently start another helper with a different agent.
The parent retains the lease and closes it at the task boundary. Detached
background jobs do not inherit this owner and keep their own lifetime.

## Trust and credentials

The Python helper uses the operator-configured SSH agent. Scoped catalog
credentials and vault loading are not supported by this helper. It needs only
the standard library, OpenSSH and the existing process supervision tools.

For localized helper diagnostics, install the optional compiled gettext
catalog for the service locale. Set `LANG` and, when using a custom catalog
directory, `ZEROCLAW_SSH_LOCALE_DIR`. OpenSSH and remote output follow their
respective process locales.

Use the existing SSH agent and configured public identity selection, including
an operator's vault-backed agent if present. The adapter does not read a vault,
copy a private key, change host-key trust, forward the agent or grant remote
permissions. Identity, trust, forwarding and multiplexing overrides are refused.
The operator remains responsible for target authorization and tool approvals.
Agent-only means authentication and identity selection stay with the operator's
OpenSSH configuration. The helper is not a destination allowlist or tenant boundary.

Remote exit codes, stdin and stdout are preserved. A shell pipeline may still
mask its left-hand command's status; capture the SSH status before filtering
output, or explicitly use a compatible shell with pipefail.

## Validation and rollback

Run `python3 scripts/ssh/test_ssh_task.py` and
`cargo test -p zeroclaw-tools --lib task_ssh`. Integration checks should establish
two commands to one test host, verify a single master PID, then close the task's
stdin and verify every master exits. Repeat by killing the helper to check
parent-death cleanup. Use a short configured idle interval to test expiration
without waiting 30 minutes; verify an active command is not expired.

To disable, remove `ZEROCLAW_SSH_TASK_HELPER` and the PATH wrapper, then restart
the service. Do not remove existing SSH trust or credentials.

## Review boundary

This is an initial opt-in implementation for #11867. The helper and resource
owner live outside the transitional runtime crate. The small turn-entry and
shell-environment wiring requires maintainer ownership review, including any
bounded holding-crate exception required before merge. This proposal does not
grant itself such an exception or introduce a second task scheduler.

The shared runtime sandbox boundary refuses subprocess launches while a task SSH broker owns the turn. This covers shell, coding CLI and Git executors: hiding broker variables alone does not isolate a host broker in a shared temporary directory. Unsandboxed commands retain their documented same-UID authority. The refusal is evaluated at each launch against the current task owner.

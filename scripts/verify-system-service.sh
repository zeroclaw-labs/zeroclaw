#!/usr/bin/env bash
#
# Verify the system-scope systemd install path end to end on a Linux host.
#
# This exercises what unit tests cannot: the real `systemctl` manager, the
# dedicated `neuro` account, the on-disk unit at /etc/systemd/system/neuro.service,
# and scope auto-detection by the CLI.
#
# Usage:
#   sudo ./scripts/verify-system-service.sh [path/to/neuro]
#
# Defaults to ./target/debug/neuro. Pass a release or installed binary to test
# that instead. Requires root and systemd. Safe to re-run: it uninstalls first.
#
# Exit code 0 means every check passed.

set -uo pipefail

BIN="${1:-./target/debug/neuro}"
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"

UNIT=/etc/systemd/system/neuro.service
CONFIG_DIR=/etc/neuro
STATE_DIR=/var/lib/neuro
LOG_DIR=/var/log/neuro

# The service account must be able to traverse every parent directory of the
# binary, otherwise systemd fails with 203/EXEC before ExecStart ever runs.
# A binary under /home/<user> is unreachable when that home is 0750, which is
# the default on Debian/Ubuntu. Stage a copy in a world-traversable location so
# the lifecycle checks exercise the daemon rather than the test harness.
STAGED_BIN=/usr/local/bin/neuro-verify-staged
STAGED=0

# Every CLI invocation must point at the system config dir. Without it the CLI
# resolves $HOME/.neuro, which under sudo is /root/.neuro and does not exist.
#
# The CLI derives the unit's ExecStart from its own current_exe(), so the
# lifecycle checks must invoke the staged copy — otherwise the unit would point
# back into the invoking user's home directory and fail with 203/EXEC.
cli() { "$STAGED_BIN" --config-dir "$CONFIG_DIR" "$@"; }

PASS=0
FAIL=0

ok() {
  PASS=$((PASS + 1))
  printf '  \033[32mPASS\033[0m %s\n' "$1"
}

bad() {
  FAIL=$((FAIL + 1))
  printf '  \033[31mFAIL\033[0m %s\n' "$1"
}

check() {
  # check <description> <command...>
  local desc="$1"
  shift
  if "$@" >/dev/null 2>&1; then
    ok "$desc"
  else
    bad "$desc"
  fi
}

section() { printf '\n\033[1m== %s\033[0m\n' "$1"; }

# ── Preconditions ─────────────────────────────────────────────────

section "Preconditions"

if [ "$(uname -s)" != "Linux" ]; then
  echo "This script only runs on Linux (found $(uname -s))." >&2
  exit 2
fi
ok "host is Linux"

if [ "$(id -u)" -ne 0 ]; then
  echo "Must run as root: sudo $0 $*" >&2
  exit 2
fi
ok "running as root"

if [ ! -d /run/systemd/system ]; then
  echo "systemd is not the running init system." >&2
  exit 2
fi
ok "systemd is the running init"

if [ ! -x "$BIN" ]; then
  echo "Binary not found or not executable: $BIN" >&2
  echo "Build it first: cargo build --release" >&2
  exit 2
fi
ok "binary present: $BIN"

# Stage the binary where the service account can actually reach it. The unit's
# ExecStart points at the staged copy, so the lifecycle checks below test the
# daemon rather than the permissions of the invoking user's home directory.
if [ ! -x "$STAGED_BIN" ] || ! cmp -s "$BIN" "$STAGED_BIN"; then
  install -m 0755 "$BIN" "$STAGED_BIN"
  STAGED=1
fi
if [ -x "$STAGED_BIN" ]; then
  ok "binary staged for the service account: $STAGED_BIN"
else
  bad "could not stage binary at $STAGED_BIN"
fi

# ── Clean slate ───────────────────────────────────────────────────

section "Clean slate"

cli service uninstall >/dev/null 2>&1 || true
rm -f "$UNIT"
systemctl daemon-reload >/dev/null 2>&1 || true
if [ ! -f "$UNIT" ]; then
  ok "no pre-existing unit at $UNIT"
else
  bad "stale unit still present at $UNIT"
fi

# ── Install ───────────────────────────────────────────────────────

section "Install (--system)"

if cli service install --system; then
  ok "install --system exited 0"
else
  bad "install --system exited non-zero"
fi

check "unit file written to $UNIT" test -f "$UNIT"
check "config dir created: $CONFIG_DIR" test -d "$CONFIG_DIR"
check "state dir created: $STATE_DIR" test -d "$STATE_DIR"
check "log dir created: $LOG_DIR" test -d "$LOG_DIR"

# ── Unit contents ─────────────────────────────────────────────────

section "Unit contents"

if [ -f "$UNIT" ]; then
  unit_has() { grep -qE "^$1" "$UNIT"; }

  # Every group named in SupplementaryGroups= must exist, or systemd refuses to
  # start the unit with status=216/GROUP.
  unit_groups_exist() {
    local line groups group
    line=$(grep -E '^SupplementaryGroups=' "$UNIT" || true)
    [ -z "$line" ] && return 0
    groups=${line#SupplementaryGroups=}
    for group in $groups; do
      getent group "$group" >/dev/null 2>&1 || return 1
    done
    return 0
  }

  check "runs as User=neuro" unit_has 'User=neuro'
  check "runs as Group=neuro" unit_has 'Group=neuro'
  # SupplementaryGroups naming a group that does not exist makes systemd fail
  # the unit with status=216/GROUP before ExecStart runs, so every group the
  # unit lists must resolve in the group database.
  check "supplementary groups all exist" unit_groups_exist
  check "WorkingDirectory=$STATE_DIR" unit_has "WorkingDirectory=$STATE_DIR"
  check "HOME=$STATE_DIR" unit_has "Environment=HOME=$STATE_DIR"
  check "config-dir passed to daemon" unit_has "ExecStart=.*--config-dir $CONFIG_DIR"
  # ExecStart must point somewhere the service account can traverse. A path
  # under a 0750 home directory yields status=203/EXEC before the daemon runs.
  check "ExecStart points at the staged binary" unit_has "ExecStart=$STAGED_BIN"
  check "NoNewPrivileges hardened" unit_has 'NoNewPrivileges=yes'
  check "WantedBy=multi-user.target" unit_has 'WantedBy=multi-user.target'

  # The whole point of system scope: none of the user-scope workarounds.
  if grep -qE 'DBUS_SESSION_BUS_ADDRESS|XDG_RUNTIME_DIR' "$UNIT"; then
    bad "unit must not reference a session bus"
  else
    ok "no session-bus environment in unit"
  fi
  if grep -qE '^User=root' "$UNIT"; then
    bad "unit must not run as root"
  else
    ok "unit does not run as root"
  fi
else
  bad "cannot inspect unit: file missing"
fi

# ── Service account ───────────────────────────────────────────────

section "Service account"

check "neuro user exists" id -u neuro
check "neuro group exists" getent group neuro
check "unit file is root-owned" test "$(stat -c '%U' "$UNIT")" = root
check "state dir owned by neuro" test "$(stat -c '%U' "$STATE_DIR")" = neuro
check "log dir owned by neuro" test "$(stat -c '%U' "$LOG_DIR")" = neuro

# ── Scope auto-detection ──────────────────────────────────────────

section "Scope auto-detection (no --system flag)"

# Every other subcommand must infer system scope from the unit on disk.
# Capture first, then match: piping into `grep -q` lets grep exit on the first
# hit and close the pipe, which can kill the writer with SIGPIPE and surface as
# a spurious "Aborted" instead of a clean pass.
status_out="$(cli service status 2>&1)"
if printf '%s' "$status_out" | grep -qiE 'system|active|inactive|loaded'; then
  ok "status resolves the system unit without a flag"
else
  bad "status did not resolve the system unit"
  printf '%s\n' "$status_out" | sed 's/^/    /'
fi

# The resolved unit path must be the system unit, not the per-user one.
if printf '%s' "$status_out" | grep -qF "$UNIT"; then
  ok "status reports the system unit path"
else
  bad "status did not report the system unit path ($UNIT)"
fi

if cli service logs -n 5 >/dev/null 2>&1; then
  ok "logs resolves the system unit without a flag"
else
  bad "logs failed to resolve the system unit"
fi

# ── Start / restart / stop ────────────────────────────────────────

section "Lifecycle"

if cli service start >/dev/null 2>&1; then
  ok "start exited 0"
else
  bad "start exited non-zero"
fi

sleep 2
if systemctl is-active --quiet neuro.service; then
  ok "systemctl reports neuro.service active"
else
  bad "systemctl does not report neuro.service active"
  echo "    --- last 30 journal lines ---"
  journalctl -u neuro.service -n 30 --no-pager 2>&1 | sed 's/^/    /'
fi

if cli service restart >/dev/null 2>&1; then
  ok "restart exited 0 (no session bus, no sudo)"
else
  bad "restart exited non-zero"
  echo "    --- restart output ---"
  cli service restart 2>&1 | sed 's/^/    /'
fi

sleep 2
if systemctl is-active --quiet neuro.service; then
  ok "service still active after restart"
else
  bad "service not active after restart"
fi

# ── Boot persistence ──────────────────────────────────────────────

section "Boot persistence"

if systemctl is-enabled --quiet neuro.service; then
  ok "unit is enabled for boot"
else
  bad "unit is not enabled for boot"
fi

# ── Uninstall ─────────────────────────────────────────────────────

section "Uninstall"

if cli service uninstall >/dev/null 2>&1; then
  ok "uninstall exited 0"
else
  bad "uninstall exited non-zero"
fi

if [ ! -f "$UNIT" ]; then
  ok "unit removed from $UNIT"
else
  bad "unit still present at $UNIT"
fi

if systemctl is-active --quiet neuro.service; then
  bad "service still active after uninstall"
else
  ok "service stopped by uninstall"
fi

# systemd caches unit state; without a reload a removed unit still reports as
# "bad" and confuses any subsequent run of this script.
systemctl daemon-reload >/dev/null 2>&1 || true

if [ "$STAGED" -eq 1 ]; then
  rm -f "$STAGED_BIN"
fi

# ── Summary ───────────────────────────────────────────────────────

printf '\n\033[1m== Summary\033[0m\n'
printf '  passed: %d\n  failed: %d\n\n' "$PASS" "$FAIL"

if [ "$FAIL" -eq 0 ]; then
  printf '\033[32mAll checks passed.\033[0m\n'
  exit 0
fi

printf '\033[31m%d check(s) failed.\033[0m\n' "$FAIL"
exit 1

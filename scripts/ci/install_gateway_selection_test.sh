#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/source/web" "$fixture/tools"
for tool in awk basename cat cp du grep mkdir paste sort tr uname; do
  ln -s "$(command -v "$tool")" "$fixture/tools/$tool"
done
cat >"$fixture/source/Cargo.toml" <<'EOF'
[package]
name = "zeroclaw"

[workspace.package]
version = "0.8.7"
rust-version = "1.96.0"
edition = "2024"

[features]
default = ["agent-runtime", "gateway", "schema-export"]
agent-runtime = []
gateway = []
schema-export = []
channel-matrix = []
embedded-web = []
ci-all = ["agent-runtime", "channel-matrix"]
EOF
cat >"$fixture/tools/rustc" <<'EOF'
#!/bin/sh
echo 'rustc 1.96.0'
EOF
cat >"$fixture/binary" <<'EOF'
#!/bin/sh
case "$1" in
  --version) echo 'zeroclaw 0.8.7' ;;
  --help) echo 'daemon   Run the daemon' ;;
  *) exit 1 ;;
esac
EOF
cat >"$fixture/tools/cargo" <<'EOF'
#!/bin/sh
set -eu
case "$*" in
  'run --quiet -p xtask --bin generate -- features --selection all')
    echo 'agent-runtime,channel-matrix,gateway,schema-export' ;;
  'install --path . --locked --force '*)
    mkdir -p "$CARGO_HOME/bin"
    cp "$FIXTURE_BIN" "$CARGO_HOME/bin/zeroclaw"
    printf '%s\n' "$*" >>"$FIXTURE_CALLS" ;;
  'web build')
    printf '%s\n' "$*" >>"$FIXTURE_CALLS" ;;
  *) exit 1 ;;
esac
EOF
cat >"$fixture/tools/npm" <<'EOF'
#!/bin/sh
exit 1
EOF
chmod +x "$fixture/tools/"{rustc,cargo,npm} "$fixture/binary"

assert_install() {
  local label="$1" expected="$2" hint="$3"
  shift 3
  local output="$fixture/$label.output" calls="$fixture/$label.calls"
  (
    cd "$fixture/source"
    env -i HOME="$fixture/$label" SHELL=/bin/sh LC_ALL=C \
      PATH="$fixture/tools" FIXTURE_CALLS="$calls" FIXTURE_BIN="$fixture/binary" \
      /bin/sh "$root/install.sh" --source --apps none --no-modify-path --skip-quickstart "$@" </dev/null
  ) >"$output" 2>&1 || { cat "$output" >&2; return 1; }
  if [[ $(cat "$calls") != "$expected" ]]; then
    cat "$calls" >&2
    echo "FAIL: unexpected Cargo commands for $label" >&2
    return 1
  fi
  if ! grep -Fq "$hint" "$output"; then
    cat "$output" >&2
    echo "FAIL: missing completion hint for $label" >&2
    return 1
  fi
  echo "PASS: $label"
}

install='install --path . --locked --force --no-default-features --features'
without_dashboard='always-on daemon (this build has no dashboard)'
with_dashboard='always-on daemon + web dashboard'
status=0
assert_install full-without-gateway "$install agent-runtime,channel-matrix,schema-export" \
  "$without_dashboard" --preset full --without-gateway || status=1
assert_install explicit-default-without-gateway "$install agent-runtime,embedded-web,schema-export" \
  "$without_dashboard" --minimal --features default,embedded-web --without-gateway || status=1
assert_install full-with-gateway "$install agent-runtime,channel-matrix,gateway,schema-export"$'\nweb build' \
  "$with_dashboard" --preset full --with-gateway || status=1
assert_install explicit-default "$install default"$'\nweb build' \
  "$with_dashboard" --minimal --features default || status=1
assert_install ci-all "$install ci-all" \
  "$without_dashboard" --minimal --features ci-all || status=1
assert_install kernel-only 'install --path . --locked --force --no-default-features' \
  'zeroclaw agent to start chatting.' --minimal || status=1
exit "$status"

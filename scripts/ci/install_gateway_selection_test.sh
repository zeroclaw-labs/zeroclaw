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
EOF
cat >"$fixture/tools/rustc" <<'EOF'
#!/bin/sh
echo 'rustc 1.96.0'
EOF
cat >"$fixture/tools/cargo" <<'EOF'
#!/bin/sh
case "$*" in
  'run --quiet -p xtask --bin generate -- features --selection all')
    echo 'agent-runtime,channel-matrix,gateway,schema-export' ;;
  'install --path . --locked --force'*)
    printf '%s\n' "$*" >>"$FIXTURE_CALLS"
    mkdir -p "$CARGO_HOME/bin"
    cp "$FIXTURE_BINARY" "$CARGO_HOME/bin/zeroclaw" ;;
  'web build')
    printf '%s\n' "$*" >>"$FIXTURE_CALLS" ;;
  *) exit 1 ;;
esac
EOF
cat >"$fixture/tools/npm" <<'EOF'
#!/bin/sh
exit 1
EOF
cat >"$fixture/zeroclaw" <<'EOF'
#!/bin/sh
case "$*" in
  --version) echo 'zeroclaw 0.8.7' ;;
  --help) echo daemon ;;
  quickstart|daemon) printf '%s\n' "$*" >>"$FIXTURE_CALLS" ;;
  *) exit 1 ;;
esac
EOF
chmod +x "$fixture/tools/"{rustc,cargo,npm} "$fixture/zeroclaw"

assert_install() {
  local label="$1" expected="$2"
  shift 2
  local output="$fixture/$label.output" calls="$fixture/$label.calls"
  (
    cd "$fixture/source"
    env -i HOME="$fixture/installation" SHELL=/bin/sh LC_ALL=C \
      PATH="$fixture/tools" FIXTURE_CALLS="$calls" FIXTURE_BINARY="$fixture/zeroclaw" \
      /bin/sh "$root/install.sh" --source --apps none --no-modify-path --skip-quickstart "$@" </dev/null
  ) >"$output" 2>&1 || { cat "$output" >&2; return 1; }
  if [[ $(cat "$calls") != "$expected" ]]; then
    cat "$calls" >&2
    echo "FAIL: unexpected Cargo commands for $label" >&2
    return 1
  fi
  echo "PASS: $label"
}

assert_quickstart() {
  local label="$1" flag="$2" choice="$3" command_expected="$4"
  local output="$fixture/$label.output" calls="$fixture/$label.calls"
  (
    cd "$fixture/source"
    env -i HOME="$fixture/$label" SHELL=/bin/sh LC_ALL=C PATH="$fixture/tools" \
      FIXTURE_CALLS="$calls" FIXTURE_BINARY="$fixture/zeroclaw" FIXTURE_INSTALLER="$root/install.sh" \
      FIXTURE_FLAG="$flag" "$(command -v script)" --quiet --return \
      --command 'exec /bin/sh "$FIXTURE_INSTALLER" --source --apps none --no-modify-path "$FIXTURE_FLAG"' \
      /dev/null <<<"$choice"
  ) >"$output" 2>&1 || { cat "$output" >&2; return 1; }
  if [[ -n "$command_expected" && $(tail -n 1 "$calls") != "$command_expected" ]]; then
    cat "$output" >&2
    echo "FAIL: $label did not call $command_expected" >&2
    return 1
  fi
  if [[ "$flag" == --without-gateway ]]; then
    if ! grep -Fq 'Run the CLI quickstart' "$output" ||
      grep -Fq 'Open gateway in browser' "$output" || ! grep -Fq 'this build has no dashboard' "$output"; then
      cat "$output" >&2
      echo "FAIL: $label advertised a dashboard without the gateway" >&2
      return 1
    fi
    grep -F 'Run the CLI quickstart' "$output"
  elif [[ "$flag" == --with-gateway ]]; then
    if ! grep -Fq 'Open gateway in browser' "$output"; then
      cat "$output" >&2
      echo "FAIL: $label did not offer browser setup" >&2
      return 1
    fi
    grep -F 'Open gateway in browser' "$output"
  elif grep -Eq 'CLI quickstart|Open gateway in browser|zeroclaw daemon' "$output" ||
    [[ $(cat "$calls") != 'install --path . --locked --force --no-default-features' ]]; then
    cat "$output" >&2
    echo "FAIL: $label offered setup or the daemon without the agent runtime" >&2
    return 1
  fi
  echo "PASS: $label${command_expected:+ invoked $command_expected}"
}

install='install --path . --locked --force --no-default-features --features'
status=0
assert_install full-without-gateway "$install agent-runtime,channel-matrix,schema-export" \
  --preset full --without-gateway || status=1
assert_install explicit-default-without-gateway "$install agent-runtime,embedded-web,schema-export" \
  --minimal --features default,embedded-web --without-gateway || status=1
assert_install full-with-gateway "$install agent-runtime,channel-matrix,gateway,schema-export"$'\nweb build' \
  --preset full --with-gateway || status=1
assert_quickstart guided-without-gateway --without-gateway '' quickstart || status=1
assert_quickstart guided-with-gateway --with-gateway 2 daemon || status=1
assert_quickstart guided-minimal --minimal '' '' || status=1
exit "$status"

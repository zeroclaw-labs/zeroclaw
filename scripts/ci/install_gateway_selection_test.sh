#!/usr/bin/env bash
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
fixture=$(mktemp -d)
trap 'rm -rf "$fixture"' EXIT
mkdir -p "$fixture/source/web" "$fixture/tools"
for tool in awk basename cat du grep paste sort tr uname; do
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
  'install --path . --locked --force '*|'web build')
    printf '%s\n' "$*" >>"$FIXTURE_CALLS" ;;
  *) exit 1 ;;
esac
EOF
cat >"$fixture/tools/npm" <<'EOF'
#!/bin/sh
exit 1
EOF
chmod +x "$fixture/tools/"{rustc,cargo,npm}

assert_install() {
  local label="$1" expected="$2"
  shift 2
  local output="$fixture/$label.output" calls="$fixture/$label.calls"
  (
    cd "$fixture/source"
    env -i HOME="$fixture/installation" SHELL=/bin/sh LC_ALL=C \
      PATH="$fixture/tools" FIXTURE_CALLS="$calls" \
      /bin/sh "$root/install.sh" --source --apps none --no-modify-path --skip-quickstart "$@" </dev/null
  ) >"$output" 2>&1 || { cat "$output" >&2; return 1; }
  if [[ $(cat "$calls") != "$expected" ]]; then
    cat "$calls" >&2
    echo "FAIL: unexpected Cargo commands for $label" >&2
    return 1
  fi
  echo "PASS: $label"
}

install='install --path . --locked --force --no-default-features --features'
status=0
assert_install full-without-gateway "$install agent-runtime,channel-matrix,schema-export" \
  --preset full --without-gateway || status=1
assert_install explicit-default-without-gateway "$install agent-runtime,embedded-web,schema-export" \
  --minimal --features default,embedded-web --without-gateway || status=1
assert_install full-with-gateway "$install agent-runtime,channel-matrix,gateway,schema-export"$'\nweb build' \
  --preset full --with-gateway || status=1
exit "$status"

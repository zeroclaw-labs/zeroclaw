#!/usr/bin/env bash
# Tests install.sh cli_package_version and offline installer output.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
INSTALL_SH="$ROOT/install.sh"

if [[ ! -f "$INSTALL_SH" ]]; then
  echo "FAIL: install.sh not found at $INSTALL_SH"
  exit 1
fi

tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT

if ! awk '
  /^cli_package_version\(\) \{/ { in_func = 1 }
  in_func { print }
  in_func && /^}$/ { found = 1; exit }
  END { if (!found) exit 1 }
' "$INSTALL_SH" >"$tmp"; then
  echo "FAIL: could not extract cli_package_version() from install.sh"
  exit 1
fi

bash -n "$tmp"

# shellcheck disable=SC1090
source "$tmp"

pass=0
fail=0
failures=()

assert_version() {
  local input="$1" expected="$2" actual
  actual="$(cli_package_version "$input" || true)"
  if [[ "$actual" == "$expected" ]]; then
    pass=$((pass + 1))
  else
    fail=$((fail + 1))
    failures+=("input='$input' got='$actual' want='$expected'")
  fi
}

assert_version "zeroclaw 0.8.7 (99bd353)" "0.8.7"
assert_version "zeroclaw 0.8.7 (v0.8.7-33-ge6e4b0486)" "0.8.7"
assert_version "zeroclaw 0.8.5" "0.8.5"

if [[ "$fail" -ne 0 ]]; then
  echo "FAIL: cli_package_version ($fail failed, $pass passed)"
  for f in "${failures[@]}"; do
    echo "  - $f"
  done
  exit 1
fi

echo "PASS: cli_package_version ($pass cases)"

# Exercise the production entrypoint with only synthetic binaries and archives.
# Use an empty environment, isolated HOME and TMPDIR, and a tool allowlist
# with stubs for downloads, compilation, and installed binary commands.
fixture=$(mktemp -d)
trap 'rm -f "$tmp"; rm -rf "$fixture"' EXIT
mkdir -p "$fixture/tools" "$fixture/archive" "$fixture/source" "$fixture/temp"
for tool in awk basename cat chmod cp cut dirname du grep gzip head install mkdir mktemp paste rm sed sha256sum sort tar tr; do
  ln -s "$(command -v "$tool")" "$fixture/tools/$tool"
done
ln -s "$(command -v git)" "$fixture/tools/git"
cat >"$fixture/tools/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) echo Linux ;; -m) echo "${FIXTURE_ARCH:-x86_64}" ;; *) exit 1 ;; esac
EOF
cat >"$fixture/tools/ldd" <<'EOF'
#!/bin/sh
echo 'ldd (GNU libc) 2.39'
EOF
cat >"$fixture/tools/rustc" <<'EOF'
#!/bin/sh
[ "$*" = --version ] || exit 1
echo 'rustc 1.95.0'
EOF
cat >"$fixture/archive/zeroclaw" <<'EOF'
#!/bin/sh
case "$*" in
  --version) printf '%s\n' "$FIXTURE_VERSION" ;;
  --help) echo agent ;;
  'service stop'|'service uninstall') printf '%s\n' "$*" >>"$FIXTURE_ROOT/service-calls" ;;
  *) echo "Unexpected fixture binary invocation: $*" >&2; exit 1 ;;
esac
EOF
cat >"$fixture/tools/cargo" <<'EOF'
#!/bin/sh
if [ "$1" = run ]; then
  printf '%s\n' "$*" >>"$FIXTURE_ROOT/cargo-runs"
  echo agent-runtime
  exit 0
fi
[ "$*" = 'install --path . --locked --force --no-default-features' ] || exit 1
mkdir -p "$CARGO_HOME/bin"
cp "$FIXTURE_ROOT/archive/zeroclaw" "$CARGO_HOME/bin/zeroclaw"
EOF
cat >"$fixture/tools/curl" <<'EOF'
#!/bin/sh
[ "$1 $2 $3 $4" = "--retry 2 --connect-timeout 10" ] || exit 1
shift 4
case "$*" in
  '-fsSL https://api.github.com/repos/zeroclaw-labs/zeroclaw/releases/latest')
    [ "${FIXTURE_FALLBACK:-}" != missing-release ] || exit 22
    echo '{"tag_name": "v0.8.7"}' ;;
  '-fsSL https://github.com/zeroclaw-labs/zeroclaw/releases/download/v0.8.7/SHA256SUMS -o '*)
    case "${FIXTURE_FALLBACK:-}" in
      missing-manifest) exit 1 ;;
      missing-target) sed 's/x86_64/aarch64/' "$FIXTURE_ROOT/SHA256SUMS" >"$4" ;;
      *) cp "$FIXTURE_ROOT/SHA256SUMS" "$4" ;;
    esac ;;
  '-fSL --progress-bar https://github.com/zeroclaw-labs/zeroclaw/releases/download/v0.8.7/zeroclaw-x86_64-unknown-linux-gnu.tar.gz -o '*)
    [ "${FIXTURE_FALLBACK:-}" != failed-download ] || exit 1
    cp "$FIXTURE_ROOT/release.tar.gz" "$5" ;;
  *) echo "Unexpected fixture download: $*" >&2; exit 1 ;;
esac
EOF
chmod +x "$fixture/tools/"{uname,ldd,rustc,cargo,curl} "$fixture/archive/zeroclaw"
cat >"$fixture/source/Cargo.toml" <<'EOF'
[package]
name = "zeroclaw"
version = "0.8.7"
rust-version = "1.88.0"
edition = "2024"
[features]
default = []
agent-runtime = []
EOF
tar -czf "$fixture/release.tar.gz" -C "$fixture/archive" zeroclaw
printf '%s  zeroclaw-x86_64-unknown-linux-gnu.tar.gz\n' \
  "$(sha256sum "$fixture/release.tar.gz" | awk '{print $1}')" >"$fixture/SHA256SUMS"

# The website command pipes the script to Bash without arguments.
home="$fixture/home-website"
mkdir -p "$home"
(
  cd "$fixture/source"
  cat "$INSTALL_SH" | env -i HOME="$home" SHELL=/bin/sh LC_ALL=C TMPDIR="$fixture/temp" \
    PATH="$fixture/tools" FIXTURE_ROOT="$fixture" FIXTURE_VERSION='zeroclaw 0.8.7' /bin/bash
) >"$fixture/website.log" 2>&1 || { cat "$fixture/website.log" >&2; exit 1; }
[[ -x "$home/.cargo/bin/zeroclaw" ]]
grep -Fq 'Checksum verified' "$fixture/website.log"
echo "PASS: website pipe installed the verified binary"

if env -i HOME="$home" PATH="$fixture/tools" /bin/sh "$INSTALL_SH" \
  --prebuilt --features channel-wechat --dry-run >"$fixture/conflict.log" 2>&1; then
  echo "FAIL: --prebuilt accepted a source-only feature" >&2
  exit 1
fi
grep -Fq -- '--prebuilt cannot customize' "$fixture/conflict.log"

# Exercise the website pipe as well as explicit --prebuilt. A failed
# download must not install Rust, create a checkout or modify the profile.
assert_download_failure() {
  local failure="$1" expected="$2" arch="${3:-x86_64}" mode prefix output code
  for mode in default prebuilt; do
    prefix="$fixture/$failure-$mode"
    output="$prefix.log"
    code=0
    (
      cd "$fixture/source"
      if [[ "$mode" = default ]]; then
        set -- /bin/bash -s
      else
        set -- /bin/sh -s -- --prebuilt
      fi
      cat "$INSTALL_SH" | env -i HOME="$prefix" SHELL=/bin/sh LC_ALL=C TMPDIR="$fixture/temp" \
        PATH="$fixture/tools" FIXTURE_ROOT="$fixture" FIXTURE_ARCH="$arch" \
        FIXTURE_FALLBACK="$failure" "$@"
    ) >"$output" 2>&1 || code=$?
    if [[ "$code" -eq 0 || -e "$prefix" || -n $(ls -A "$fixture/temp") ]] ||
      ! grep -Fq "$expected" "$output" || ! grep -Fq -- '--source' "$output" ||
      grep -Eq 'source install|Installing Rust|Cloning into|Building ZeroClaw' "$output"; then
      cat "$output" >&2
      echo "FAIL: $failure in $mode mode (exit $code)" >&2
      exit 1
    fi
  done
  echo "PASS: $failure stops both download routes before any source build"
}

assert_download_failure unsupported 'No pre-built binary' riscv64
assert_download_failure missing-release 'Could not resolve latest release'
assert_download_failure missing-manifest 'Could not fetch SHA256SUMS'
assert_download_failure missing-target 'No valid pre-built checksum entry published'
assert_download_failure failed-download 'Download failed'
rm "$fixture/tools/sha256sum"
assert_download_failure missing-tool 'No checksum tool available'
ln -s "$(command -v sha256sum)" "$fixture/tools/sha256sum"

assert_output() {
  if ! grep -F -- "$2" "$1"; then
    cat "$1" >&2
    echo "FAIL: missing installer output: $2" >&2
    exit 1
  fi
}

preview() {
  local prefix="$1" cwd="$2"
  shift 2
  (
    cd "$cwd"
    env -i HOME="$prefix" SHELL=/bin/bash LC_ALL=C TMPDIR="$fixture/temp" \
      PATH="$fixture/tools" FIXTURE_ROOT="$fixture" \
      GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_COUNT=1 \
      GIT_CONFIG_KEY_0="url.file://$fixture/origin.insteadOf" \
      GIT_CONFIG_VALUE_0=https://github.com/zeroclaw-labs/zeroclaw.git \
      /bin/sh "$INSTALL_SH" --dry-run --no-modify-path --skip-quickstart "$@" </dev/null
  )
}

capture_preview() {
  local output="$1" prefix="$2" cwd="$3"
  shift 3
  preview "$prefix" "$cwd" "$@" >"$output" 2>&1
}

# A real local origin exercises clone and fast-forward without a network call.
git init -q -b master "$fixture/origin"
cp "$fixture/source/Cargo.toml" "$fixture/origin/Cargo.toml"
git -C "$fixture/origin" add Cargo.toml
git -C "$fixture/origin" -c user.name=ZeroClawFixture -c user.email=fixture@zeroclaw.invalid commit -qm initial
preview_prefix="$fixture/preview-prefix"
preview_checkout="$preview_prefix/.zeroclaw/src"
git clone -q "$fixture/origin" "$preview_checkout"
initial_head=$(git -C "$preview_checkout" rev-parse HEAD)
git -C "$fixture/origin" -c user.name=ZeroClawFixture -c user.email=fixture@zeroclaw.invalid commit --allow-empty -qm update
mkdir -p "$preview_prefix/.cargo/bin" "$fixture/preview-cwd"
cp "$fixture/archive/zeroclaw" "$preview_prefix/.cargo/bin/zeroclaw"
printf '%s\n' '# >>> zeroclaw >>>' '# fixture PATH block' '# <<< zeroclaw <<<' >"$preview_prefix/.bashrc"
cp "$preview_prefix/.bashrc" "$fixture/expected-profile"

preview "$preview_prefix" "$fixture/preview-cwd" --source
preview "$fixture/fresh-prefix" "$fixture/preview-cwd" --source
preview "$fixture/fresh-prefix" "$fixture/source" --cli-only
preview "$fixture/fresh-prefix" "$fixture/source" --preset full
preview "$preview_prefix" "$fixture/preview-cwd" --uninstall

control_code=0
capture_preview "$fixture/control-invalid.log" "$fixture/control-prefix" "$fixture/source" \
  --source --features bogus || control_code=$?
preset_code=0
capture_preview "$fixture/preset-invalid.log" "$fixture/preset-prefix" "$fixture/source" \
  --source --preset full --features bogus || preset_code=$?
outside_code=0
capture_preview "$fixture/outside-invalid.log" "$fixture/outside-prefix" "$fixture/preview-cwd" \
  --source --features bogus || outside_code=$?

cp -R "$fixture/source" "$fixture/source-apps"
mkdir -p "$fixture/source-apps/apps/zerocode"
printf '%s\n' '[package]' 'name = "zerocode"' >"$fixture/source-apps/apps/zerocode/Cargo.toml"
assert_app_preview() {
  local want="$1" text="$2" cwd="$3" log="$fixture/app-preview.log" code=0
  shift 3
  capture_preview "$log" "$fixture/fresh-prefix" "$cwd" "$@" || code=$?
  if [[ $code -ne $want ]]; then
    cat "$log" >&2
    echo "FAIL: app preview ($*) exited $code, want $want" >&2
    exit 1
  fi
  assert_output "$log" "$text"
}
assert_app_preview 1 "Unknown app 'bogus'" "$fixture/source-apps" --full --apps bogus
assert_app_preview 1 "Unknown app 'bogus'" "$fixture/source-apps" --cli-only --apps bogus
assert_app_preview 0 'Would resolve the full feature preset' "$fixture/source-apps" --full --apps zerocode
assert_app_preview 0 'Would resolve the full feature preset' "$fixture/source-apps" --full --apps none
assert_app_preview 0 'App validation was skipped because the source checkout is unavailable' \
  "$fixture/preview-cwd" --source --apps bogus
echo 'PASS: dry-run checks named apps before it stops, or says it could not'

preview_status=0
if [[ $control_code -ne 1 ]]; then
  cat "$fixture/control-invalid.log" >&2
  echo "FAIL: checkout preview without a preset exited $control_code for an unknown feature" >&2
  preview_status=1
fi
if [[ $preset_code -ne 1 ]]; then
  cat "$fixture/preset-invalid.log" >&2
  echo "FAIL: full-preset preview exited $preset_code for an unknown feature" >&2
  preview_status=1
fi
if [[ $outside_code -ne 0 ]]; then
  cat "$fixture/outside-invalid.log" >&2
  echo 'FAIL: outside-checkout preview failed instead of reporting skipped validation' >&2
  preview_status=1
fi
assert_output "$fixture/control-invalid.log" "Unknown feature 'bogus'"
assert_output "$fixture/preset-invalid.log" "Unknown feature 'bogus'"
assert_output "$fixture/outside-invalid.log" 'Feature validation was skipped because the source checkout is unavailable; user-provided features will be validated during an actual run.'
if [[ $(git -C "$preview_checkout" rev-parse HEAD) != "$initial_head" ]]; then
  echo 'FAIL: source preview updated the existing checkout' >&2
  preview_status=1
fi
if [[ -e "$fixture/fresh-prefix" ]]; then
  echo 'FAIL: source preview created a checkout' >&2
  preview_status=1
fi
if [[ -e "$fixture/control-prefix" || -e "$fixture/preset-prefix" || -e "$fixture/outside-prefix" ]]; then
  echo 'FAIL: feature-validation previews created install locations' >&2
  preview_status=1
fi
if [[ -e "$fixture/cargo-runs" ]]; then
  echo 'FAIL: source preview ran Cargo to resolve presets' >&2
  preview_status=1
fi
if [[ ! -x "$preview_prefix/.cargo/bin/zeroclaw" || -e "$fixture/service-calls" ]] ||
  ! cmp -s "$fixture/expected-profile" "$preview_prefix/.bashrc"; then
  echo 'FAIL: uninstall preview changed the installation or invoked the service' >&2
  preview_status=1
fi
[[ "$preview_status" -eq 0 ]]
echo 'PASS: dry-run preserves existing and fresh install locations and skips Cargo and service calls'

case_count=0
for version_line in 'zeroclaw 0.8.7 (99bd353)' 'zeroclaw 0.8.7 (v0.8.7-33-ge6e4b0486)' 'zeroclaw 0.8.5'; do
  package_version=$(printf '%s\n' "$version_line" | awk '{print $2}')
  old_version_line=${version_line/0.8.7/0.8.4}
  old_version_line=${old_version_line/0.8.5/0.8.3}
  old_package_version=$(printf '%s\n' "$old_version_line" | awk '{print $2}')
  for mode in prebuilt source uninstall; do
    case_count=$((case_count + 1))
    home="$fixture/home-$case_count"
    mkdir -p "$home/.cargo/bin" "$home/old-bin"
    sed 's/FIXTURE_VERSION/FIXTURE_OLD_VERSION/g' "$fixture/archive/zeroclaw" >"$home/old-bin/zeroclaw"
    chmod +x "$home/old-bin/zeroclaw"
    args=("--$mode" --no-modify-path --skip-quickstart)
    if [[ "$mode" == source ]]; then
      args+=(--minimal --apps none)
    elif [[ "$mode" == uninstall ]]; then
      cp "$fixture/archive/zeroclaw" "$home/.cargo/bin/zeroclaw"
    fi
    output="$fixture/output-$case_count"
    echo "Fixture: $mode, LC_ALL=C, non-TTY, input=$version_line, existing=$old_version_line"
    (
      cd "$fixture/source"
      env -i HOME="$home" SHELL=/bin/sh LC_ALL=C TMPDIR="$fixture/temp" \
        PATH="$home/old-bin:$fixture/tools" FIXTURE_ROOT="$fixture" \
        FIXTURE_VERSION="$version_line" FIXTURE_OLD_VERSION="$old_version_line" /bin/sh "$INSTALL_SH" "${args[@]}" </dev/null
    ) >"$output" 2>&1 || { cat "$output" >&2; exit 1; }
    if [[ "$mode" == uninstall ]]; then
      assert_output "$output" "Another zeroclaw found at $home/old-bin/zeroclaw (v$old_package_version)"
      [[ ! -e "$home/.cargo/bin/zeroclaw" ]]
    else
      if [[ "$mode" == prebuilt ]]; then
        assert_output "$output" "Checksum verified"
        if grep -Fq "source install" "$output"; then
          echo "FAIL: prebuilt fixture fell back to source" >&2
          exit 1
        fi
      fi
      assert_output "$output" "Installed: $home/.cargo/bin/zeroclaw (v$package_version,"
      if [[ "$mode" == source ]]; then
        assert_output "$output" "zeroclaw found at $home/old-bin/zeroclaw (v$old_package_version)"
        assert_output "$output" "zeroclaw in your PATH is $home/old-bin/zeroclaw (v$old_package_version)"
        assert_output "$output" "It will shadow the v$package_version binary you just installed"
      else
        assert_output "$output" "zeroclaw at $home/old-bin/zeroclaw will shadow the v$package_version binary installed at $home/.cargo/bin/zeroclaw"
      fi
    fi
    [[ ! -e "$home/.profile" && ! -e "$home/.bashrc" ]]
  done
done
echo "PASS: installer entrypoint ($case_count offline cases; all five version display sites)"

# Verify SHA256SUMS asset matching rejects substring/regex decoy lines and
# still succeeds when decoy lines appear alongside the exact asset entry.
# Run this before the failure cases below, which replace the release archive.
real_digest=$(sha256sum "$fixture/release.tar.gz" | awk '{print $1}')
decoy_digest="0000000000000000000000000000000000000000000000000000000000000000"

# 1. Decoy-only manifest (suffix, prefix, and regex-dot lookalike) must not match.
cat >"$fixture/SHA256SUMS" <<EOF
${decoy_digest}  zeroclaw-x86_64-unknown-linux-gnu.tar.gz.sig
${decoy_digest}  prefix-zeroclaw-x86_64-unknown-linux-gnu.tar.gz
${decoy_digest}  zeroclaw-x86_64-unknown-linux-gnuXtarXgz
EOF
home="$fixture/home-decoy-only"
mkdir -p "$home/.cargo/bin"
output="$fixture/output-decoy-only"
if (
  cd "$fixture/source"
  env -i HOME="$home" SHELL=/bin/sh LC_ALL=C TMPDIR="$fixture/temp" \
    PATH="$fixture/tools" FIXTURE_ROOT="$fixture" \
    FIXTURE_VERSION='zeroclaw 0.8.7 (99bd353)' FIXTURE_OLD_VERSION='zeroclaw 0.8.4 (99bd353)' \
    /bin/sh "$INSTALL_SH" --prebuilt --no-modify-path --skip-quickstart </dev/null
) >"$output" 2>&1; then
  cat "$output" >&2
  echo "FAIL: installer matched a decoy SHA256SUMS entry when the exact asset was absent" >&2
  exit 1
fi
assert_output "$output" "No valid pre-built checksum entry published for x86_64-unknown-linux-gnu"

# 2. Exact entry (with binary '*' prefix and CRLF) alongside decoys must verify cleanly.
printf '%s  zeroclaw-x86_64-unknown-linux-gnu.tar.gz.sig\r\n%s *zeroclaw-x86_64-unknown-linux-gnu.tar.gz\r\n%s  zeroclaw-x86_64-unknown-linux-gnuXtarXgz\r\n' \
  "$decoy_digest" "$real_digest" "$decoy_digest" >"$fixture/SHA256SUMS"
home="$fixture/home-exact-with-decoys"
mkdir -p "$home/.cargo/bin"
output="$fixture/output-exact-with-decoys"
(
  cd "$fixture/source"
  env -i HOME="$home" SHELL=/bin/sh LC_ALL=C TMPDIR="$fixture/temp" \
    PATH="$fixture/tools" FIXTURE_ROOT="$fixture" \
    FIXTURE_VERSION='zeroclaw 0.8.7 (99bd353)' FIXTURE_OLD_VERSION='zeroclaw 0.8.4 (99bd353)' \
    /bin/sh "$INSTALL_SH" --prebuilt --no-modify-path --skip-quickstart </dev/null
) >"$output" 2>&1 || { cat "$output" >&2; exit 1; }
assert_output "$output" "Checksum verified"
echo "PASS: SHA256SUMS exact asset matching (decoy rejection + exact binary-mode match)"

# The checksum lookup runs under whatever awk the host has. The mawk that
# Ubuntu 22.04 and Debian 12 ship as awk has no interval expressions and reads
# a pattern such as /^[0-9a-f]{64}$/ as literal text, so no digest would match
# and every prebuilt install there would fail.
for script in "$INSTALL_SH" "$ROOT/dev/test-termux-release.sh"; do
  if grep -nE '~ */[^/]*\{[0-9]' "$script"; then
    echo "FAIL: $script matches with an awk interval expression, which that mawk cannot read" >&2
    exit 1
  fi
done
echo "PASS: SHA256SUMS lookup avoids awk interval expressions"

assert_prebuilt_failure() {
  local error_case="$1" expected="$2"
  local prefix="$fixture/$error_case" output="$fixture/$error_case.log"
  mkdir -p "$prefix/.cargo"
  case "$error_case" in
    blocked-bin) touch "$prefix/.cargo/bin" ;;
    blocked-dashboard)
      mkdir -p "$prefix/.local/share/zeroclaw/web"
      touch "$prefix/.local/share/zeroclaw/web/dist"
      ;;
  esac
  if (
    cd "$fixture/source"
    env -i HOME="$prefix" SHELL=/bin/sh LC_ALL=C TMPDIR="$fixture/temp" \
      PATH="$fixture/tools" FIXTURE_ROOT="$fixture" FIXTURE_VERSION='zeroclaw 0.8.7' \
      /bin/sh "$INSTALL_SH" --prebuilt --no-modify-path --skip-quickstart </dev/null
  ) >"$output" 2>&1; then
    cat "$output" >&2
    echo "FAIL: $error_case returned success" >&2
    return 1
  fi
  assert_output "$output" "$expected"
  if grep -Eq 'Done\.|source install' "$output"; then
    cat "$output" >&2
    echo "FAIL: $error_case continued after the installer error" >&2
    return 1
  fi
}

mkdir -p "$fixture/archive/web/dist"
echo 'dashboard fixture' >"$fixture/archive/web/dist/index.html"
tar -czf "$fixture/release.tar.gz" -C "$fixture/archive" zeroclaw web
printf '%s  zeroclaw-x86_64-unknown-linux-gnu.tar.gz\n' \
  "$(sha256sum "$fixture/release.tar.gz" | awk '{print $1}')" >"$fixture/SHA256SUMS"
prebuilt_failure_status=0
assert_prebuilt_failure blocked-bin 'Could not create the binary install directory' || prebuilt_failure_status=1
assert_prebuilt_failure blocked-dashboard 'Could not create the dashboard directory' || prebuilt_failure_status=1

# A matching checksum is not a substitute for a readable release archive.
echo 'not a tar archive' >"$fixture/release.tar.gz"
printf '%s  zeroclaw-x86_64-unknown-linux-gnu.tar.gz\n' \
  "$(sha256sum "$fixture/release.tar.gz" | awk '{print $1}')" >"$fixture/SHA256SUMS"
assert_prebuilt_failure invalid-archive 'Could not extract the release archive' || prebuilt_failure_status=1
[[ "$prebuilt_failure_status" -eq 0 ]]
echo 'PASS: prebuilt installer fails on archive extraction and destination errors'

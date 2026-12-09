#!/usr/bin/env bash
# Offline tests for the tag selection in mirror_release_to_dockerhub.sh.
set -euo pipefail

root_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
mirror="${root_dir}/scripts/ci/mirror_release_to_dockerhub.sh"

digest() {
  local hex
  hex="$(printf '%064d' 0)"
  printf 'sha256:%s%s\n' "$1" "${hex:${#1}}"
}

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

# Tags shaped like ghcr.io/zeroclaw-labs/zeroclaw after the v0.9.0 release.
fixture="$(
  cat <<EOF
v0.8.7 $(digest 87a)
v0.8.7-debian $(digest 87b)
dist-v0.8.7 $(digest 87c)
v0.9.0 $(digest 90a)
v0.9.0-debian $(digest 90b)
minimal-v0.9.0 $(digest 90c)
all-features-v0.9.0 $(digest 90d)
dist-v0.9.0 $(digest 90e)
v0.9.0-beta.1051 $(digest 90f)
v0.9.01 $(digest 901)
v0x9x0 $(digest 902)
latest $(digest 90a)
debian $(digest 90b)
minimal $(digest 90c)
all-features $(digest 90d)
dist $(digest 87c)
buildcache $(digest bc)
sha-abcdefabcdef $(digest 90a)
sha256-$(digest 90a | cut -c8-).sig $(digest 51)
EOF
)"

expected_v090="$(
  cat <<EOF
v0.9.0 $(digest 90a)
v0.9.0-debian $(digest 90b)
minimal-v0.9.0 $(digest 90c)
all-features-v0.9.0 $(digest 90d)
dist-v0.9.0 $(digest 90e)
latest $(digest 90a)
debian $(digest 90b)
minimal $(digest 90c)
all-features $(digest 90d)
EOF
)"
actual="$(bash "$mirror" --select v0.9.0 <<<"$fixture")"
[ "$actual" = "$expected_v090" ] || fail "v0.9.0 selection:
--- expected
${expected_v090}
--- actual
${actual}"

# An older release gets its pinned tags back, and its floating tags only where
# GHCR still points them at it (dist here, nothing else).
expected_v087="$(
  cat <<EOF
v0.8.7 $(digest 87a)
v0.8.7-debian $(digest 87b)
dist-v0.8.7 $(digest 87c)
dist $(digest 87c)
EOF
)"
actual="$(bash "$mirror" --select v0.8.7 <<<"$fixture")"
[ "$actual" = "$expected_v087" ] || fail "v0.8.7 selection:
--- expected
${expected_v087}
--- actual
${actual}"

# A release with no tags selects nothing, floating tags included.
actual="$(bash "$mirror" --select v1.0.0 <<<"$fixture")"
[ -z "$actual" ] || fail "v1.0.0 selected tags it does not have: ${actual}"

for bad in master v0.9 v0.9.0-beta.1051 0.9.0 'v0.9.0 --push'; do
  if bash "$mirror" --select "$bad" <<<"$fixture" >/dev/null 2>&1; then
    fail "accepted release '${bad}'"
  fi
  if bash "$mirror" "$bad" >/dev/null 2>&1; then
    fail "accepted release '${bad}' for a copy"
  fi
done

if bash "$mirror" v0.9.0 --pushh >/dev/null 2>&1; then
  fail "accepted an unknown option"
fi

echo "mirror_release_to_dockerhub tests passed"

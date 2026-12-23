#!/usr/bin/env bash
# Offline tests for mirror_release_to_dockerhub.sh: the tag selection, then whole
# runs against stand-ins for the registry and cosign.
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

# Whole runs. The stand-in curl serves each repository's tags from a file, and
# the stand-in cosign records what it was asked to copy.
stubs="$(mktemp -d)"
trap 'rm -rf "$stubs"' EXIT
mkdir "${stubs}/bin" "${stubs}/tags"
cat >"${stubs}/bin/curl" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
while [ $# -gt 1 ]; do
  if [ "$1" = -D ]; then : >"$2"; fi
  shift
done
path="${1#https://ghcr.io/}"
image="${path#v2/zeroclaw-labs/}"
tags="$(dirname "$0")/../tags/${image%%/*}"
case "$path" in
  token*) echo '{"token":"none"}' ;;
  */tags/list*) awk '{ print $1 }' "$tags" | jq -Rn '{tags: [inputs]}' ;;
  */manifests/*)
    awk -v tag="${path##*/}" '$1 == tag { print "docker-content-digest: " $2 }' "$tags"
    ;;
esac
STUB
cat >"${stubs}/bin/cosign" <<'STUB'
#!/usr/bin/env bash
echo "${*: -1}" >>"$(dirname "$0")/../copies"
STUB
chmod +x "${stubs}/bin/curl" "${stubs}/bin/cosign"
copy_release() {
  : >"${stubs}/copies"
  PATH="${stubs}/bin:${PATH}" bash "$mirror" "$1" --push >"${stubs}/output" 2>&1
}

# The relay image has not been published for this release yet.
printf '%s\n' "$fixture" >"${stubs}/tags/zeroclaw"
printf 'v0.8.7 %s\nlatest %s\n' "$(digest 71a)" "$(digest 71a)" >"${stubs}/tags/zeroclaw-zerorelay"
copy_release v0.9.0 || fail "one image without the release stopped the run:
$(cat "${stubs}/output")"
expected_copies="$(awk '{ print "docker.io/zeroclawlabs/zeroclaw:" $1 }' <<<"$expected_v090")"
[ "$(cat "${stubs}/copies")" = "$expected_copies" ] || fail "copies without the relay image:
$(cat "${stubs}/copies")"
grep -q '^::warning .*ghcr.io/zeroclaw-labs/zeroclaw-zerorelay has no tag for v0.9.0$' "${stubs}/output" \
  || fail "a skipped image must leave a warning:
$(cat "${stubs}/output")"

# Both images have this one.
copy_release v0.8.7 || fail "copying v0.8.7 failed:
$(cat "${stubs}/output")"
for copy in zeroclaw:dist zeroclaw-zerorelay:v0.8.7 zeroclaw-zerorelay:latest; do
  grep -qx "docker.io/zeroclawlabs/${copy}" "${stubs}/copies" || fail "v0.8.7 did not copy ${copy}"
done
if grep -q '^::warning' "${stubs}/output"; then
  fail "warned although both images have v0.8.7"
fi

# A release that no image has is a mistake.
if copy_release v1.0.0; then
  fail "a release with no image at all must fail"
fi
[ ! -s "${stubs}/copies" ] || fail "copied something for a release with no image"

echo "mirror_release_to_dockerhub tests passed"

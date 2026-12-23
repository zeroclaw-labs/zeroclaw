#!/usr/bin/env bash
# Copy one release's container images from GHCR to Docker Hub.
#
# The release workflows build and sign every image on GHCR
# (ghcr.io/zeroclaw-labs). This script copies a release's images from there to
# Docker Hub (docker.io/zeroclawlabs) by digest with `cosign copy`, so Docker Hub
# serves the same manifests and the same signatures. It never builds anything.
#
# For release vX.Y.Z it copies, from each image in IMAGES:
#   - the pinned tags: vX.Y.Z, vX.Y.Z-<variant> (vX.Y.Z-debian) and
#     <variant>-vX.Y.Z (dist-vX.Y.Z);
#   - each floating tag (a tag with no digits: latest, debian, dist, ...) whose
#     GHCR digest is one of those pinned digests right now. GHCR's floating tags
#     move only for the newest release, so copying an older release again never
#     moves a Docker Hub floating tag back to it. The digests are read before
#     the first copy, so two --push runs must not overlap: docker-hub-mirror.yml
#     runs them one at a time.
#
# An image with no tag for the release is skipped with a warning: it can be newer
# than an old release, or its own workflow can still be building it. The run fails
# only when no image has one.
#
# Usage:
#   mirror_release_to_dockerhub.sh vX.Y.Z           print the copies it would make
#   mirror_release_to_dockerhub.sh vX.Y.Z --push    make them (after `docker login docker.io`)
#   mirror_release_to_dockerhub.sh --select vX.Y.Z  read "tag digest" lines on stdin and print
#                                                   the ones to copy, in copy order
#
# ZEROCLAW_MIRROR_DEST_REGISTRY replaces docker.io, to try a copy against a local
# registry.
set -euo pipefail

source_registry="ghcr.io"
dest_registry="${ZEROCLAW_MIRROR_DEST_REGISTRY:-docker.io}"
# Each entry: the GHCR repository, then the Docker Hub repository it is copied to.
images=(
  "zeroclaw-labs/zeroclaw zeroclawlabs/zeroclaw"
  "zeroclaw-labs/zeroclaw-zerorelay zeroclawlabs/zeroclaw-zerorelay"
)
manifest_types="application/vnd.oci.image.index.v1+json,application/vnd.docker.distribution.manifest.list.v2+json,application/vnd.oci.image.manifest.v1+json,application/vnd.docker.distribution.manifest.v2+json"
curl_retry=(--retry 5 --retry-delay 3 --retry-all-errors)

usage() {
  cat >&2 <<'USAGE'
usage: mirror_release_to_dockerhub.sh vX.Y.Z [--push]
       mirror_release_to_dockerhub.sh --select vX.Y.Z < tag-digest-lines
USAGE
  exit 2
}

die() {
  echo "error: $*" >&2
  exit 1
}

check_release() {
  local release_pattern='^v[0-9]+\.[0-9]+\.[0-9]+$'
  [[ "$1" =~ $release_pattern ]] || die "release must be a stable tag like v1.2.3, not '$1'"
}

# Reads "tag" or "tag digest" lines on stdin.
#   candidates: prints each tag that could belong to the release (pinned or
#               floating shape), so only those need a digest lookup.
#   select:     prints the "tag digest" lines to copy, pinned tags first, then
#               the floating tags that point at one of the pinned digests.
classify() {
  local mode="$1" release="$2"
  awk -v mode="$mode" -v rel="$release" '
    function is_pinned(t,   rest, head) {
      if (t == rel) return 1
      if (index(t, rel "-") == 1) {
        rest = substr(t, length(rel) + 2)
        return rest ~ /^[a-z][a-z-]*$/
      }
      if (length(t) > length(rel) + 1 && substr(t, length(t) - length(rel)) == "-" rel) {
        head = substr(t, 1, length(t) - length(rel) - 1)
        return head ~ /^[a-z][a-z-]*$/
      }
      return 0
    }
    function is_floating(t) { return t ~ /^[a-z][a-z-]*$/ && t !~ /^sha-/ }
    NF == 0 { next }
    { tag[++n] = $1; digest[n] = $2 }
    END {
      if (mode == "candidates") {
        for (i = 1; i <= n; i++) if (is_pinned(tag[i]) || is_floating(tag[i])) print tag[i]
        exit
      }
      for (i = 1; i <= n; i++) if (is_pinned(tag[i])) { pinned[digest[i]] = 1; print tag[i], digest[i] }
      for (i = 1; i <= n; i++) if (is_floating(tag[i]) && (digest[i] in pinned)) print tag[i], digest[i]
    }
  '
}

# An anonymous pull token; the GHCR packages are public.
pull_token() {
  curl -fsS "${curl_retry[@]}" "https://${source_registry}/token?scope=repository:$1:pull" \
    | jq -er '.token'
}

# Every tag of a repository, following the registry's Link pagination.
list_tags() {
  local repo="$1" token="$2" headers="$3" path body
  path="/v2/${repo}/tags/list?n=1000"
  while [ -n "$path" ]; do
    body="$(curl -fsS "${curl_retry[@]}" -D "$headers" \
      -H "Authorization: Bearer ${token}" "https://${source_registry}${path}")"
    jq -r '.tags // [] | .[]' <<<"$body"
    path="$(tr -d '\r' <"$headers" | sed -n 's/^[Ll]ink: *<\([^>]*\)>.*rel="next".*/\1/p')"
  done
}

manifest_digest() {
  local repo="$1" tag="$2" token="$3" digest digest_pattern='^sha256:[0-9a-f]{64}$'
  digest="$(curl -fsSI "${curl_retry[@]}" \
    -H "Authorization: Bearer ${token}" -H "Accept: ${manifest_types}" \
    "https://${source_registry}/v2/${repo}/manifests/${tag}" \
    | tr -d '\r' | awk 'tolower($1) == "docker-content-digest:" { print $2 }')"
  [[ "$digest" =~ $digest_pattern ]] || die "no digest for ${source_registry}/${repo}:${tag}"
  printf '%s\n' "$digest"
}

mirror_image() {
  local release="$1" push="$2" source="$3" dest="$4" work="$5" token tag digest attempt
  token="$(pull_token "$source")"
  list_tags "$source" "$token" "${work}/headers" >"${work}/tags"
  classify candidates "$release" <"${work}/tags" >"${work}/candidates"
  : >"${work}/digests"
  while read -r tag; do
    digest="$(manifest_digest "$source" "$tag" "$token")"
    printf '%s %s\n' "$tag" "$digest" >>"${work}/digests"
  done <"${work}/candidates"
  classify select "$release" <"${work}/digests" >"${work}/plan"
  if [ ! -s "${work}/plan" ]; then
    echo "::warning title=Image not copied to Docker Hub::${source_registry}/${source} has no tag for ${release}"
    return
  fi

  while read -r tag digest; do
    echo "${source_registry}/${source}@${digest} -> ${dest_registry}/${dest}:${tag}"
    [ "$push" = true ] || continue
    # A registry token request can fail transiently (GHCR has answered one
    # with a redirect loop); a copy is idempotent, so try it again.
    for attempt in 1 2 3; do
      if cosign copy --force "${source_registry}/${source}@${digest}" "${dest_registry}/${dest}:${tag}" </dev/null; then
        break
      fi
      [ "$attempt" -lt 3 ] || die "could not copy ${tag} to ${dest_registry}/${dest} after 3 attempts"
      echo "copy of ${tag} failed; trying again in $((attempt * 15))s" >&2
      sleep $((attempt * 15))
    done
  done <"${work}/plan"
}

main() {
  if [ "${1:-}" = "--select" ]; then
    [ $# -eq 2 ] || usage
    check_release "$2"
    classify select "$2"
    return
  fi

  [ $# -eq 1 ] || [ $# -eq 2 ] || usage
  local release="$1" push=false found=false work pair source dest
  if [ $# -eq 2 ]; then
    [ "$2" = "--push" ] || usage
    push=true
  fi
  check_release "$release"

  work="$(mktemp -d)"
  # shellcheck disable=SC2064 # expand now: work is local to main
  trap "rm -rf '${work}'" EXIT
  for pair in "${images[@]}"; do
    read -r source dest <<<"$pair"
    mirror_image "$release" "$push" "$source" "$dest" "$work"
    if [ -s "${work}/plan" ]; then found=true; fi
  done
  [ "$found" = true ] || die "no image has a tag for ${release}"
}

main "$@"

#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
state_file="$script_dir/docker-ssh-state.json"

state_value() {
  local key="$1"
  [ -f "$state_file" ] || return 0
  node -e 'const fs=require("node:fs");try{const v=JSON.parse(fs.readFileSync(process.argv[2],"utf8"))[process.argv[1]];if(v!==undefined&&v!==null)process.stdout.write(String(v));}catch{}' "$key" "$state_file"
}

resolve_value() {
  local env_name="$1" state_key="$2" fallback="${3:-}" value
  value="${!env_name:-}"
  if [ -z "$value" ]; then
    value="$(state_value "$state_key")"
  fi
  if [ -z "$value" ]; then
    value="$fallback"
  fi
  printf '%s' "$value"
}

base_name="$(resolve_value ORCA_DOCKER_BASE_NAME baseName "zeroclaw-orca-base")"

docker info >/dev/null 2>&1 || {
  echo "Docker CLI or daemon is unavailable on this desktop." >&2
  exit 1
}

build_tag="${base_name}-build-$$"
cleanup_build() {
  local rc=$?
  trap - EXIT
  if [ "$rc" -ne 0 ]; then
    docker image rm -f "$build_tag" >/dev/null 2>&1 || true
  fi
  exit "$rc"
}
trap cleanup_build EXIT

docker build --tag "$build_tag" --file "$script_dir/Dockerfile" "$script_dir" >&2

image_id="$(docker image inspect --format '{{.Id}}' "$build_tag")"
[ -n "$image_id" ] || {
  echo "Docker did not report an image id for the base image." >&2
  exit 1
}

docker tag "$build_tag" "$base_name" >&2
docker image rm "$build_tag" >/dev/null 2>&1 || true

node -e '
  const fs = require("node:fs");
  const statePath = process.argv[1];
  let state = {};
  try { state = JSON.parse(fs.readFileSync(statePath, "utf8")); } catch {}
  state.baseName = process.argv[2];
  state.snapshotId = process.argv[3];
  state.authSourceSnapshotId = "";
  if (!state.repoUrl) state.repoUrl = "https://github.com/zeroclaw-labs/zeroclaw.git";
  if (!state.repoRef) state.repoRef = "master";
  if (!state.projectRoot) state.projectRoot = "/home/agent/workspace/repo";
  fs.writeFileSync(statePath, JSON.stringify(state, null, 2) + "\n");
' "$state_file" "$base_name" "$image_id" >&2

trap - EXIT
cat "$state_file"

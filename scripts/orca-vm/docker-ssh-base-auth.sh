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
source_image="$(resolve_value ORCA_DOCKER_SNAPSHOT_ID snapshotId "")"

[ -n "$source_image" ] || {
  echo "snapshotId is missing from state; run docker-ssh-base-snapshot.sh first." >&2
  exit 1
}

docker image inspect "$source_image" >/dev/null 2>&1 || {
  echo "Base image not found: $source_image. Run docker-ssh-base-snapshot.sh first." >&2
  exit 1
}

[ -t 0 ] && [ -t 1 ] || {
  echo "Run this script in an interactive terminal to complete the Codex device login." >&2
  exit 1
}

auth_image="${base_name}-auth"
auth_container="${base_name}-auth-$$"

cleanup_auth() {
  local rc=$?
  trap - EXIT
  docker rm -f "$auth_container" >/dev/null 2>&1 || true
  exit "$rc"
}
trap cleanup_auth EXIT

docker run -d --name "$auth_container" --entrypoint sleep "$source_image" infinity >&2

echo "Starting interactive Codex device login inside $auth_container..." >&2
docker exec -it --user agent -e HOME=/home/agent "$auth_container" \
  bash -lc 'cd /home/agent && codex login --device-auth' >&2

if ! docker exec --user agent -e HOME=/home/agent "$auth_container" \
  bash -lc 'codex login status' >&2; then
  echo "Codex is not signed in; refusing to snapshot an unauthenticated image." >&2
  exit 1
fi

echo "Starting interactive GitHub CLI login for Git access..." >&2
docker exec -it --user agent -e HOME=/home/agent "$auth_container" \
  bash -lc 'gh auth login --hostname github.com --git-protocol https --web' >&2

if ! docker exec --user agent -e HOME=/home/agent "$auth_container" \
  bash -lc 'gh auth status && gh auth setup-git' >&2; then
  echo "GitHub CLI is not signed in; refusing to snapshot an unauthenticated image." >&2
  exit 1
fi

docker exec "$auth_container" sh -c 'rm -f /etc/ssh/ssh_host_*' >&2
docker stop "$auth_container" >&2
docker commit \
  --change='ENTRYPOINT ["/usr/local/bin/orca-docker-ssh-entrypoint"]' \
  --change='USER root' \
  "$auth_container" "$auth_image" >&2

new_id="$(docker image inspect --format '{{.Id}}' "$auth_image")"
[ -n "$new_id" ] || {
  echo "Failed to read the authenticated image id." >&2
  exit 1
}

entrypoint="$(docker image inspect --format '{{json .Config.Entrypoint}}' "$auth_image")"
case "$entrypoint" in
  *orca-docker-ssh-entrypoint*) ;;
  *)
    echo "Authenticated image has an unexpected entrypoint: $entrypoint" >&2
    exit 1
    ;;
esac

node -e '
  const fs = require("node:fs");
  const statePath = process.argv[1];
  let state = {};
  try { state = JSON.parse(fs.readFileSync(statePath, "utf8")); } catch {}
  state.baseName = process.argv[2];
  state.snapshotId = process.argv[3];
  state.authSourceSnapshotId = process.argv[4];
  fs.writeFileSync(statePath, JSON.stringify(state, null, 2) + "\n");
' "$state_file" "$base_name" "$new_id" "$source_image" >&2

trap - EXIT
cat "$state_file"

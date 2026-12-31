#!/usr/bin/env bash
# Verify the shell-free release image serves an LLM-only webhook turn.
#
# The production image is distroless and has no shell on purpose. This starts
# it against a local stand-in chat provider and checks that
#   1. the image really has no shell (otherwise the rest proves nothing),
#   2. POST /webhook succeeds and returns the provider's reply, and
#   3. the agent does not offer shell-dependent tools it could never run.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
image="${ZEROCLAW_NO_SHELL_SMOKE_IMAGE:?set ZEROCLAW_NO_SHELL_SMOKE_IMAGE to a locally loaded image}"
host_port="${ZEROCLAW_NO_SHELL_SMOKE_HOST_PORT:-42619}"
mock_port="${ZEROCLAW_NO_SHELL_SMOKE_MOCK_PORT:-43871}"
# Name by which the container reaches the stand-in provider on the host.
mock_host="${ZEROCLAW_NO_SHELL_SMOKE_MOCK_HOST:-host.docker.internal}"
reply_text="pong-from-smoke-provider"
container_name="zeroclaw-no-shell-smoke-$$"
work_dir="$(mktemp -d)"
mock_pid=""

cleanup() {
  local status=$?
  trap - EXIT
  docker rm --force "$container_name" >/dev/null 2>&1 || true
  if [[ -n "$mock_pid" ]]; then
    kill "$mock_pid" >/dev/null 2>&1 || true
  fi
  rm -rf "$work_dir"
  exit "$status"
}
trap cleanup EXIT

fail() {
  echo "::error title=Shell-free release image smoke failed::$*" >&2
  if docker inspect "$container_name" >/dev/null 2>&1; then
    echo "--- container logs" >&2
    docker logs "$container_name" >&2 || true
  fi
  exit 1
}

# 1. The image must run, and must not contain a shell.
docker image inspect "$image" >/dev/null 2>&1 || fail "image $image is not loaded"
docker run --rm --entrypoint zeroclaw "$image" --version >/dev/null 2>&1 \
  || fail "the image does not run 'zeroclaw --version'; cannot tell a missing shell from a broken image"
for shell_path in /bin/sh /usr/bin/sh /bin/bash /usr/bin/bash /busybox/sh; do
  if docker run --rm --entrypoint "$shell_path" "$image" -c true >/dev/null 2>&1; then
    fail "the image contains a shell at $shell_path, so this smoke would not exercise the shell-free path"
  fi
done

# 2. Stand-in chat provider that records the requests it receives.
requests_log="$work_dir/requests.jsonl"
python3 "$repo_root/scripts/ci/mock_chat_server.py" "$mock_port" "$requests_log" "$reply_text" &
mock_pid=$!
for _attempt in $(seq 1 30); do
  kill -0 "$mock_pid" 2>/dev/null \
    || fail "the stand-in provider exited before it answered on port $mock_port"
  if curl --fail --silent --max-time 2 "http://127.0.0.1:${mock_port}/api/tags" >/dev/null 2>&1; then
    break
  fi
  sleep 1
done
curl --fail --silent --max-time 2 "http://127.0.0.1:${mock_port}/api/tags" >/dev/null 2>&1 \
  || fail "the stand-in provider did not start on port $mock_port"

# 3. Run the image with the default shell configuration (runtime.shell unset).
config_file="$work_dir/config.toml"
cat > "$config_file" <<CONFIG
schema_version = 4

[providers.models.ollama.default]
model = "smoke"
uri = "http://${mock_host}:${mock_port}"
temperature = 0.0

[agents.default]
enabled = true
model_provider = "ollama.default"
risk_profile = "default"
runtime_profile = "default"

[risk_profiles.default]

[runtime_profiles.default]

[gateway]
port = 42617
host = "0.0.0.0"
allow_public_bind = true
require_pairing = false
CONFIG
chmod 0644 "$config_file"

docker run --detach --name "$container_name" \
  --add-host "host.docker.internal:host-gateway" \
  --publish "127.0.0.1:${host_port}:42617" \
  --volume "$config_file:/zeroclaw-data/.zeroclaw/config.toml:ro" \
  "$image" >/dev/null || fail "could not start the container"

for _attempt in $(seq 1 60); do
  if curl --fail --silent --max-time 2 "http://127.0.0.1:${host_port}/health" >/dev/null 2>&1; then
    break
  fi
  sleep 1
done
curl --fail --silent --max-time 2 "http://127.0.0.1:${host_port}/health" >/dev/null 2>&1 \
  || fail "the gateway did not become reachable on 127.0.0.1:${host_port}"

# 4. An LLM-only turn must succeed.
response_file="$work_dir/response.json"
http_status="$(curl --silent --max-time 60 --output "$response_file" --write-out '%{http_code}' \
  --request POST "http://127.0.0.1:${host_port}/webhook" \
  --header 'Content-Type: application/json' \
  --data '{"message":"ping"}')" || fail "POST /webhook did not complete"
if [[ "$http_status" != "200" ]]; then
  echo "webhook answered HTTP $http_status: $(cat "$response_file")" >&2
  fail "POST /webhook must succeed without a shell"
fi
grep -q "$reply_text" "$response_file" \
  || fail "the webhook response did not carry the provider's reply: $(cat "$response_file")"

# 5. The tools offered to the model must not include shell-dependent ones.
python3 - "$requests_log" <<'PY' || fail "the agent offered shell-dependent tools to the model (see above)"
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    requests = [json.loads(line) for line in handle if line.strip()]
if not requests:
    sys.exit("the stand-in provider received no chat request")
names = [
    (tool.get("function") or {}).get("name") or tool.get("name")
    for request in requests
    for tool in request.get("tools") or []
]
if "file_read" not in names:
    sys.exit(f"positive control failed: no ordinary tools were offered: {names}")
offered = sorted(set(names) & {"shell", "schedule"})
if offered:
    sys.exit(f"tools that need a shell were offered without one: {offered}")
print(f"ok: {len(names)} tools offered, none of them shell-dependent")
PY

echo "shell-free release image smoke passed"

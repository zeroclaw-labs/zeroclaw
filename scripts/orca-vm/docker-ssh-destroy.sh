#!/usr/bin/env bash
set -euo pipefail

payload="$(cat)"

resource_id="$(node -e '
  try {
    const d = JSON.parse(process.argv[1]);
    process.stdout.write(String(d.recipeResult?.userData?.resourceId ?? ""));
  } catch {}
' "$payload")"

if [ -z "$resource_id" ]; then
  instance_id="$(node -e '
    try {
      const d = JSON.parse(process.argv[1]);
      process.stdout.write(String(d.instanceId ?? ""));
    } catch {}
  ' "$payload")"
  recipe_id="$(node -e '
    try {
      const d = JSON.parse(process.argv[1]);
      process.stdout.write(String(d.recipeId ?? ""));
    } catch {}
  ' "$payload")"
  recipe_id="${ORCA_RECIPE_ID:-${recipe_id:-docker-ssh}}"
  if [ -n "$instance_id" ]; then
    resource_id="orca-${recipe_id}-${instance_id}"
    resource_id="${resource_id//[^A-Za-z0-9_.-]/-}"
    resource_id="${resource_id:0:200}"
  fi
fi

[ -n "$resource_id" ] || {
  echo "No resource id in lifecycle payload and no instance id to recover it." >&2
  exit 1
}

if docker container inspect "$resource_id" >/dev/null 2>&1; then
  port="$(docker port "$resource_id" 22/tcp 2>/dev/null | head -n1 | sed -nE 's/.*:([0-9]+)$/\1/p' || true)"
  if [ -n "$port" ]; then
    tmp_dir="$(mktemp -d)"
    if docker cp "$resource_id:/etc/ssh/ssh_host_ed25519_key.pub" "$tmp_dir/host.pub" >/dev/null 2>&1; then
      host_key_pub="$(head -n1 "$tmp_dir/host.pub" 2>/dev/null || true)"
      key_type="$(awk '{print $1}' <<<"$host_key_pub")"
      key_b64="$(awk '{print $2}' <<<"$host_key_pub")"
      known_hosts="${ORCA_KNOWN_HOSTS:-$HOME/.ssh/known_hosts}"
      endpoint="[127.0.0.1]:$port"
      if [ -n "$key_type" ] && [ -n "$key_b64" ] && [ -f "$known_hosts" ]; then
        existing="$(ssh-keygen -F "$endpoint" -f "$known_hosts" 2>/dev/null || true)"
        if printf '%s\n' "$existing" | grep -Fq -- "$key_type $key_b64"; then
          ssh-keygen -R "$endpoint" -f "$known_hosts" >/dev/null 2>&1 || true
        fi
      fi
    fi
    rm -rf "$tmp_dir"
  fi
  docker rm -f "$resource_id" >&2
else
  echo "Container $resource_id is already absent; nothing to destroy." >&2
fi

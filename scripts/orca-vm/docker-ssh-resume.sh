#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
key_path="$script_dir/.ssh/id_ed25519"
[ -f "$key_path" ] || {
  echo "SSH identity is missing: $key_path" >&2
  exit 1
}

payload="$(cat)"
resource_id="$(node -e 'const d=JSON.parse(process.argv[1]); process.stdout.write(d.recipeResult?.userData?.resourceId ?? "")' "$payload")"
[ -n "$resource_id" ] || {
  echo "No resource id in lifecycle payload." >&2
  exit 1
}

docker start "$resource_id" >&2

project_root="$(docker inspect --format '{{index .Config.Labels "orca.projectRoot"}}' "$resource_id")"
[ -n "$project_root" ] || {
  echo "Container is missing its orca.projectRoot label: $resource_id" >&2
  exit 1
}

port=""
for _ in $(seq 1 60); do
  port="$(docker port "$resource_id" 22/tcp 2>/dev/null | head -n1 | sed -nE 's/.*:([0-9]+)$/\1/p')"
  [ -n "$port" ] && break
  sleep 0.5
done
[ -n "$port" ] || {
  echo "No published SSH port was found for $resource_id." >&2
  exit 1
}

known_hosts="${ORCA_KNOWN_HOSTS:-$HOME/.ssh/known_hosts}"
ssh_ok=0
for _ in $(seq 1 60); do
  if ssh -i "$key_path" -p "$port" \
    -o BatchMode=yes \
    -o IdentitiesOnly=yes \
    -o StrictHostKeyChecking=yes \
    -o UserKnownHostsFile="$known_hosts" \
    -o GlobalKnownHostsFile=/dev/null \
    -o UpdateHostKeys=no \
    -o ConnectTimeout=2 \
    agent@127.0.0.1 'true' >/dev/null 2>&1; then
    ssh_ok=1
    break
  fi
  sleep 0.5
done
if [ "$ssh_ok" != 1 ]; then
  echo "SSH did not become ready for $resource_id on 127.0.0.1:$port." >&2
  docker logs "$resource_id" >&2 || true
  exit 1
fi

node -e '
  const [label, host, port, user, keyPath, root, provider, resourceId] = process.argv.slice(1);
  console.log(JSON.stringify({
    schemaVersion: 1,
    connection: {
      type: "ssh",
      projectRoot: root,
      target: {
        label,
        host,
        port: Number(port),
        username: user,
        identityFile: keyPath,
        identitiesOnly: true,
      },
    },
    userData: { provider, resourceId },
  }));
' "$resource_id" "127.0.0.1" "$port" "agent" "$key_path" "$project_root" "docker-ssh" "$resource_id"

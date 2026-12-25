#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../.." && pwd)"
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

snapshot_id="$(resolve_value ORCA_DOCKER_SNAPSHOT_ID snapshotId "")"
[ -n "$snapshot_id" ] || {
  echo "snapshotId is missing; build and authenticate the snapshot images first." >&2
  exit 1
}

docker image inspect "$snapshot_id" >/dev/null 2>&1 || {
  echo "Authenticated snapshot image not found: $snapshot_id. Re-run the base and auth scripts." >&2
  exit 1
}

repo_url="$(resolve_value ORCA_REPO_URL repoUrl "$(git -C "$repo_root" remote get-url origin 2>/dev/null || echo https://github.com/zeroclaw-labs/zeroclaw.git)")"
repo_ref="$(resolve_value ORCA_REPO_REF repoRef "master")"
repo_branch="${ORCA_REPO_BRANCH:-$repo_ref}"
repo_branch="${repo_branch#refs/heads/}"
project_root="$(resolve_value ORCA_DOCKER_PROJECT_ROOT projectRoot "/home/agent/workspace/repo")"

recipe_id="${ORCA_RECIPE_ID:-docker-ssh}"
instance_id="${ORCA_VM_INSTANCE_ID:-$(date +%s)-$$}"
name="orca-${recipe_id}-${instance_id}"
name="${name//[^A-Za-z0-9_.-]/-}"
name="${name:0:200}"

docker info >/dev/null 2>&1 || {
  echo "Docker CLI or daemon is unavailable on this desktop." >&2
  exit 1
}

if docker container inspect "$name" >/dev/null 2>&1; then
  echo "Container already exists: $name" >&2
  exit 1
fi

key_dir="$script_dir/.ssh"
key_path="$key_dir/id_ed25519"
mkdir -p "$key_dir"
chmod 0700 "$key_dir"
if [ ! -f "$key_path" ] || [ ! -f "$key_path.pub" ]; then
  rm -f "$key_path" "$key_path.pub"
  ssh-keygen -q -t ed25519 -N '' -C 'orca-docker-ssh' -f "$key_path" >&2
fi
pubkey="$(cat "$key_path.pub")"

gh_token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
if [ -z "$gh_token" ] && command -v gh >/dev/null 2>&1; then
  gh_token="$(gh auth token 2>/dev/null || true)"
fi

known_hosts="${ORCA_KNOWN_HOSTS:-$HOME/.ssh/known_hosts}"
created=0
known_hosts_written=0
endpoint=""
port=""

cleanup_on_error() {
  local rc=$?
  trap - EXIT
  if [ "$rc" -ne 0 ]; then
    if [ "$created" = 1 ]; then
      docker rm -f "$name" >&2 || true
    fi
    if [ "$known_hosts_written" = 1 ] && [ -n "$endpoint" ] && [ -f "$known_hosts" ]; then
      ssh-keygen -R "$endpoint" -f "$known_hosts" >/dev/null 2>&1 || true
    fi
  fi
  exit "$rc"
}
trap cleanup_on_error EXIT

docker run -d \
  --name "$name" \
  --label "orca.recipe=$recipe_id" \
  --label "orca.instance=$instance_id" \
  --label "orca.projectRoot=$project_root" \
  -p 127.0.0.1::22 \
  -e "ORCA_SSH_PUBLIC_KEY=$pubkey" \
  "$snapshot_id" >&2
created=1

for _ in $(seq 1 60); do
  port="$(docker port "$name" 22/tcp 2>/dev/null | head -n1 | sed -nE 's/.*:([0-9]+)$/\1/p')"
  if [ -n "$port" ] && docker exec "$name" sh -c 'test -s /etc/ssh/ssh_host_ed25519_key.pub' >/dev/null 2>&1; then
    break
  fi
  sleep 0.5
done

[ -n "$port" ] || {
  echo "No published SSH port was found for $name." >&2
  docker logs "$name" >&2 || true
  exit 1
}

host_key_pub="$(docker exec "$name" cat /etc/ssh/ssh_host_ed25519_key.pub 2>/dev/null | head -n1 || true)"
key_type="$(awk '{print $1}' <<<"$host_key_pub")"
key_b64="$(awk '{print $2}' <<<"$host_key_pub")"
[ "$key_type" = "ssh-ed25519" ] && [ -n "$key_b64" ] || {
  echo "Could not read the container SSH host key." >&2
  exit 1
}

mkdir -p "$(dirname "$known_hosts")"
[ -f "$known_hosts" ] || install -m 0600 /dev/null "$known_hosts"
endpoint="[127.0.0.1]:$port"
ssh-keygen -R "$endpoint" -f "$known_hosts" >/dev/null 2>&1 || true
printf '%s %s %s\n' "$endpoint" "$key_type" "$key_b64" >> "$known_hosts"
known_hosts_written=1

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
  echo "SSH did not become ready for $name on 127.0.0.1:$port." >&2
  docker logs "$name" >&2 || true
  exit 1
fi

remote_script="$(cat <<'EOS'
set -euo pipefail
export GIT_TERMINAL_PROMPT=0
askpass=/tmp/orca-git-askpass.sh
cleanup_askpass() { rm -f "$askpass"; }
trap cleanup_askpass EXIT
if [ -n "${GH_TOKEN:-}" ]; then
  printf '%s\n' '#!/usr/bin/env bash' 'case "$1" in *Username*) echo x-access-token ;; *Password*) echo "$GH_TOKEN" ;; esac' > "$askpass"
  chmod 0700 "$askpass"
  export GIT_ASKPASS="$askpass"
fi
: "${REPO_URL:?missing repo URL}"
: "${REPO_REF:?missing repo ref}"
: "${REPO_BRANCH:?missing repo branch}"
: "${REPO_ROOT:?missing project root}"
mkdir -p "$(dirname "$REPO_ROOT")"
if [ ! -d "$REPO_ROOT/.git" ]; then
  git clone "$REPO_URL" "$REPO_ROOT"
fi
cd "$REPO_ROOT"
git remote set-url origin "$REPO_URL"
git fetch origin "$REPO_REF"
git checkout -B "$REPO_BRANCH" FETCH_HEAD
EOS
)"

docker_exec_args=(
  exec --user agent -w /home/agent
  -e HOME=/home/agent
  -e "REPO_URL=$repo_url"
  -e "REPO_REF=$repo_ref"
  -e "REPO_BRANCH=$repo_branch"
  -e "REPO_ROOT=$project_root"
)
if [ -n "$gh_token" ]; then
  GH_TOKEN="$gh_token" docker "${docker_exec_args[@]}" -e GH_TOKEN "$name" \
    bash -lc "$remote_script" >&2
else
  docker "${docker_exec_args[@]}" "$name" bash -lc "$remote_script" >&2
fi

trap - EXIT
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
' "$name" "127.0.0.1" "$port" "agent" "$key_path" "$project_root" "docker-ssh" "$name"

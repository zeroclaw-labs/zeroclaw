#!/usr/bin/env bash
set -euo pipefail

payload="$(cat)"
resource_id="$(node -e 'const d=JSON.parse(process.argv[1]); process.stdout.write(d.recipeResult?.userData?.resourceId ?? "")' "$payload")"
[ -n "$resource_id" ] || {
  echo "No resource id in lifecycle payload." >&2
  exit 1
}

docker stop "$resource_id" >&2

#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
gate="$script_dir/dead_path_rules_gate.sh"
tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

for pin in MINIMATCH_VERSION JS_YAML_VERSION; do
  line="$(grep -m1 "^readonly ${pin}=" "$script_dir/path_labeler_matrix.test.sh")"
  grep -qxF "$line" "$gate" || fail "$pin in the gate must equal path_labeler_matrix.test.sh"
done

export DEAD_PATH_RULES_ALLOWED=$'.github/labeler.yml docs: **/*.mdx\n.github/labeler.yml docs: COPYING'
repo="$tmp_dir/repo"
mkdir -p "$repo/.github" "$repo/docs" "$repo/src" "$repo/crates/a"
touch "$repo/docs/guide.md" "$repo/src/lib.rs" "$repo/crates/a/Cargo.toml"
cat > "$repo/.github/labeler.yml" <<'YAML'
max-files-changed: 100
docs:
  - changed-files:
      - any-glob-to-any-file: ["docs/**", "**/*.mdx", "COPYING"]
core:
  - any:
      - changed-files:
          - any-glob-to-any-file: ["src/*.rs"]
      - head-branch: ["^core"]
YAML
printf '%s\n' '# owners' '* @o' '/src/** @o' 'src/* @o' 'Cargo.toml @o' 'docs/ @o' > "$repo/.github/CODEOWNERS"
git -C "$repo" init -q
git -C "$repo" add -A
output="$(bash "$gate" "$repo")" || fail "live rules must pass"$'\n'"$output"

cat >> "$repo/.github/labeler.yml" <<'YAML'
stale:
  - any:
      - changed-files:
          - any-glob-to-any-file: ["gone/**"]
  - all:
      - changed-files:
          - any-glob-to-any-file: ["COPYING"]
YAML
printf '%s\n' '/gone.rs @o' 'a/Cargo.toml @o' 'missing.toml @o' '/docs/guide.md/ @o' 'crates/* @o' '/src/[l]ib.rs @o' >> "$repo/.github/CODEOWNERS"
touch "$repo/notes.mdx"
git -C "$repo" add -A
set +e
output="$(bash "$gate" "$repo")"
status=$?
set -e
[ "$status" -eq 1 ] || fail "dead rules must exit 1, got $status"
for expected in \
  '.github/labeler.yml stale: gone/** matches no tracked file' \
  '.github/labeler.yml stale: COPYING matches no tracked file' \
  '.github/CODEOWNERS: /gone.rs matches no tracked file' \
  '.github/CODEOWNERS: a/Cargo.toml matches no tracked file' \
  '.github/CODEOWNERS: missing.toml matches no tracked file' \
  '.github/CODEOWNERS: /docs/guide.md/ matches no tracked file' \
  '.github/CODEOWNERS: crates/* matches no tracked file' \
  '.github/CODEOWNERS: /src/[l]ib.rs matches no tracked file' \
  '.github/labeler.yml docs: **/*.mdx is allowlisted as dead but now matches a file'; do
  grep -qF -- "$expected" <<<"$output" || fail "missing: $expected"$'\n'"$output"
done
[ "$(grep -c '::error::' <<<"$output")" -eq 9 ] || fail "expected exactly 9 errors"$'\n'"$output"
echo "dead_path_rules_gate self-test passed."

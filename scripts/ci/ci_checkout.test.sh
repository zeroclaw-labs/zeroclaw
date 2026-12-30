#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/../.."
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.invalid
export GIT_COMMITTER_NAME=Fixture GIT_COMMITTER_EMAIL=fixture@example.invalid

git init -q -b master "$tmp/source"
git -C "$tmp/source" config uploadpack.allowFilter true
mkdir -p "$tmp/source"/{scripts/ci,.github/workflows}
cp scripts/ci/common_ancestor_guard{,.test}.sh "$tmp/source/scripts/ci/"
cp .github/workflows/ci.yml "$tmp/source/.github/workflows/"
git -C "$tmp/source" commit -q --allow-empty -m root
root="$(git -C "$tmp/source" rev-parse HEAD)"
echo old > "$tmp/source/page.md"
git -C "$tmp/source" add .
git -C "$tmp/source" commit -qm base
base="$(git -C "$tmp/source" rev-parse HEAD)"
echo new > "$tmp/source/page.md"
git -C "$tmp/source" commit -qam edit

# Exercise the workflow's Git inputs against a local promisor, then take it offline.
checkout() {
    local job="$1" depth filter cone patterns
    ruby -ryaml -e '
      jobs = YAML.safe_load(File.read(".github/workflows/ci.yml")).fetch("jobs")
      inputs = jobs.fetch(ARGV[0]).fetch("steps").first.fetch("with", {})
      puts inputs.fetch("fetch-depth", 1), inputs["filter"],
           inputs.fetch("sparse-checkout-cone-mode", true), inputs["sparse-checkout"]
    ' "$job" > "$tmp/inputs"
    {
        read -r depth
        read -r filter
        read -r cone
        patterns="$(cat)"
    } < "$tmp/inputs"
    local args=()
    if [[ "$depth" != 0 ]]; then args+=("--depth=$depth"); fi
    if [[ -n "$filter" ]]; then args+=("--filter=$filter"); fi
    git clone -q --no-checkout "${args[@]}" "file://$tmp/source" "$tmp/$job"
    if [[ -n "$patterns" ]]; then
        local mode=--cone
        if [[ "$cone" == false ]]; then mode=--no-cone; fi
        git -C "$tmp/$job" sparse-checkout set "$mode" --stdin <<< "$patterns"
    fi
    git -C "$tmp/$job" checkout -q master
    git -C "$tmp/$job" remote set-url origin "file://$tmp/offline"
}

checkout docs-style
git -C "$tmp/docs-style" diff --unified=0 "$base" HEAD -- page.md > "$tmp/diff"
grep -qx '+new' "$tmp/diff"

checkout history-guard
if [[ -e "$tmp/history-guard/page.md" ]]; then
    echo "History checkout materialized unrelated files" >&2
    exit 1
fi
cd "$tmp/history-guard"
bash scripts/ci/common_ancestor_guard.test.sh
bash scripts/ci/common_ancestor_guard.sh origin/master "$root"

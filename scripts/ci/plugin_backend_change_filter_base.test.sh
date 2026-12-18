#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
helper="$script_dir/plugin_backend_change_filter_base.sh"
tmp="$(mktemp -d)"
trap 'rm -rf -- "$tmp"' EXIT
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.invalid
export GIT_COMMITTER_NAME=Fixture GIT_COMMITTER_EMAIL=fixture@example.invalid
REAL_GIT="$(command -v git)"
export REAL_GIT
export FETCH_LOG="$tmp/fetch.log" SLEEP_LOG="$tmp/sleep.log"
mkdir "$tmp/bin"
git init -q "$tmp/source"
cd "$tmp/source"
mkdir -p crates/zeroclaw-runtime
echo base > crates/zeroclaw-runtime/fixture
git add .
git commit -qm base
base="$(git rev-parse HEAD)"
echo head >> crates/zeroclaw-runtime/fixture
git commit -qam head
head="$(git rev-parse HEAD)"
git checkout -q -b merge "$base"
git merge -q --no-ff -m merge "$head"
head="$(git rev-parse HEAD)"

cat > "$tmp/bin/git" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
if [[ "$1" == fetch ]]; then
    printf '%s\n' "$*" >> "$FETCH_LOG"
    [[ "$*" == "fetch --no-tags --depth=1 origin $BASE" ]] || exit 90
    case "$MODE" in
        offline) exit 91 ;;
        transient) [[ "$(wc -l < "$FETCH_LOG")" -lt 3 ]] && exit 128 ;;
        permanent) exit 128 ;;
        missing) exit 0 ;;
    esac
fi
exec "$REAL_GIT" "$@"
MOCK
cat > "$tmp/bin/timeout" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
[[ "$1 $2" == "--kill-after=5s 60s" ]] || exit 92
shift 2
if [[ "$MODE" == timeout ]]; then
    echo timed-out >> "$FETCH_LOG"
    exit 124
fi
exec "$@"
MOCK
cat > "$tmp/bin/sleep" <<'MOCK'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "$SLEEP_LOG"
MOCK
chmod +x "$tmp/bin/"*
export PATH="$tmp/bin:$PATH" BASE="$base" MODE=offline

fail() { echo "FAIL: $*" >&2; exit 1; }
new_consumer() {
    MODE=offline
    export MODE
    : > "$FETCH_LOG"
    : > "$SLEEP_LOG"
    git init -q "$tmp/$1"
    cd "$tmp/$1"
    git remote add origin "$tmp/source"
}
expect_failure() {
    if bash "$helper" "$1" > "$tmp/output" 2>&1; then
        fail "unexpected success in $MODE"
    fi
}
expect_retries() {
    [[ "$(wc -l < "$FETCH_LOG")" -eq 3 ]] || fail "expected three attempts"
    [[ "$(cat "$SLEEP_LOG")" == $'5\n10' ]] || fail "unexpected backoff"
}

# Real depth-2 checkout: the local base must work even when all fetches fail.
git clone -q --depth=2 "file://$tmp/source" "$tmp/present"
cd "$tmp/present"
bash "$helper" "$base"
[[ ! -s "$FETCH_LOG" ]] || fail "local base performed a fetch"
[[ ! -s "$SLEEP_LOG" ]] || fail "local base slept"
[[ "$(git diff --name-only "$base" "$head" | bash "$script_dir/plugin_backend_change_filter.sh")" == true ]] || fail "local diff changed"
echo "PASS: local checkout needs no network"

new_consumer fetched
MODE=online bash "$helper" "$base"
[[ "$(wc -l < "$FETCH_LOG")" -eq 1 ]] || fail "expected one fetch"
git cat-file -e "$base^{tree}"
echo "PASS: absent base fetched from real origin"

new_consumer transient
MODE=transient bash "$helper" "$base"
expect_retries
git cat-file -e "$base^{commit}"
echo "PASS: transient failures recover on third attempt"

for scenario in permanent timeout; do
    new_consumer "$scenario"
    MODE="$scenario"
    export MODE
    expect_failure "$base"
    expect_retries
    echo "PASS: $scenario failure remains fatal after bounded retries"
done

new_consumer missing
MODE=missing
export MODE
expect_failure "$base"
[[ "$(wc -l < "$FETCH_LOG")" -eq 1 ]] || fail "successful fetch without objects retried"
echo "PASS: fetch success without objects remains fatal"

new_consumer invalid
expect_failure --upload-pack=unexpected
[[ ! -s "$FETCH_LOG" ]] || fail "invalid base attempted network"
echo "PASS: invalid base rejected before network"
echo "plugin backend base fetch tests: pass"

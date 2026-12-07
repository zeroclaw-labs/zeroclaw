#!/usr/bin/env bash

# Fixture tests for comment_hygiene_gate.sh: each planted violation must
# fire, each legal shape must pass.

set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
gate="${script_dir}/comment_hygiene_gate.sh"
scanner="${script_dir}/comment_hygiene_gate.py"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
git init -q .

pass_count=0
fail_count=0

expect_fail() {
    local name="$1" file="$2" label="$3"
    local out status
    set +e
    out="$(bash "$gate" "$file" 2>&1)"
    status=$?
    set -e
    if [ "$status" -eq 0 ]; then
        echo "NOT CAUGHT: ${name}"
        fail_count=$((fail_count + 1))
    elif [ "$status" -ne 1 ]; then
        echo "WRONG STATUS: ${name} (wanted 1, got ${status})"
        fail_count=$((fail_count + 1))
    elif ! grep -qF "$label" <<<"$out"; then
        echo "WRONG DETECTOR: ${name} (wanted '${label}')"
        echo "$out" | grep -E '^FAIL|^FATAL|Traceback|Error' || true
        fail_count=$((fail_count + 1))
    else
        pass_count=$((pass_count + 1))
    fi
    rm -f "$file"
}

expect_pass() {
    local name="$1" file="$2"
    local out
    if ! out="$(bash "$gate" "$file" 2>&1)"; then
        echo "FALSE POSITIVE: ${name}"
        echo "$out" | grep -A2 '^FAIL' || true
        fail_count=$((fail_count + 1))
    else
        pass_count=$((pass_count + 1))
    fi
    rm -f "$file"
}

# ── violations must fire ────────────────────────────────────────────────

printf '// tracking #8519 for the upgrade\n' > a.rs
expect_fail "rust issue ref" a.rs "issue/PR refs"

cat > a.rs <<'RS'
pub fn keep<'a>( // '#8519
    _value: &'a str,
) {}
RS
expect_fail "rust lifetime does not swallow a line comment" a.rs "issue/PR refs"

cat > a.rs <<'RS'
pub fn keep<'a>(
    _value: &'a/*#8519'*/ str,
) {}
RS
expect_fail "rust lifetime does not swallow a block comment" a.rs "issue/PR refs"

printf '# See #1234 for details\n' > a.toml
expect_fail "top-level toml hash comment issue ref" a.toml "issue/PR refs"

printf '#!/bin/sh\n# fixes #999 upstream\n' > a.sh
expect_fail "shell comment tracking phrase" a.sh "tracking/see-issue"

printf 'x = 1  # closes #4321\n' > a.py
expect_fail "python trailing comment" a.py "tracking/see-issue"

printf '// NEW in this PR (req.123):\n' > a.rs
expect_fail "review-process leakage" a.rs "review-process"

printf '// New in this PR: mixed-case process note\n' > a.rs
expect_fail "mixed-case review-process leakage" a.rs "review-process"

printf '// round 2: follow-up process note\n' > a.rs
expect_fail "lowercase review round leakage" a.rs "review-process"

printf '// as of 2026-05 this is fine\n' > a.rs
expect_fail "dated note" a.rs "dated notes"

printf '// stamping is PR C (RFC§4).\n' > a.rs
expect_fail "RFC section artifact" a.rs "RFC/section"

printf '/// re-inflate from diskwithout re-sending megabytes\n' > a.rs
expect_fail "glued-word artifact" a.rs "glued-word"

printf '// deleted the old path (see\nfn f() {}\n' > a.rs
expect_fail "dangling open-paren fragment" a.rs "dangling open-paren"

printf '// the flag was removed — see\nfn f() {}\n' > a.rs
expect_fail "dangling trailing see" a.rs "dangling trailing-reference"

printf '// See\nfn f() {}\n' > a.rs
expect_fail "bare See stub" a.rs "bare See/Ref/Tracking"

printf '//  git -C must not be conflated\n' > a.rs
expect_fail "double-space lowercase stub" a.rs "double-space"

printf '/* tracking #8519 in a block comment */\n' > a.rs
expect_fail "rust block comment issue ref" a.rs "issue/PR refs"

printf '/*\n * tracking #8519 in a multiline block comment\n */\n' > a.rs
expect_fail "rust multiline block comment issue ref" a.rs "issue/PR refs"

printf 'let s = "ok"; // workaround, see #4321 for context\n' > a.rs
expect_fail "issue ref in comment beside a string literal" a.rs "tracking/see-issue"

printf "printf '%s\\n' '<<EOF'\n# tracking #8519 must still be scanned\n" > a.sh
expect_fail "quoted heredoc marker does not suppress later comments" a.sh "issue/PR refs"

printf 'cat <<<"payload"\n# tracking #8519 after a here-string\n' > a.sh
expect_fail "here-string does not start a heredoc" a.sh "issue/PR refs"

printf 'value=$((1 << BITS))\n# tracking #8519 after an arithmetic shift\n' > a.sh
expect_fail "arithmetic shift does not start a heredoc" a.sh "issue/PR refs"

printf '((value = 1 << BITS))\n# tracking #8519 after an arithmetic command\n' > a.sh
expect_fail "arithmetic command shift does not start a heredoc" a.sh "issue/PR refs"

printf 'cat <<END-JSON\n# tracking #8519 is heredoc content\nEND-JSON\n# tracking #8519 after the heredoc\n' > a.sh
expect_fail "hyphenated heredoc delimiter terminates exactly" a.sh "issue/PR refs"

printf "cat <<-EOF\n\tpayload\n\tEOF\n# tracking #8519 after a tab-stripping heredoc\n" > a.sh
expect_fail "tab-stripping heredoc terminates correctly" a.sh "issue/PR refs"

printf 'let text = "first line\nsecond line"; // tracking #8519 after the close\n' > a.rs
expect_fail "rust comment after multiline string close" a.rs "issue/PR refs"

printf "value = ''\n  payload\n''; # tracking #8519 inside Nix interpolation\nin value\n" > a.nix
expect_fail "nix interpolation comment is scanned" a.nix "issue/PR refs"

printf "value = ''\n  \${let\n    # tracking #8519 is a real interpolation comment\n    x = 1;\n  in x}\n'';\n" > a.nix
expect_fail "actual nix interpolation comment is scanned" a.nix "issue/PR refs"

printf 'note = """value"""" # tracking #8519 after a four-quote close\n' > a.toml
expect_fail "toml comment after multiline closing quote run" a.toml "issue/PR refs"

printf '// regression #123456 remains relevant\n' > a.rs
expect_fail "six-digit issue ref" a.rs "issue/PR refs"

printf '// color parser regression #1234 remains relevant\n' > a.rs
expect_fail "color-related prose does not hide an issue ref" a.rs "issue/PR refs"

# ── legal shapes must pass ──────────────────────────────────────────────

printf 'assert!(ok, "regression #6156 must stay fixed");\n' > b.rs
expect_pass "issue ref inside rust string literal" b.rs

cat > b.rs <<'RS'
pub fn characters() {
    let _ = ['/', '\'', '\\', '\n', '\u{1_f600}'];
    let _ = b'\x2f';
    let _ = "#8519 stays inside a string";
}
RS
expect_pass "rust character literals remain distinct from comments" b.rs

printf '// boundary check\nlet m = format!("see #{n}");\n' > b.rs
expect_pass "string literal beside an unrelated comment" b.rs

printf '"""\n# tracking #8519 is example text, not a comment\n"""\n' > b.py
expect_pass "python triple-quoted issue-like text" b.py

printf 'note = """\n# tracking #8519 is multiline TOML text\n"""\n' > b.toml
expect_pass "toml multiline-string issue-like text" b.toml

printf "text = ''\n  # tracking #8519 is a Nix multiline string\n'';\n" > b.nix
expect_pass "nix multiline-string issue-like text" b.nix

printf "cat <<'EOF'\n# tracking #8519 is heredoc content\nEOF\n" > b.sh
expect_pass "shell heredoc issue-like text" b.sh

printf "cat <<EOF\n\tEOF\n# tracking #8519 remains heredoc content\nEOF\n" > b.sh
expect_pass "ordinary heredoc does not strip terminator tabs" b.sh

printf 'cat <<123\n# tracking #8519 is heredoc content\n123\n' > b.sh
expect_pass "numeric heredoc delimiter" b.sh

printf 'cat <<END/JSON\n# tracking #8519 is heredoc content\nEND/JSON\n' > b.sh
expect_pass "punctuated heredoc delimiter" b.sh

printf "cat <<E'OF'\n# tracking #8519 is heredoc content\nEOF\n" > b.sh
expect_pass "compositionally quoted heredoc delimiter" b.sh

printf 'cat <<E\\OF\n# tracking #8519 is heredoc content\nEOF\n' > b.sh
expect_pass "escaped heredoc delimiter" b.sh

printf 'cat <<"E\\OF"\n# tracking #8519 is heredoc content\nE\\OF\n' > b.sh
expect_pass "double-quoted heredoc preserves ordinary backslash" b.sh

printf "text='first line\n# tracking #8519 is multiline shell text\nlast line'\n" > b.sh
expect_pass "shell multiline single-quoted text" b.sh

printf 'text="first line\n# tracking #8519 is multiline shell text\nlast line"\n' > b.sh
expect_pass "shell multiline double-quoted text" b.sh

cat > b.sh <<'SH'
printf '%s\n' \' 'Example ticket #8519'
SH
expect_pass "escaped apostrophe before a single-quoted argument" b.sh

cat > b.sh <<'SH'
printf '%s\n' \" "Example ticket #8519"
SH
expect_pass "escaped quote before a double-quoted argument" b.sh

printf 'let text = "first line\n// tracking #8519 is multiline Rust text\nlast line";\n' > b.rs
expect_pass "rust multiline string issue-like text" b.rs

printf "text = ''\n  literal ''\${name}\n  # tracking #8519 is still Nix string text\n'';\n" > b.nix
expect_pass "nix escaped interpolation stays in indented string" b.nix

printf 'note = """\ntext \\""" is still multiline text\n# tracking #8519 is TOML string text\n"""\n' > b.toml
expect_pass "toml escaped triple quote stays in multiline string" b.toml

printf 'color = "#141413"  # hex color comment\n' > b.toml
expect_pass "hex color in string with trailing comment" b.toml

printf '# background: #141413\n' > b.toml
expect_pass "numeric hex color in comment" b.toml

printf '# color: #123\n# background: #1234\n# color: #123abc\n' > b.toml
expect_pass "short numeric and alphanumeric color tokens in comment" b.toml

printf '#!/usr/bin/env bash\necho ok\n' > b.sh
expect_pass "shebang only" b.sh

printf '// https://example.com/thing#5678 anchor url\n' > b.rs
expect_pass "url fragment in comment" b.rs

printf '// wraps the snowflake as <@1088...> for mentions\n' > b.rs
expect_pass "discord snowflake prose" b.rs

printf '// (Will error on missing files\n//  since /tmp/x does not exist.)\n' > b.rs
expect_pass "intentional double-space continuation under paren" b.rs

printf '/* legitimate block comment describing the shape */\n' > b.rs
expect_pass "clean rust block comment" b.rs

printf '// This module is the sole source of truth for widget ownership.\n// Threat model: untrusted peers cannot mutate it.\n// Rollback plan: restore the previous generated catalog.\n// This is the canonical contract for dispatch ordering.\n' > b.rs
expect_pass "stable contract vocabulary" b.rs

printf '// deleted the old path (see\n#[cfg(test)]\nfn f() {}\n' > a.rs
expect_fail "rust attribute is not a comment continuation" a.rs "dangling open-paren"

# ── dangling trailing function words ────────────────────────────────────

printf '// On Windows the quotes stay unescaped (the core issue in\n#[cfg(windows)]\nfn f() {}\n' > a.rs
expect_fail "trailing preposition inside an open parenthesis" a.rs "dangling trailing function word"

printf '/* Read the */\nfn f() {}\n' > a.rs
expect_fail "trailing article in a block comment" a.rs "dangling trailing function word"

printf '/* Read the\n */\nfn f() {}\n' > a.rs
expect_fail "trailing article before a bare block closer" a.rs "dangling trailing function word"

printf '// written by the caller (if enabled (and allowed) to\nfn f() {}\n' > a.rs
expect_fail "trailing preposition past a closed inner parenthesis" a.rs "dangling trailing function word"

printf '// When enabled (after setup\n// completes), write (the result to\nfn f() {}\n' > a.rs
expect_fail "an earlier closer does not cancel a later opener" a.rs "dangling trailing function word"

printf '/// tool calls without trial-and-error.  See\npub x: u8,\n' > a.rs
expect_fail "trailing See before a field" a.rs "dangling trailing function word"

printf '//! derives the command set from installed skills and\n\nuse std::fmt;\n' > a.rs
expect_fail "trailing conjunction before a blank line" a.rs "dangling trailing function word"

printf '# a board add, transport rename, or\nkey = 1\n' > a.toml
expect_fail "trailing conjunction in a hash comment" a.toml "dangling trailing function word"

printf '// re-parse after repair (orthogonal to\nlet x = 1;\n' > a.rs
expect_fail "trailing to inside an open parenthesis" a.rs "dangling trailing function word"

printf '/// Registry JSON URL to take versions from\npub url: String,\n/// Whether the user is logged in\npub logged_in: bool,\n' > b.rs
expect_pass "unpunctuated doc lines ending in a preposition" b.rs

printf '// wrapped across lines and\n// continues here.\nfn f() {}\n' > b.rs
expect_pass "trailing word continued on the next comment line" b.rs

printf '/// Read the\n// Cached for retries.\nfn f() {}\n' > a.rs
expect_fail "doc line not continued by a plain comment" a.rs "dangling trailing function word"

printf '// falls back through Option::or\nfn f() {}\n' > b.rs
expect_pass "code path ending in a function word" b.rs

printf '// Read the.\nfn f() {}\n' > b.rs
expect_pass "function word followed by terminal punctuation" b.rs

# ── planning and audit labels ───────────────────────────────────────────

printf '//! Durable SOP run-state store (EPIC B), the keystone contract.\n' > a.rs
expect_fail "EPIC planning label" a.rs "planning labels (EPIC"

printf '// Backward-compat: pre-EPIC-A on-disk values deserialize unchanged.\n' > a.rs
expect_fail "hyphenated EPIC planning label" a.rs "planning labels (EPIC"

printf '// ── Todo tracker fields (Task 7) ──\n' > a.rs
expect_fail "Task N planning label" a.rs "planning labels ((Task"

printf '// TODO(PR C): route this steering message into the gate.\n' > a.rs
expect_fail "PR-scoped TODO" a.rs "PR-scoped TODOs"

printf '# Abuse caps (A6). Per-source-IP handshake rate.\n' > a.toml
expect_fail "audit code in a hash comment" a.toml "audit codes ((A"

printf '/// flooding a daemon by guessing ids (A6/A10).\n' > a.rs
expect_fail "audit code pair with a slash" a.rs "audit codes ((A"

printf '/// refused at the handshake (A5, A6).\n' > a.rs
expect_fail "audit code pair with a comma" a.rs "audit codes ((A"

printf '// Emit an ISO timestamp (A6).\n' > a.rs
expect_fail "audit code beside an unrelated ISO" a.rs "audit codes ((A"

printf '// Epic Games launcher path and an epic retry loop.\n' > b.rs
expect_pass "epic as an ordinary word" b.rs

printf '// Task 1 finishes before Task 2 starts.\n// TODO(compat): remove the fallback.\n' > b.rs
expect_pass "ordinary Task and owner TODO prose" b.rs

printf '// Default paper size (A4).\n// Compare spreadsheet cells (A1, A2).\n// Compare (A1, B2) by column.\n// A hex pair (A1B2) and an (A4-ish) label.\n' > b.rs
expect_pass "paper sizes, cells and A-prefixed words" b.rs

printf '// Fixture: "Phase 1/6: Preflight checks..." is real update output.\n' > b.rs
expect_pass "Phase N update-output fixture prose" b.rs

# ── stale repo path citations ───────────────────────────────────────────

mkdir -p crates/zeroclaw-config/src apps/zerocode/src web/src/lib crates/demo/src crates/demo/scripts/ci docs/book/src
printf 'pub fn f() {}\n' > crates/zeroclaw-config/src/providers.rs
printf 'fn main() {}\n' > apps/zerocode/src/main.rs
printf 'export {};\n' > web/src/lib/sops.ts
printf 'echo ok\n' > crates/demo/scripts/ci/run.sh
printf '# Intro\n' > docs/book/src/intro.md
printf '/docs/book/book/\n' > .gitignore
ln -s ../../docs crates/demo/docs-link
git add crates/zeroclaw-config/src/providers.rs apps/zerocode/src/main.rs web/src/lib/sops.ts \
    crates/demo/scripts/ci/run.sh docs/book/src/intro.md .gitignore crates/demo/docs-link

# The three shapes this change fixed in the tree.
printf '// The `ModelProviders` container in `crates/zeroclaw-config/src/model_providers.rs`\n// holds a typed slot per family.\n' > a.rs
expect_fail "deleted file in a backticked path" a.rs "stale repo path citations"

printf '/// TUI exposes. Mirrors `apps/zerocode/build.rs::snake_case`.\nfn f() {}\n' > a.rs
expect_fail "deleted file with a symbol suffix" a.rs "stale repo path citations"

printf '// mirrored verbatim in the web builder test\n// (web/src/lib/sops.condition.test.ts). The two surfaces must agree.\n' > a.rs
expect_fail "deleted file in parentheses" a.rs "stale repo path citations"

printf '// The parser lives in crates/demo/src/gone.rs.\n' > a.rs
expect_fail "deleted file before a full stop" a.rs "stale repo path citations"

printf '# See docs/book/src/missing.md:12 for the layout.\n' > a.toml
expect_fail "deleted path with a line suffix in a hash comment" a.toml "stale repo path citations"

printf '// See [docs/book/src/gone.md][guide].\n' > a.rs
expect_fail "deleted path in a markdown link" a.rs "stale repo path citations"

printf '// See crates/zeroclaw-config/src/providers.rs:237, `apps/zerocode/src/main.rs::main`,\n// the crates/demo/scripts/ directory and web/src/lib/sops.ts.\n' > b.rs
expect_pass "tracked paths with line and symbol suffixes" b.rs

printf '//! See `docs/hardware-peripherals-design.md`; two-segment paths are not checked.\n' > b.rs
expect_pass "two-segment path" b.rs

printf '// Skipped: crates/<crate>/src/lib.rs, crates/*/src/gone.rs, crates/demo/.../x.rs,\n// $ROOT/crates/gone/x.rs, ./.github/workflows/gone.yml, crates/../../outside.rs,\n// crates/demo/./docs-link/book/x.md, crates/demo//docs-link/book/x.md\n// and https://e.com/?f=crates/gone/x.rs\n' > b.rs
expect_pass "placeholders, globs, dot segments, variable, cwd and url paths" b.rs

printf '// The image crate keeps it in src/codecs/gif.rs; MCP tools/call/result; web/CLI/TUI.\n' > b.rs
expect_pass "unchecked roots and slash-separated prose" b.rs

printf '// docs/book/book/index.html is generated; crates/demo/docs-link/book/gone.md is linked.\n' > b.rs
expect_pass "gitignored and symlinked paths" b.rs

printf '// Runs scripts/ci/run.sh from the crate root.\n' > crates/demo/src/b.rs
expect_pass "path relative to an ancestor of the citing file" crates/demo/src/b.rs

# ── TypeScript and TSX comments ─────────────────────────────────────────

cat > a.ts <<'TS'
const x = 1; // tracking #8519
TS
expect_fail "typescript line comment" a.ts "issue/PR refs"

cat > a.ts <<'TS'
/*
 * tracking #8519 in a block comment
 */
export {};
TS
expect_fail "typescript block comment" a.ts "issue/PR refs"

cat > a.tsx <<'TS'
const el = <div>{/* tracking #8519 */}</div>;
TS
expect_fail "jsx comment" a.tsx "issue/PR refs"

cat > a.tsx <<'TS'
const el = <p>Don't</p>;
// tracking #8519 after an apostrophe in JSX text
TS
expect_fail "quote string ends at its line break" a.tsx "issue/PR refs"

cat > a.tsx <<'TS'
const el = <b>bold</b>; // tracking #8519
TS
expect_fail "comment after a jsx closing tag" a.tsx "issue/PR refs"

cat > a.tsx <<'TS'
const el = <Pane alias={alias} />; // tracking #8519
TS
expect_fail "comment after a self-closing tag with an expression prop" a.tsx "issue/PR refs"

cat > a.ts <<'TS'
const r = /\/'/; // tracking #8519
TS
expect_fail "comment after a regex with an escaped slash" a.ts "issue/PR refs"

cat > a.ts <<'TS'
const r = /[/]'/; // tracking #8519
TS
expect_fail "comment after a regex with a slash in a class" a.ts "issue/PR refs"

cat > a.ts <<'TS'
const r = a / b; // tracking #8519
TS
expect_fail "comment after a division" a.ts "issue/PR refs"

cat > a.ts <<'TS'
const s = `${f({ a: 1 } /* tracking #8519 */)}`;
TS
expect_fail "comment inside a template interpolation" a.ts "issue/PR refs"

cat > b.ts <<'TS'
const a = "see // tracking #1234 inside a string";
const b = 'it\'s // tracking #8519';
const d = 'first line \
// tracking #8519 continues the string';
const c = 'x/* tracking #8519 */';
const color = '#000'; // fill: #000
it('keeps the scroll position (issue #6702)', () => {});
TS
expect_pass "typescript strings and color literals" b.ts

cat > b.ts <<'TS'
const t = `${x} // tracking #8519 ${f({ a: 1 })} // closes #4321`;
const u = `${/[//]tracking #1234/.source}`;
TS
expect_pass "typescript template literal text" b.ts

cat > b.ts <<'TS'
// Docs: https://example.com/guide#1234
const u = 'https://github.com/o/r/issues/1234';
const r = /[//]tracking #1234/;
TS
expect_pass "typescript urls and regex literals" b.ts

# A tree scan reports web TypeScript and nothing else: not dependencies, build
# output, generated API files, TypeScript outside web/, or other languages
# under web/.
mkdir -p web/dist web/node_modules/pkg web/src/lib other
for f in web/src/lib/app.ts web/src/lib/app.tsx web/dist/x.ts web/node_modules/pkg/x.ts \
    web/src/lib/api-generated.ts web/src/lib/api-descriptions.ts web/src/lib/api-enums.ts \
    other/x.ts web/tool.py; do
    printf '# tracking #8519\n' > "$f"
    case "$f" in *.ts | *.tsx) printf '// tracking #8519\n' > "$f" ;; esac
done
set +e
out="$(bash "$gate" 2>&1)"
status=$?
set -e
found="$({ grep -oE '^\./[^:]+' <<<"$out" || true; } | sort -u | tr '\n' ' ')"
if [ "$status" -eq 1 ] && [ "$found" = "./web/src/lib/app.ts ./web/src/lib/app.tsx " ]; then
    pass_count=$((pass_count + 1))
else
    echo "WRONG FILES: tree scan (status ${status}, reported: ${found})"
    fail_count=$((fail_count + 1))
fi
rm -rf web other

set +e
scanner_out="$(bash "$gate" '/nonexistent/dir/xyz' 2>&1)"
scanner_status=$?
set -e
if [ "$scanner_status" -eq 0 ]; then
    echo "SCANNER FAILURE NOT PROPAGATED (gate returned success on a bad path)"
    fail_count=$((fail_count + 1))
elif [ "$scanner_status" -ne 2 ]; then
    echo "SCANNER FAILURE USED WRONG STATUS (wanted 2, got ${scanner_status})"
    fail_count=$((fail_count + 1))
elif grep -qF 'FATAL' <<<"$scanner_out"; then
    pass_count=$((pass_count + 1))
else
    echo "SCANNER FAILED WITHOUT FATAL DIAGNOSTIC"
    echo "$scanner_out"
    fail_count=$((fail_count + 1))
fi

printf 'missing.rs\0' > scanner-inputs
set +e
parser_out="$(python3 "$scanner" scanner-inputs 2>&1)"
parser_status=$?
set -e
if [ "$parser_status" -eq 0 ]; then
    echo "PARSER FAILURE NOT PROPAGATED (scanner returned success on a missing source)"
    fail_count=$((fail_count + 1))
elif [ "$parser_status" -ne 2 ]; then
    echo "PARSER FAILURE USED WRONG STATUS (wanted 2, got ${parser_status})"
    fail_count=$((fail_count + 1))
elif grep -qF 'FATAL' <<<"$parser_out"; then
    pass_count=$((pass_count + 1))
else
    echo "PARSER FAILED WITHOUT FATAL DIAGNOSTIC"
    echo "$parser_out"
    fail_count=$((fail_count + 1))
fi
rm -f scanner-inputs

echo
echo "${pass_count} passed, ${fail_count} failed"
[ "$fail_count" -eq 0 ]

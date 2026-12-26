#!/usr/bin/env bash
# Tests for scripts/ci/release_post_text.sh, the release announcement composer.
# No network: the feed lookup is exercised only through explicit links.
set -euo pipefail

root_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
composer="${root_dir}/scripts/ci/release_post_text.sh"
weight_tool="${root_dir}/scripts/ci/x_post_length.py"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

x_weight() {
  printf '%s' "$1" | python3 "$weight_tool" weight
}

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

assert_equal() {
  local name="$1" expected="$2" actual="$3"
  if [ "$expected" != "$actual" ]; then
    echo "FAIL: $name" >&2
    echo "--- expected ---" >&2
    printf '%s\n' "$expected" >&2
    echo "--- actual ---" >&2
    printf '%s\n' "$actual" >&2
    exit 1
  fi
}

# Release notes in the shape the changelog skill writes.
cat > "$work/notes.md" <<'EOF'
# ZeroClaw v9.9.9

ZeroClaw v9.9.9 is a test release spanning **12 commits** from **3 contributors**.

## In brief

Relay + Router, together — a blind relay with native mTLS, and a hosted model router.

Plus multi-chat with image upload, *live thinking*, and hardened [plugin boundaries](https://docs.example/plugins) (#123, #456).

## Highlights

- **Relay arrives:** blind forwarding with `mTLS` enrollment (#10142, GHSA-93f6-34w8-5g98).
- **Chat grows up:** several conversations per agent (#9353).
- **Third thing:** not needed by these tests.

## What's New

- Irrelevant to the announcement.
EOF

# 1. In brief, counts from the preamble, explicit link. Markdown stripped.
expected="$(printf '%s' 'Relay + Router, together — a blind relay with native mTLS, and a hosted model router.

Plus multi-chat with image upload, live thinking, and hardened plugin boundaries.

12 commits. 3 contributors.

https://www.example.com/blog/v999')"
actual="$(bash "$composer" --notes "$work/notes.md" --tag v9.9.9 --link https://www.example.com/blog/v999)"
assert_equal "in brief with counts and link" "$expected" "$actual"

# 2. Discord shape: Highlights bullets follow the In brief text, bold labels
#    kept as text, code and PR/advisory references removed.
actual="$(bash "$composer" --notes "$work/notes.md" --tag v9.9.9 --highlights 2 --limit 3500 --fallback-link https://github.example/release)"
grep -Fxq '• Relay arrives: blind forwarding with mTLS enrollment.' <<<"$actual" || fail "highlight bullet stripped of code and references"
grep -Fxq '• Chat grows up: several conversations per agent.' <<<"$actual" || fail "second highlight bullet"
grep -Fq 'Third thing' <<<"$actual" && fail "--highlights 2 must stop at two bullets"
grep -Fxq 'https://github.example/release' <<<"$actual" || fail "fallback link appended when no explicit link"

# 3. Without In brief, the first two Highlights bullets stand in.
sed '/^## In brief$/,/^## Highlights$/{/^## Highlights$/!d;}' "$work/notes.md" > "$work/no-brief.md"
actual="$(bash "$composer" --notes "$work/no-brief.md" --tag v9.9.9)"
expected="$(printf '%s' 'Relay arrives: blind forwarding with mTLS enrollment.

Chat grows up: several conversations per agent.

12 commits. 3 contributors.')"
assert_equal "highlights fallback" "$expected" "$actual"

# 4. Neither section: exit 2 so the caller can fall back to its own text.
printf '# Nothing here\n\nJust a preamble.\n' > "$work/empty.md"
if bash "$composer" --notes "$work/empty.md" >/dev/null 2>&1; then
  fail "expected a non-zero exit without In brief or Highlights"
fi
status=0
bash "$composer" --notes "$work/empty.md" >/dev/null 2>&1 || status=$?
[ "$status" -eq 2 ] || fail "expected exit 2, got $status"

# 5. Over the limit: cut at a word boundary, ellipsis appended, paragraph
#    breaks preserved, warning on stderr, link still intact.
long_body="$(printf 'first paragraph %s\n\nsecond paragraph %s' \
  "$(printf 'w%.0s ' $(seq 1 30) | sed 's/ $//')" "$(printf 'x%.0s ' $(seq 1 120) | sed 's/ $//')")"
printf '## In brief\n\n%s\n' "$long_body" > "$work/long.md"
actual="$(bash "$composer" --notes "$work/long.md" --link https://www.example.com/p 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "truncation must warn"
body="$(printf '%s' "$actual" | sed '$d' | sed '$d')"   # drop blank line and link
[ "$(x_weight "$actual")" -le 280 ] || fail "truncated X payload is $(x_weight "$actual") weighted characters, over 280"
case "$body" in *…) ;; *) fail "truncated body must end with an ellipsis" ;; esac
grep -Fq 'second paragraph' <<<"$body" || fail "truncation must keep the paragraph break"
prefix="${body%…}"
[ "${long_body:0:${#prefix}}" = "$prefix" ] || fail "truncated text must be a prefix of the original"
case "${long_body:${#prefix}:1}" in ' '|$'\n') ;; *) fail "truncation must end at a word boundary" ;; esac
grep -Fxq 'https://www.example.com/p' <<<"$actual" || fail "link must survive truncation"

# 6. The existing em-dash/crab fixture is 255 code points and 281 weighted
#    characters once the separators and URL are counted. It must not pass as
#    a valid 280-character post.
{
  echo '## In brief'
  echo
  python3 -c "print('—🦀' + 'a' * 253)"
} > "$work/multibyte.md"
fixture_body="$(python3 -c "print('—🦀' + 'a' * 253, end='')")"
fixture_payload="$(printf '%s\n\n%s' "$fixture_body" 'https://www.example.com/p')"
[ "${#fixture_body}" -eq 255 ] || fail "fixture body must stay 255 code points"
[ "$(x_weight "$fixture_payload")" -eq 281 ] || fail "fixture payload must weigh 281, got $(x_weight "$fixture_payload")"
actual="$(bash "$composer" --notes "$work/multibyte.md" --link https://www.example.com/p 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "281-weight fixture must not pass as a valid 280-character post"
[ "$(x_weight "$actual")" -le 280 ] || fail "fitted 281-weight fixture is $(x_weight "$actual"), over 280"
grep -Fxq 'https://www.example.com/p' <<<"$actual" || fail "link must survive the 281-weight fixture"

# 7. No counts in the preamble: computed from git for the tag range,
#    excluding bot authors.
repo="$work/repo"
git init -q "$repo"
# Independent of the machine's signing configuration.
g() { git -C "$repo" -c commit.gpgsign=false -c tag.gpgsign=false -c user.name="$1" -c user.email="$2" "${@:3}"; }
g Alice alice@example.com commit -q --allow-empty -m "one"
g Alice alice@example.com tag v1.0.0
g Alice alice@example.com commit -q --allow-empty -m "two"
g Bob bob@example.com commit -q --allow-empty -m "three"
g "dependabot[bot]" bot@example.com commit -q --allow-empty -m "four"
g Alice alice@example.com tag v1.1.0
printf '## In brief\n\nShort.\n' > "$work/nocounts.md"
actual="$(cd "$repo" && bash "$composer" --notes "$work/nocounts.md" --tag v1.1.0 --prev v1.0.0)"
expected="$(printf 'Short.\n\n3 commits. 2 contributors.')"
assert_equal "git counts excluding bots" "$expected" "$actual"

# A long Highlights section must be drained even when only two bullets are used.
{
  printf '## Highlights\n\n- First.\n- Second.\n'
  awk 'BEGIN { for (i = 0; i < 10000; i++) print "- Extra release note that must not appear in the announcement." }'
} > "$work/many-highlights.md"
actual="$(bash "$composer" --notes "$work/many-highlights.md")"
assert_equal "large highlights fallback" "$(printf 'First.\n\nSecond.')" "$actual"
{
  printf '## In brief\n\nBrief.\n\n'
  cat "$work/many-highlights.md"
} > "$work/brief-many-highlights.md"
actual="$(bash "$composer" --notes "$work/brief-many-highlights.md" --highlights 2)"
assert_equal "large highlights explicit selection" "$(printf 'Brief.\n\n• First.\n• Second.')" "$actual"

# 8. Plain ASCII at the X boundary: 255 ASCII characters plus separators and
#    a URL weigh 280 and must pass unchanged. One more ASCII character is 281
#    and must be shortened while the link stays.
ascii_fit="$(python3 -c "print('a' * 255, end='')")"
printf '## In brief\n\n%s\n' "$ascii_fit" > "$work/ascii-fit.md"
actual="$(bash "$composer" --notes "$work/ascii-fit.md" --link https://www.example.com/p 2>"$work/stderr")"
[ ! -s "$work/stderr" ] || fail "280-weight ASCII payload must not truncate"
assert_equal "ascii boundary payload" "$(printf '%s\n\n%s' "$ascii_fit" 'https://www.example.com/p')" "$actual"
[ "$(x_weight "$actual")" -eq 280 ] || fail "ascii boundary payload must weigh 280"

ascii_over="$(python3 -c "print('a' * 256, end='')")"
printf '## In brief\n\n%s\n' "$ascii_over" > "$work/ascii-over.md"
actual="$(bash "$composer" --notes "$work/ascii-over.md" --link https://www.example.com/p 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "281-weight ASCII payload must truncate"
[ "$(x_weight "$actual")" -le 280 ] || fail "fitted ASCII payload is $(x_weight "$actual"), over 280"
grep -Fxq 'https://www.example.com/p' <<<"$actual" || fail "ASCII truncation must keep the link"

# 9. CJK weighs 2 per character. 127 ideographs plus one ASCII character,
#    separators, and a URL weigh 280; one extra ideograph must not pass.
cjk_fit="$(python3 -c "print('漢' * 127 + 'a', end='')")"
printf '## In brief\n\n%s\n' "$cjk_fit" > "$work/cjk-fit.md"
actual="$(bash "$composer" --notes "$work/cjk-fit.md" --link https://www.example.com/p 2>"$work/stderr")"
[ ! -s "$work/stderr" ] || fail "280-weight CJK payload must not truncate"
[ "$(x_weight "$actual")" -eq 280 ] || fail "CJK boundary payload must weigh 280, got $(x_weight "$actual")"

cjk_over="$(python3 -c "print('漢' * 128, end='')")"
printf '## In brief\n\n%s\n' "$cjk_over" > "$work/cjk-over.md"
actual="$(bash "$composer" --notes "$work/cjk-over.md" --link https://www.example.com/p 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "over-limit CJK payload must truncate"
[ "$(x_weight "$actual")" -le 280 ] || fail "fitted CJK payload is $(x_weight "$actual"), over 280"
grep -Fxq 'https://www.example.com/p' <<<"$actual" || fail "CJK truncation must keep the link"

# 10. Combined emoji count as one cluster of weight 2, not per code point.
family='👨‍👩‍👧‍👦'
[ "$(x_weight "$family")" -eq 2 ] || fail "ZWJ family emoji must weigh 2, got $(x_weight "$family")"
family_fit="$(python3 -c "print('👨‍👩‍👧‍👦' + 'a' * 253, end='')")"
printf '## In brief\n\n%s\n' "$family_fit" > "$work/emoji-fit.md"
actual="$(bash "$composer" --notes "$work/emoji-fit.md" --link https://www.example.com/p 2>"$work/stderr")"
[ ! -s "$work/stderr" ] || fail "combined emoji at the 280 boundary must not truncate"
[ "$(x_weight "$actual")" -eq 280 ] || fail "combined-emoji boundary must weigh 280, got $(x_weight "$actual")"

# 11. NFC: decomposed e + combining acute counts as one weight-1 character.
python3 - <<'PY' > "$work/nfd.md"
print("## In brief")
print()
print("e\u0301" + "a" * 254, end="")
print()
PY
actual="$(bash "$composer" --notes "$work/nfd.md" --link https://www.example.com/p 2>"$work/stderr")"
[ ! -s "$work/stderr" ] || fail "NFC-equivalent 280-weight payload must not truncate"
[ "$(x_weight "$actual")" -eq 280 ] || fail "normalized payload must weigh 280, got $(x_weight "$actual")"

# 12. Every URL weighs 23, including a short link in the body plus the
#     appended release link.
multi_body="$(python3 -c "print('See https://a.example/x and https://b.example/y ' + 'a' * 199, end='')")"
printf '## In brief\n\n%s\n' "$multi_body" > "$work/multi-url.md"
multi_payload="$(printf '%s\n\n%s' "$multi_body" 'https://www.example.com/p')"
[ "$(x_weight "$multi_payload")" -eq 280 ] || fail "two body URLs plus the release link must weigh 280, got $(x_weight "$multi_payload")"
actual="$(bash "$composer" --notes "$work/multi-url.md" --link https://www.example.com/p 2>"$work/stderr")"
[ ! -s "$work/stderr" ] || fail "multi-URL 280-weight payload must not truncate"
grep -Fq 'https://a.example/x' <<<"$actual" || fail "first body URL must remain"
grep -Fq 'https://b.example/y' <<<"$actual" || fail "second body URL must remain"
grep -Fxq 'https://www.example.com/p' <<<"$actual" || fail "release link must remain"

multi_over="$(python3 -c "print('See https://a.example/x and https://b.example/y ' + 'a' * 200, end='')")"
printf '## In brief\n\n%s\n' "$multi_over" > "$work/multi-url-over.md"
actual="$(bash "$composer" --notes "$work/multi-url-over.md" --link https://www.example.com/p 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "over-limit multi-URL payload must truncate"
[ "$(x_weight "$actual")" -le 280 ] || fail "fitted multi-URL payload is $(x_weight "$actual"), over 280"
grep -Fxq 'https://www.example.com/p' <<<"$actual" || fail "multi-URL truncation must keep the release link"

# 13. Discord keeps its separate code-point budget when --limit is set.
discord_body="$(python3 -c "print('漢' * 200, end='')")"
printf '## In brief\n\n%s\n' "$discord_body" > "$work/discord.md"
actual="$(bash "$composer" --notes "$work/discord.md" --limit 3500 --link https://www.example.com/p 2>"$work/stderr")"
[ ! -s "$work/stderr" ] || fail "Discord --limit 3500 must not apply the X 280-weight budget"
grep -Fq "$discord_body" <<<"$actual" || fail "Discord path must keep the CJK body intact"

# 14. Manual or fallback text uses the same final weighted check.
manual_over="$(python3 -c "print('—🦀' + 'a' * 253 + '\n\nhttps://www.example.com/p', end='')")"
fitted="$(printf '%s' "$manual_over" | python3 "$weight_tool" fit --limit 280 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "manual 281-weight text must truncate"
[ "$(x_weight "$fitted")" -le 280 ] || fail "fitted manual text is $(x_weight "$fitted"), over 280"
grep -Fq 'https://www.example.com/p' <<<"$fitted" || fail "manual truncation must keep the release link"

# 15. Bare domains count as 23-weight URLs, including protocol-less hosts.
[ "$(x_weight 'zeroclaw.com')" -eq 23 ] || fail "bare domain must weigh 23, got $(x_weight 'zeroclaw.com')"
bare_payload="$(python3 -c "print(('word ' * 47) + 'zeroclaw.com\n\nhttps://www.example.com/p', end='')")"
[ "$(x_weight "$bare_payload")" -eq 283 ] || fail "bare-domain fixture must weigh 283, got $(x_weight "$bare_payload")"
fitted="$(printf '%s' "$bare_payload" | python3 "$weight_tool" fit --limit 280 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "283-weight bare-domain payload must truncate"
[ "$(x_weight "$fitted")" -le 280 ] || fail "fitted bare-domain payload is $(x_weight "$fitted"), over 280"
grep -Fq 'https://www.example.com/p' <<<"$fitted" || fail "bare-domain truncation must keep the release link"

# 16. fit_payload must keep a URL that is not last.
manual_mid_url="$(python3 -c "print(('word ' * 60) + 'https://www.example.com/p details', end='')")"
fitted="$(printf '%s' "$manual_mid_url" | python3 "$weight_tool" fit --limit 280 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "overlong manual text with a middle URL must truncate"
[ "$(x_weight "$fitted")" -le 280 ] || fail "fitted middle-URL text is $(x_weight "$fitted"), over 280"
grep -Fq 'https://www.example.com/p' <<<"$fitted" || fail "truncation must keep a URL that is not last"

# 17. Filenames whose ending is not a real TLD are ordinary text, not 23-weight URLs.
[ "$(x_weight 'zeroclaw-runtime-config.toml')" -eq 28 ] || fail "toml filename must weigh 28, got $(x_weight 'zeroclaw-runtime-config.toml')"
filename_payload="$(python3 -c "print(('a' * 230) + ' zeroclaw-runtime-config.toml\n\nhttps://www.example.com/p', end='')")"
[ "$(x_weight "$filename_payload")" -eq 284 ] || fail "filename fixture must weigh 284, got $(x_weight "$filename_payload")"
fitted="$(printf '%s' "$filename_payload" | python3 "$weight_tool" fit --limit 280 2>"$work/stderr")"
grep -Fq 'truncating at a word boundary' "$work/stderr" || fail "284-weight filename payload must truncate"
[ "$(x_weight "$fitted")" -le 280 ] || fail "fitted filename payload is $(x_weight "$fitted"), over 280"
grep -Fq 'https://www.example.com/p' <<<"$fitted" || fail "filename truncation must keep the release link"

echo "release_post_text.test.sh: all checks passed"

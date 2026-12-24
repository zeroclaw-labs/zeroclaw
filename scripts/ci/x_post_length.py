#!/usr/bin/env python3
"""X weighted length for release announcements.

Counts a post the way twitter-text v3 does: NFC, URL entities as 23, emoji
clusters as 2, and the published code-point weights. Used by the announcement
composer and the tweet workflow so the posted payload is checked once.
"""

from __future__ import annotations

import argparse
import re
import sys
import unicodedata

MAX_WEIGHTED_LENGTH = 280
TRANSFORMED_URL_LENGTH = 23
DEFAULT_WEIGHT = 2
WEIGHT_ONE_RANGES = (
    (0, 4351),
    (8192, 8205),
    (8208, 8223),
    (8242, 8247),
)

# twitter-text extracts http(s) URLs and protocol-less domains with a valid
# TLD. Bare hosts such as zeroclaw.com count as 23, same as a shortened link.
HTTP_URL_RE = re.compile(r"(?i)https?://[^\s<>\"']+")
BARE_URL_RE = re.compile(
    r"(?i)(?<![A-Za-z0-9@/])"
    r"(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)+"
    r"[A-Za-z]{2,24}"
    r"(?::\d{2,5})?"
    r"(?:/[^\s<>\"']*)?"
)
INVALID_BARE_PRECEDING = frozenset("-_./")
TRAILING_URL_PUNCT = ".,;:!?)]}'\""

ZWJ = 0x200D
VS15 = 0xFE0E
VS16 = 0xFE0F
KEYCAP = 0x20E3
SKIN_TONE_START = 0x1F3FB
SKIN_TONE_END = 0x1F3FF
REGIONAL_START = 0x1F1E6
REGIONAL_END = 0x1F1FF
TAG_START = 0xE0020
TAG_END = 0xE007F

# BMP characters that twitter-text / twemoji treat as emoji even without VS16,
# plus the supplementary emoji planes. Combined sequences are consumed as one
# cluster of weight 2.
EMOJI_SINGLETONS = frozenset(
    {
        0x00A9,
        0x00AE,
        0x203C,
        0x2049,
        0x2122,
        0x2139,
        0x2194,
        0x2195,
        0x2196,
        0x2197,
        0x2198,
        0x2199,
        0x21A9,
        0x21AA,
        0x231A,
        0x231B,
        0x2328,
        0x23CF,
        0x23E9,
        0x23EA,
        0x23EB,
        0x23EC,
        0x23ED,
        0x23EE,
        0x23EF,
        0x23F0,
        0x23F1,
        0x23F2,
        0x23F3,
        0x23F8,
        0x23F9,
        0x23FA,
        0x24C2,
        0x25AA,
        0x25AB,
        0x25B6,
        0x25C0,
        0x25FB,
        0x25FC,
        0x25FD,
        0x25FE,
        0x2600,
        0x2601,
        0x2602,
        0x2603,
        0x2604,
        0x260E,
        0x2611,
        0x2614,
        0x2615,
        0x2618,
        0x261D,
        0x2620,
        0x2622,
        0x2623,
        0x2626,
        0x262A,
        0x262E,
        0x262F,
        0x2638,
        0x2639,
        0x263A,
        0x2640,
        0x2642,
        0x2648,
        0x2649,
        0x264A,
        0x264B,
        0x264C,
        0x264D,
        0x264E,
        0x264F,
        0x2650,
        0x2651,
        0x2652,
        0x2653,
        0x265F,
        0x2660,
        0x2663,
        0x2665,
        0x2666,
        0x2668,
        0x267B,
        0x267E,
        0x267F,
        0x2692,
        0x2693,
        0x2694,
        0x2695,
        0x2696,
        0x2697,
        0x2699,
        0x269B,
        0x269C,
        0x26A0,
        0x26A1,
        0x26A7,
        0x26AA,
        0x26AB,
        0x26B0,
        0x26B1,
        0x26BD,
        0x26BE,
        0x26C4,
        0x26C5,
        0x26C8,
        0x26CE,
        0x26CF,
        0x26D1,
        0x26D3,
        0x26D4,
        0x26E9,
        0x26EA,
        0x26F0,
        0x26F1,
        0x26F2,
        0x26F3,
        0x26F4,
        0x26F5,
        0x26F7,
        0x26F8,
        0x26F9,
        0x26FA,
        0x26FD,
        0x2702,
        0x2705,
        0x2708,
        0x2709,
        0x270A,
        0x270B,
        0x270C,
        0x270D,
        0x270F,
        0x2712,
        0x2714,
        0x2716,
        0x271D,
        0x2721,
        0x2728,
        0x2733,
        0x2734,
        0x2744,
        0x2747,
        0x274C,
        0x274E,
        0x2753,
        0x2754,
        0x2755,
        0x2757,
        0x2763,
        0x2764,
        0x2795,
        0x2796,
        0x2797,
        0x27A1,
        0x27B0,
        0x27BF,
        0x2934,
        0x2935,
        0x2B05,
        0x2B06,
        0x2B07,
        0x2B1B,
        0x2B1C,
        0x2B50,
        0x2B55,
        0x3030,
        0x303D,
        0x3297,
        0x3299,
    }
)


def nfc(text: str) -> str:
    return unicodedata.normalize("NFC", text)


def code_point_weight(ch: str) -> int:
    cp = ord(ch)
    for start, end in WEIGHT_ONE_RANGES:
        if start <= cp <= end:
            return 1
    return DEFAULT_WEIGHT


def _is_skin_tone(cp: int) -> bool:
    return SKIN_TONE_START <= cp <= SKIN_TONE_END


def _is_regional(cp: int) -> bool:
    return REGIONAL_START <= cp <= REGIONAL_END


def _is_emoji_base(cp: int) -> bool:
    if cp in EMOJI_SINGLETONS:
        return True
    if _is_regional(cp) or _is_skin_tone(cp):
        return True
    return (
        0x1F000 <= cp <= 0x1FAFF
        or 0x1FC00 <= cp <= 0x1FFFD
    )


def _consume_emoji_modifiers(text: str, index: int) -> int:
    n = len(text)
    while index < n:
        cp = ord(text[index])
        if cp in (VS15, VS16, KEYCAP) or _is_skin_tone(cp) or TAG_START <= cp <= TAG_END:
            index += 1
            continue
        break
    return index


def emoji_cluster_end(text: str, start: int) -> int:
    """Return the end index of an emoji cluster at start, or start if none."""
    n = len(text)
    if start >= n:
        return start
    cp = ord(text[start])

    # Keycap: digit/#/* + optional VS16 + combining keycap.
    if text[start] in "#*0123456789":
        index = start + 1
        if index < n and ord(text[index]) == VS16:
            index += 1
        if index < n and ord(text[index]) == KEYCAP:
            return index + 1

    if _is_regional(cp):
        if start + 1 < n and _is_regional(ord(text[start + 1])):
            return start + 2
        return start

    if not _is_emoji_base(cp) and not (
        start + 1 < n and ord(text[start + 1]) in (VS16, KEYCAP)
    ):
        return start

    index = _consume_emoji_modifiers(text, start + 1)
    while index < n and ord(text[index]) == ZWJ:
        next_index = index + 1
        if next_index >= n:
            break
        next_cp = ord(text[next_index])
        if not _is_emoji_base(next_cp) and next_cp != ZWJ:
            break
        index = _consume_emoji_modifiers(text, next_index + 1)
    if index == start + 1 and not _is_emoji_base(cp):
        return start
    return index if index > start else start


def _trim_url_span(text: str, start: int, end: int) -> tuple[int, int]:
    while end > start and text[end - 1] in TRAILING_URL_PUNCT:
        end -= 1
    return start, end


def _overlaps(spans: list[tuple[int, int]], start: int, end: int) -> bool:
    return any(not (end <= span_start or start >= span_end) for span_start, span_end in spans)


def iter_url_spans(text: str) -> list[tuple[int, int]]:
    spans: list[tuple[int, int]] = []
    for match in HTTP_URL_RE.finditer(text):
        start, end = _trim_url_span(text, *match.span())
        if end > start:
            spans.append((start, end))
    for match in BARE_URL_RE.finditer(text):
        start, end = _trim_url_span(text, *match.span())
        if end <= start or _overlaps(spans, start, end):
            continue
        if start > 0 and text[start - 1] in INVALID_BARE_PRECEDING:
            continue
        spans.append((start, end))
    spans.sort()
    return spans


def weighted_length(text: str) -> int:
    text = nfc(text)
    urls = iter_url_spans(text)
    url_index = 0
    weight = 0
    i = 0
    n = len(text)
    while i < n:
        if url_index < len(urls) and i == urls[url_index][0]:
            weight += TRANSFORMED_URL_LENGTH
            i = urls[url_index][1]
            url_index += 1
            continue
        cluster_end = emoji_cluster_end(text, i)
        if cluster_end > i:
            weight += DEFAULT_WEIGHT
            i = cluster_end
            continue
        weight += code_point_weight(text[i])
        i += 1
    return weight


def _unit_end(text: str, start: int, url_spans: list[tuple[int, int]]) -> int:
    for url_start, url_end in url_spans:
        if start == url_start:
            return url_end
        if url_start > start:
            break
    cluster_end = emoji_cluster_end(text, start)
    if cluster_end > start:
        return cluster_end
    return start + 1


def _prefix_fitting(text: str, budget: int) -> str:
    if budget <= 0:
        return ""
    urls = iter_url_spans(text)
    weight = 0
    i = 0
    last_fit = 0
    n = len(text)
    while i < n:
        end = _unit_end(text, i, urls)
        unit = text[i:end]
        if any(i == url_start for url_start, _ in urls):
            unit_weight = TRANSFORMED_URL_LENGTH
        elif emoji_cluster_end(text, i) > i:
            unit_weight = DEFAULT_WEIGHT
        else:
            unit_weight = sum(code_point_weight(ch) for ch in unit)
        if weight + unit_weight > budget:
            break
        weight += unit_weight
        i = end
        last_fit = end
    return text[:last_fit]


def _word_cut(text: str, budget: int) -> str:
    cut = _prefix_fitting(text, budget)
    space = max(cut.rfind(" "), cut.rfind("\n"))
    if space > 0:
        cut = cut[:space]
    return cut.rstrip()


def _preserved_url_parts(text: str) -> tuple[str, str, str, str]:
    """Return body, separator, last URL, and any text after that URL."""
    spans = iter_url_spans(text)
    if not spans:
        return text, "", "", ""
    start, end = spans[-1]
    prefix = text[:start]
    url = text[start:end]
    after = text[end:]
    separator = ""
    body = prefix
    if prefix.endswith("\n\n"):
        separator = "\n\n"
        body = prefix[:-2]
    elif prefix.endswith("\n"):
        separator = "\n"
        body = prefix[:-1]
    elif prefix and not prefix[-1].isspace():
        separator = " "
    return body, separator, url, after


def fit_payload(text: str, limit: int = MAX_WEIGHTED_LENGTH) -> tuple[str, bool]:
    """Shorten text to the weighted limit, keeping the last URL intact."""
    original = text
    text = nfc(text)
    if weighted_length(text) <= limit:
        return original, False

    body, separator, url, after = _preserved_url_parts(text)
    if url:
        trailing = after.rstrip()
        suffix = f"…{separator}{url}{trailing}"
        if weighted_length(suffix) > limit:
            suffix = f"…{separator}{url}"
        if weighted_length(suffix) > limit:
            fitted = url
        else:
            fitted = _word_cut(body, limit - weighted_length(suffix)) + suffix
    else:
        suffix = "…"
        fitted = _word_cut(text, limit - weighted_length(suffix)) + suffix

    if weighted_length(fitted) > limit:
        fitted = url if url else "…"
    return fitted, True


def _read_stdin() -> str:
    return sys.stdin.read()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    weight_parser = sub.add_parser("weight", help="print the weighted length")
    weight_parser.add_argument("text", nargs="?", help="text to count; default stdin")

    fit_parser = sub.add_parser("fit", help="truncate stdin to the weighted limit")
    fit_parser.add_argument("--limit", type=int, default=MAX_WEIGHTED_LENGTH)
    fit_parser.add_argument(
        "--warn-label",
        default="release announcement",
        help="name used in the truncation warning",
    )

    args = parser.parse_args(argv)

    if args.command == "weight":
        text = args.text if args.text is not None else _read_stdin()
        print(weighted_length(text))
        return 0

    text = _read_stdin()
    fitted, truncated = fit_payload(text, args.limit)
    if truncated:
        print(
            f"{args.warn_label}: body is {weighted_length(nfc(text))} weighted "
            f"characters, limit {args.limit}; truncating at a word boundary. "
            'Shorten the "## In brief" section instead.',
            file=sys.stderr,
        )
    sys.stdout.write(fitted)
    return 0


if __name__ == "__main__":
    sys.exit(main())

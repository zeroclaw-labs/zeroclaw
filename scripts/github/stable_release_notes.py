"""Validate the tracked release body. Only SHA-256 values go through Actions outputs."""
import argparse
import hashlib
import json
import re
import sys
from pathlib import Path

CHANGELOG = Path("CHANGELOG-next.md")
NOTES = Path("release-notes.md")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(text):
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def section(text, heading):
    # Ignore headings inside examples but keep their contents, including the size table.
    found = False
    inside = False
    fence = None
    body = []
    for line in text.splitlines():
        marker = re.match(r"^ {0,3}(`{3,}|~{3,})", line)
        if marker and not fence:
            fence = marker[1]
        elif fence and line.strip().startswith(fence) and set(line.strip()) == {fence[0]}:
            fence = None
        elif not fence and line.startswith("## "):
            inside = line == "## " + heading
            if inside:
                require(not found, f"Duplicate {heading} section.")
                found = True
            continue
        if inside:
            body.append(line)
    require(found, f"Missing {heading} section.")
    value = "\n".join(body).strip()
    require(value, f"Empty {heading} section.")
    return value


def reviewed(tag):
    require(re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", tag), "Invalid stable tag.")
    require(CHANGELOG.is_file() and not CHANGELOG.is_symlink(), "Missing tracked changelog.")
    text = CHANGELOG.read_text(encoding="utf-8").rstrip("\n") + "\n"
    require(text.startswith(f"# ZeroClaw {tag}\n"), "Wrong or missing changelog title.")
    require("TODO-RC" not in text, "Unresolved release placeholder.")
    section(text, "In brief")
    sizes = section(text, "Binary size")
    require(re.search(r"^standard-distribution[ \t]+[0-9]+[ \t]+[0-9]+\b", sizes, re.M),
            "Missing measured standard distribution sizes.")
    return text


def verify(text, expected):
    require(digest(text) == expected, "Missing or mismatched release notes digest. Stop for review.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("review", "check", "prepare", "seal", "readback"))
    parser.add_argument("tag")
    parser.add_argument("expected", nargs="?")
    args = parser.parse_args()
    if args.action == "readback":
        release = json.load(sys.stdin)
        require(release.get("tag_name") == args.tag and release.get("draft") is False
                and release.get("prerelease") is False and release.get("published_at"),
                "Expected a published stable release for this tag.")
        body = release.get("body")
        require(isinstance(body, str) and body.strip(), "Empty public release body.")
        verify(body.replace("\r\n", "\n").rstrip("\n") + "\n", args.expected)
        return

    source = reviewed(args.tag)
    if args.action == "review":
        print("digest=" + digest(source))
        return
    verify(source, args.expected)
    if args.action == "prepare":
        NOTES.write_text(source, encoding="utf-8")
    elif args.action == "seal":
        final = NOTES.read_text(encoding="utf-8").rstrip("\n") + "\n"
        require(final.startswith(source + "\n---\n### Verify SLSA Provenance\n")
                or final.startswith(source + "\n---\n### SLSA Provenance\n"),
                "Release body differs from the reviewed changelog or lacks its verification appendix.")
        print("digest=" + digest(final))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as error:
        raise SystemExit(f"Release notes check failed: {error}") from None

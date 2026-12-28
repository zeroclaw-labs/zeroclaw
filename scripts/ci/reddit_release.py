"""Preview a stable link, or submit it once through an approved Reddit app."""

import argparse
import base64
import http.client
import json
import os
import re
from pathlib import Path
from urllib.parse import urlencode


class ReleaseError(Exception):
    pass


def require(condition, message):
    if not condition:
        raise ReleaseError(message)


REPO = "https://github.com/zeroclaw-labs/zeroclaw"
STABLE = re.compile(r"v(?:0|[1-9][0-9]{0,8})(?:\.(?:0|[1-9][0-9]{0,8})){2}")


def version(tag):
    return tuple(map(int, tag[1:].split(".")))


def announcement(tag, community, flair, changelog=""):
    require(STABLE.fullmatch(tag), "Expected a stable release tag such as v1.2.3.")
    require(community in ("zeroclaw", "zeroclawlabs"), "Unknown release community.")
    data = {
        "api_type": "json", "kind": "link", "sr": community,
        "title": f"ZeroClaw {tag} released",
        "url": f"{REPO}/releases/tag/{tag}",
        "resubmit": "false", "sendreplies": "false",
    }
    if community == "zeroclawlabs":
        # Keep the comparison stable across retries even if new releases appear.
        match = re.search(r"(?m)^## Full Changelog\s+" + re.escape(REPO + "/compare/")
                          + r"(v[0-9.]+)\.\.\." + re.escape(tag) + r"\s*\Z", changelog)
        require(match and STABLE.fullmatch(match[1]) and version(match[1]) < version(tag),
                "The tagged changelog must end with a comparison from an earlier stable tag.")
        previous = match[1]
        data["title"] = f"ZeroClaw source changes from {previous} to {tag}"
        data["url"] = f"{REPO}/compare/{previous}...{tag}"
    if flair:
        require(re.fullmatch(r"[a-fA-F0-9]{8}(?:-[a-fA-F0-9]{4}){3}-[a-fA-F0-9]{12}", flair),
                "Invalid REDDIT_FLAIR_ID.")
        data["flair_id"] = flair
    return data


def post(host, path, form, auth, agent):
    # Fixed hosts, no redirects, and no automatic retries for ambiguous submissions.
    connection = http.client.HTTPSConnection(host, timeout=30)
    try:
        connection.request("POST", path, urlencode(form), {
            "Content-Type": "application/x-www-form-urlencoded",
            "Authorization": auth, "User-Agent": agent,
        })
        response = connection.getresponse()
        require(response.status == 200, f"Reddit returned HTTP {response.status} for {path}.")
        result = json.loads(response.read(1_000_000))
        require(isinstance(result, dict), "Invalid Reddit response.")
        return result
    except (http.client.HTTPException, OSError, ValueError):
        raise ReleaseError(f"Could not confirm Reddit response for {path}.") from None
    finally:
        connection.close()


def submit(tag, data, release, env):
    require(env.get("REDDIT_RELEASE_ENABLED") == "true" and data["sr"],
            "Configure and explicitly enable the Reddit announcement first.")
    require(isinstance(release, dict) and release.get("tag_name") == tag
            and release.get("html_url") == f"{REPO}/releases/tag/{tag}" and release.get("published_at")
            and release.get("draft") is False and release.get("prerelease") is False,
            "The requested tag must be the public GitHub Latest release.")
    username = env.get("REDDIT_APP_USERNAME", "")
    require(re.fullmatch(r"[A-Za-z0-9_-]{3,20}", username), "Set REDDIT_APP_USERNAME.")
    agent = f"linux:org.zeroclaw.release-announcements:v1.0 (by /u/{username})"
    client = env.get("REDDIT_CLIENT_ID")
    secret = env.get("REDDIT_CLIENT_SECRET")
    refresh = env.get("REDDIT_REFRESH_TOKEN")
    require(client and secret and refresh, "Incomplete Reddit app configuration.")
    basic = base64.b64encode(f"{client}:{secret}".encode()).decode()
    token = post("www.reddit.com", "/api/v1/access_token",
                 {"grant_type": "refresh_token", "refresh_token": refresh},
                 f"Basic {basic}", agent)
    access = token.get("access_token")
    require(isinstance(access, str) and access and "submit" in str(token.get("scope", "")).split(),
            "Reddit did not grant submission access.")
    result = post("oauth.reddit.com", "/api/submit", data, f"Bearer {access}", agent)
    answer = result.get("json")
    require(isinstance(answer, dict), "Missing Reddit submission result.")
    errors = answer.get("errors")
    require(isinstance(errors, list), "Invalid Reddit submission result.")
    if errors:
        codes = {e[0] for e in errors if isinstance(e, list) and e and isinstance(e[0], str)}
        if len(errors) == 1 and codes == {"ALREADY_SUB"}:
            return "Reddit already has this link. No new post was created."
        raise ReleaseError("Reddit rejected the submission. Check community rules, link flair and app permissions.")
    receipt = answer.get("data")
    require(isinstance(receipt, dict) and isinstance(receipt.get("id"), str)
            and re.fullmatch("[a-z0-9]+", receipt["id"]), "No Reddit post receipt.")
    return f"Reddit post submitted: https://redd.it/{receipt['id']}"


def summary(text):
    print(text)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as f:
            print(text, file=f)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--changelog", type=Path, metavar="TAGGED_CHANGELOG")
    parser.add_argument("--publish", type=Path, metavar="LATEST_RELEASE_JSON")
    args = parser.parse_args()
    tag = os.getenv("RELEASE_TAG", "")
    community = os.getenv("REDDIT_SUBREDDIT", "zeroclaw")
    changelog = ""
    if community == "zeroclawlabs" and args.changelog:
        changelog = args.changelog.read_text(encoding="utf-8")
    data = announcement(tag, community, os.getenv("REDDIT_FLAIR_ID", ""), changelog)
    if args.publish is None:
        summary(f"Reddit preview (r/{community})\n\n[{data['title']}]({data['url']})")
        return
    release = json.loads(args.publish.read_text(encoding="utf-8"))
    summary(submit(tag, data, release, os.environ))


if __name__ == "__main__":
    try:
        main()
    except ReleaseError as exc:
        raise SystemExit(f"{exc} Check the subreddit before any manual retry.") from None

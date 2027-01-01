# Repository Agent Skills

The repo ships [Agent Skills](https://agentskills.io/) under `.agents/skills/` for PR reviews, issue triage, squash-merging, changelog generation, and other maintainer workflows.

Each skill lives in its own directory with a `SKILL.md` file. If your coding agent discovers `.agents/skills/` automatically, describe the task or use a skill command if your client supports it. Otherwise, ask it to read the matching `SKILL.md`, for example `.agents/skills/squash-merge/SKILL.md`.

## Available skills

The [`.agents/skills/`](https://github.com/zeroclaw-labs/zeroclaw/tree/master/.agents/skills) directory is the current inventory: each subdirectory is one skill, and its `SKILL.md` explains when to use it. This page does not keep a second catalog. The sections below cover the workflows maintainers use most.

## PR review workflow

The `github-pr-review-session` skill is the main tool for review days. A typical session looks like:

```
> review 1234
```

The skill reads `AGENTS.md`, the reviewer playbook, and the PR's diff + commits, then drafts a review. It uses:

- **Inline diff comments** for every 🔴 blocking, 🟡 warning, or 🔵 suggestion finding tied to a specific line
- **Review body** for overall verdict, comprehension summary, cross-references, and template-level issues not tied to a line
- **Bare commit hashes** (never wrapped in backticks: GitHub auto-links them)
- **@-prefixed usernames** in all review content

Findings follow the [feedback taxonomy](../contributing/pr-review-protocol.md#feedback-taxonomy): 🔴 [blocking] holds the PR, 🟡 [warning] should be addressed, 🔵 [suggestion] is optional, 🟢 [praise] names what works, and ✅ [resolved] acknowledges an addressed finding on re-review. The [PR Review Protocol](../contributing/pr-review-protocol.md) is canonical for the tiers and the review-body Markdown format.

The skill always shows a draft for approval before posting. Reviews are posted under the human reviewer's identity, not as a bot.

Re-review after changes:

```
> re-review 1234
```

Or work through the queue:

```
> go through the queue
```

## Issue triage workflow

The `github-issue-triage` skill runs autonomous backlog sweeps within defined authority bounds. With no argument it runs an **accounting** pass (backlog state, then prompts for a mode); otherwise the modes are:

- **Triage**: process issues with no triage labels: classify, apply labels, link to open PRs, flag thin bug reports, redirect security issues
- **Sweep**: full backlog pass in priority order (fixed-by-merged-PR → duplicates → `r:support` → stale candidates)
- **Stale**: apply the canonical [issue stale policy](./labels.md#issue-stale-policy) (`status:stale`, response window, exclusions, and re-engagement)
- **Won't-fix**: close issues that violate a named core engineering constraint, citing the constraint and its `AGENTS.md`/RFC reference
- **Single**: handle one issue by number or URL

Label definitions live in [Labels](./labels.md); the triage labels the skill applies (`r:needs-repro`, `r:support`, `stale-candidate`, the `status:*` lifecycle labels, and the resolution labels) are all defined there. Stale procedure lives in the issue-triage skill protocol, with reviewer-side context in [Reviewer playbook → Issue triage](./reviewer-playbook.md#issue-triage). The skill escalates ambiguity to the user before acting.

## Squash-merge strategy

ZeroClaw uses squash-merge for all PRs. The `squash-merge` skill produces both the purple **Merged** badge *and* a conventional-commits formatted squash message with full commit history in the body.

### Why the skill exists

GitHub's default squash-merge:

- Omits the PR number from the subject
- Formats the body inconsistently
- Doesn't match project conventions

Direct-pushing a squash to master bypasses the PR merge mechanism: the PR shows "Closed" instead of "Merged" (no purple badge, no linked issue auto-close, no merge association). The skill uses `gh pr merge --subject --body-file` to get both the badge and the correctly formatted commit.

### Format

- **Subject:** `<PR title> (#<number>)`: must be conventional commits (`feat(scope): …`, `fix: …`, etc.)
- **Body (multi-commit PR):** bulleted list of `- <short sha> <commit subject>` from the PR branch
- **Body (single-commit PR):** full commit body, or blank if there isn't one

### Pre-flight checks

The skill stops on:

1. PR not open
2. PR targets a branch other than `master`
3. Merge conflicts present (user must ask author to rebase)
4. `CHANGES_REQUESTED` review outstanding
5. `do-not-merge` or `status:blocked` present
6. `Parking Lot` or `Icebox` milestone present
7. Future-line placement remains unresolved
8. `gh` CLI < 2.50.0 (missing required machine-readable check fields)

A `REVIEW_REQUIRED` state prompts confirmation but doesn't block.

The skill also reconciles `release-gate` against the current milestone, body, closing issue, linked tracker, or durable comment. `release-gate` routes that inspection but does not block a merge by itself. Immediately before merging, the skill rereads those public sources, recomputes the release-line disposition, and compares the head, release labels, milestone, sorted closing-issue set, and every placement fact it relied on. A changed or ambiguous release disposition, closing reference, or relied-upon fact invalidates the confirmation packet and restarts preflight; unrelated body wording does not.

### Invocation

```
> squash-merge 1234
```

or explicit:

```
> /squash-merge 1234
```

The skill always confirms the generated subject and body before calling `gh pr merge`.

## Changelog generation

`changelog-generation` builds `CHANGELOG-next.md` for a release by querying `gh` for merged PRs since the last tag, grouping them by conventional-commits prefix, and formatting them into the house changelog style. Use it as part of the release runbook, before dispatching `release-stable-manual.yml`.

## Editing the skills

Skills are plain Markdown with YAML frontmatter. Coding agents use the `description` field to decide when to trigger them: be specific and include concrete trigger phrases (`"review 1234"`, `"triage issues"`, etc.). Use `skill-creator` to edit them; it enforces the structure and helps run evals to measure trigger accuracy. Its description optimization loop still requires the `claude` CLI.

When a skill's behaviour diverges from what the docs describe (e.g. the reviewer playbook changes), update the skill **and** any docs referencing it. The skill's `SKILL.md` is canonical for the automation; the contributing docs are canonical for the humans.

# Developing 0x1337Claw

This is a personal Linux distribution of ZeroClaw. The maintainer works with
coding agents, Git and the GitHub CLI. A terminal in VS Code and a standalone
shell use the same commands. Start agents with [AGENTS.md](AGENTS.md).
If a client does not load it automatically, include it in the first prompt.

## Resume a session

Run these read-only commands at the repository root before choosing a branch.

```bash
git status --short --branch
git worktree list
git branch -vv
git log -3 --oneline
git diff --stat
git diff --cached --stat
gh pr list -R pierelucas/0x1337Claw --state open
```

Check the actual branch, diff and PR before relying on an earlier chat.
If GitHub is unavailable, state which remote facts are unverified. Keep
credentials, personal prompts, private data and editor settings out of Git.

## Branch naming

Name every new work branch `<type>/<short-description>`. Choose the prefix
that describes the primary purpose of the change. Use short English words
in lowercase, with digits where useful and single hyphens between words.
Use exactly one slash. Keep `master` as the integration branch.

| Prefix | Use for | Example |
| --- | --- | --- |
| `feat/` | New functionality | `feat/local-llm-support` |
| `fix/` | Bug fixes | `fix/launcher-path` |
| `docs/` | Documentation | `docs/branch-naming` |
| `chore/` | Maintenance and cleanup | `chore/remove-stale-assets` |
| `refactor/` | Restructuring without behavior changes | `refactor/provider-routing` |
| `perf/` | Performance improvements | `perf/reduce-startup-time` |
| `test/` | Test coverage and fixtures | `test/launcher-arguments` |
| `ci/` | CI/CD pipelines and GitHub Actions | `ci/check-markdown` |
| `build/` | Build tooling and packaging | `build/linux-archive` |
| `security/` | Security fixes and hardening | `security/validate-export-paths` |
| `sync/` | [ZeroClaw updates](#bring-in-zeroclaw-updates) | `sync/zeroclaw-2026-12-26` |

For upstream syncs, use `sync/zeroclaw-YYYY-MM-DD` with the actual date.
Before pushing, check `git branch --show-current` against this table.

## Start one change

`origin` is the [fork](https://github.com/pierelucas/0x1337Claw).
`upstream` is [ZeroClaw](https://github.com/zeroclaw-labs/zeroclaw) for fetching.
Check the remote names before pushing. Follow the [branch naming rules](#branch-naming).

With a clean checkout and no other session using it, start from the fork's latest master.

```bash
git fetch --prune origin
git switch master
git merge --ff-only origin/master
git switch --no-track -c feat/local-model origin/master
```

If another agent is working, or the checkout contains someone else's edits,
create a separate worktree for an independent task instead. Each worktree has
its own files and staging area. Open that directory in your editor or agent.

```bash
git fetch origin
git worktree add --no-track -b fix/launcher ../claw-launcher origin/master
cd ../claw-launcher
```

For work that depends on an open PR, start from its reviewed commit and
declare `Depends on #...`. Never discard edits to get a clean tree.

## Change and verify

- **Branding** lives in [branding](branding/README.md). The exporter reads committed
  HEAD. Rerun the check after committing so new inputs are included.
- **Personal extensions** start in [customizations](customizations/README.md).
  Connect them through existing interfaces and document how to turn them off.
- **Core** changes need a specific reason. Read the
  [architecture map](docs/book/src/contributing/architecture-map.md) and
  the nearest component instructions. Keep runtime patches isolated.
- **Checks** depend on the files changed. See [validation](AGENTS.md#validation)
  and the [workflow guide](.github/workflows/README.md). Report skipped checks.

## Commit and review

Review individual paths, including new files. When sharing an index, use
`git commit --only` with the exact paths you own. If someone else changed the
same file, separate the changes first. A path filter includes the entire file.

```bash
git add -- branding/README.md
git diff --cached -- branding/README.md
git commit --only -m "docs(branding): clarify local setup" -- branding/README.md
git diff --check origin/master...HEAD
git diff --stat origin/master...HEAD
git push -u origin HEAD
```

Use the [PR template](.github/pull_request_template.md). For an agent-created
PR, show the complete draft and obtain approval before submission. The
following command opens the interactive GitHub CLI for the maintainer.

```bash
gh pr create -R pierelucas/0x1337Claw --base master --head "$(git branch --show-current)"
gh pr checks -R pierelucas/0x1337Claw "$(git branch --show-current)" --watch
```

The maintainer decides when to merge. After a confirmed merge, refresh
`master` with a fast-forward and remove only finished, clean worktrees.
Use `git branch -d` for merged local branches. A refused deletion needs review.

## Bring in ZeroClaw updates

Start from an updated fork master in a clean worktree.
Keep the upstream merge separate from new features.

```bash
git fetch upstream
git log --oneline HEAD..upstream/master
git switch -c "sync/zeroclaw-$(date +%F)"
git merge --no-ff --no-commit upstream/master
```

Review conflicts, generated files, workflow triggers, publish targets and
changes to the presentation inputs. Inspect the staged merge. If Git has
a merge in progress, complete it with a conventional merge commit or use
`git merge --abort` to abandon that isolated attempt. Run the branding check
against the resulting commit and test the affected components. Open a PR
to the fork and use a merge commit to preserve upstream ancestry.

## Hand off

End with the branch, commit or open PR, what changed, checks and remaining
risks. Call out any local edits left untouched. Keep transient notes in the
session or ignored `target/` directory. Put durable decisions in the owning
guide and behavioral changes in the relevant tests.

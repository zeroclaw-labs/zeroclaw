---
name: squash-merge
description: "Prepare an explicitly requested squash merge of a fork feature PR."
---

# Squash a fork feature

Only use this skill for a requested merge. Confirm the repository is
`pierelucas/0x1337Claw`, the target is master and the PR is open.
Read the [review guide](../github-pr-review-session/SKILL.md).
Do not squash upstream syncs. They need a merge commit to preserve ancestry.

Check conflicts, outstanding reviews, current checks and the exact head SHA.
Stop on unresolved risks or failed checks. Show the PR, commit message and
head SHA to the maintainer for confirmation. Preserve human attribution.
After approval, use `gh pr merge NUMBER -R pierelucas/0x1337Claw --squash --match-head-commit SHA`
with the confirmed values. Never use administrative overrides. Verify the
merged state. Branch deletion and release publication require separate scope.

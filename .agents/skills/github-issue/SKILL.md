---
name: github-issue
description: "Draft a bug report or feature request for the fork when requested."
---

# Fork issues

Check the destination with `gh repo view pierelucas/0x1337Claw --json hasIssuesEnabled`.
If issues are disabled, keep the draft local. Never redirect it upstream
or enable Issues automatically.

Read the current [issue forms](../../../.github/ISSUE_TEMPLATE). For bugs,
collect the build, sanitized reproduction, expected and actual behavior.
For features, identify a concrete workflow, permissions and success criteria.
Follow [SECURITY.md](../../../SECURITY.md) for sensitive reports.

Show the draft and obtain explicit approval before posting. Use
`gh issue create -R pierelucas/0x1337Claw` and report the resulting URL.

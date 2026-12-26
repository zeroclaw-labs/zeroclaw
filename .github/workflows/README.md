# Automation for 0x1337Claw

The fork uses GitHub Actions for focused checks. Inspect the live settings
before diagnosing missing runs. Workflow files alone do not show which jobs
GitHub has enabled.

```bash
gh workflow list -R pierelucas/0x1337Claw --all --limit 100
gh run list -R pierelucas/0x1337Claw --limit 10
```

## Day-to-day checks

| Trigger | Expected work |
| --- | --- |
| Pull request to master | [Branding smoke test](branding.yml), [Semgrep](ci-code-analysis.yml), [PR title](pr-title.yml) |
| Specific paths or labels | Dependency review, translation pin validation, platform tests or mutation reports |
| Manual distribution run on master | Linux x86-64 build and checksum for review, with no public release |

Inspect both the Semgrep job and its code scanning result. Check queued,
skipped and failed jobs separately. A green PR does not prove a full Rust,
desktop or container build. Use [local checks](../../AGENTS.md#validation)
for the affected surface. Dependency audits and SBOM jobs are separate.

## Upstream compatibility

The fork disables the Blacksmith-dependent Quality Gate, Docker Image PR
Check and Advisory Windows Tests, plus PR Path Labeler, PR Risk Report and
PR Size Labeler. Keep GitHub's privileged event restrictions in place.

Upstream Pages, crate publication, stable release, Discord and tweet workflows
are disabled on this fork. Additional publishing jobs use repository guards.
Do not enable publishing or configure upstream credentials for a local build.

These switches live in GitHub and do not transfer to a new fork. Keep the
upstream files needed by tests and generators. For example, runner checks
read [ci.yml](ci.yml), and packaging tests read
[release-stable-manual.yml](release-stable-manual.yml). The
[upstream CI reference](../../docs/book/src/maintainers/ci-and-actions.md)
describes the original project's complete pipeline.

After an upstream merge, inspect new workflow names, triggers, runner labels,
permissions, external destinations and secrets before enabling anything.
To restore a disabled workflow, review those requirements and use Actions in
the fork. Reverting a commit does not change repository settings.

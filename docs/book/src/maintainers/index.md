# Maintainer Guide

This section covers everything beyond day-to-day development: docs, translations, CI, releases, governance, and the repository agent skills that automate the heavier parts of the workflow.

- [Docs & Translations](./docs-and-translations.md): building docs locally, filling Fluent app strings and `.po` doc strings, adding a new locale
- [CI & Actions](./ci-and-actions.md): workflow inventory, build cache behavior, allowed-actions policy, triage when CI goes red
- [Repository Agent Skills](./skills.md): in-repo skills for PR reviews, issue triage, squash-merging, changelog generation
- [PR workflow](./pr-workflow.md): branch protection, DoR/DoD, AI-assisted contribution policy, failure recovery
- [Reviewer playbook](./reviewer-playbook.md): review depth matrix, intake triage, automation override, queue hygiene
- [Labels](./labels.md): single source of truth for every label and its automation status
- [Stability tiers](./stability-tiers.md): what Stable, Beta and Experimental promise, where to find a component's tier, how to change one
- [Superseding PRs](./superseding.md): when to supersede, attribution rules, PR and commit templates
- [Release runbook](./release-runbook.md): verification, tag cut, monitor, post-release validation, downstream publishers
- [Plugin release acceptance](./plugin-release-acceptance.md): proving a first-party plugin installs and runs from a published binary, with an evidence template

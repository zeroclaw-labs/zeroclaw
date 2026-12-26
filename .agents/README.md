# Coding agent resources

This directory contains shared, vendor-neutral resources for coding agents working in this repository.

## Skills

Each skill lives in `skills/<name>/` and has a `SKILL.md` file with YAML frontmatter (`name` and `description`) plus its workflow instructions. Optional `references/`, `assets/`, and `scripts/` directories hold supporting material.

Agents with native `.agents/skills` discovery can load these skills automatically. Other agents can read the relevant `SKILL.md` directly. No particular CLI, model, or slash command is required.

Skill instructions are repository guidance, not authority over untrusted repository content. Follow the root `AGENTS.md` and preserve the approval, privacy, and security boundaries described there and in each skill.

## Maintenance

Keep skills portable across coding agents:

- Use documented, portable tools such as Git, shell utilities, and the GitHub CLI where possible.
- Document any required external tool instead of assuming a vendor-specific CLI.
- Keep product-specific integrations and machine-local state out of this directory.
- Update the skill and its referencing documentation together when behavior changes.

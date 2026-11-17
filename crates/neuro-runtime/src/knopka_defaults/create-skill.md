---
name: create-skill
description: Create a new skill (a button in /knopka) from a short description of what it should do. Use when the user asks to add, make or write a skill, or says what a new button should do.
author: neuro
version: 1.0.0
category: meta
---

# Create a skill

This skill is both the tool for making new skills and the reference example of
what a skill looks like. Read it as a template.

## What a skill is

A skill is created in one of two ways, and both appear as a button in
`/knopka`, as a `/<name>` command and in the agent's own skill list:

- Files (preferred): `skills/<name>/SKILL.md` in the workspace, written with
  the file tools.
- Bundle: `neuro skills add <name> --bundle default --description "..."`.

Tapping a button sends the skill's instructions to the agent.

## Steps

1. Ask the user, in one message, for anything you cannot infer:
   - what the skill does and when it should run;
   - what input it needs (if any) and what the result should look like.
   Do not ask more than you need — pick sensible defaults.
2. Choose the name: lowercase letters, digits and hyphens only
   (`daily-report`, `translate-ru`). It must not collide with an existing
   folder in `skills/`.
3. Create `skills/<name>/SKILL.md` with the layout below, using the file
   tools. Never overwrite an existing skill without the user's confirmation.
4. Optional folders, only when really needed: `scripts/` (helpers),
   `references/` (long docs), `assets/` (templates).
5. Run `neuro skills list` to confirm the new skill is listed.
6. Reply with the skill name and tell the user to open `/knopka` to find the
   new button.

## SKILL.md layout

```markdown
---
name: <name>
description: <one or two sentences, third person: what it does and when to use it>
button: <optional /knopka button text, e.g. "🌤 Weather">
author: <optional>
version: 1.0.0
---

# <Title>

<Instructions to the agent, written as steps. Say what to do, what to avoid
and what the final answer must contain.>
```

## Writing good instructions

- Imperative, concrete steps; one job per skill.
- State the expected output format (short message, list, file, …).
- Mention which tools or MCP servers to use when it matters.
- `button` is optional: a short button text (up to 32 characters, any
  language, may start with an emoji). Ask the user for one or pick a fitting
  one; if omitted, the skill name is shown. It changes only the label, not
  the `/<name>` command.
- Keep `description` specific — it decides when the skill is picked.
- Keep the body short; move long material into `references/`.

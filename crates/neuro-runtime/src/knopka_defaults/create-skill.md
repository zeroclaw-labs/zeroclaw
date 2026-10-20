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

A skill is a folder in the workspace: `skills/<name>/SKILL.md`. Every skill
there becomes a button in `/knopka` and a `/<name>` command. Tapping it sends
the skill's instructions to the agent.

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
5. Reply with the skill name and tell the user to open `/knopka` to find the
   new button.

## SKILL.md layout

```markdown
---
name: <name>
description: <one or two sentences, third person: what it does and when to use it>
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
- Keep `description` specific — it decides when the skill is picked.
- Keep the body short; move long material into `references/`.

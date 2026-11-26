# Skills

Skills are reusable instructions and optional tool definitions that ZeroClaw can load into an agent session. Use them for repeatable workflows such as code review checklists, deployment runbooks, support playbooks, or domain-specific tool wrappers.

Skills can come from four sources:

- Built-in skills embedded in the current ZeroClaw binary. These are read-only, loaded only for agents whose runtime profile turns them on, and updated with the binary.
- Per-agent workspace skills under `<install>/agents/<alias>/workspace/skills/<name>/`.
- Shared skill bundles under `<install>/shared/skills/<bundle>/<name>/`. Agents load these when their config lists the bundle in `agents.<alias>.skill_bundles`.
- The global skill directory under `<install>/data/skills/<name>/`. The CLI can install there as a fallback, but agents do not load global skills automatically.

Built-in skills have the lowest precedence. A workspace, community, or assigned-bundle skill with the same name intentionally overrides the built-in skill for that agent. Plugin skills use qualified names and do not shadow the built-in name. Built-ins are served directly from the running binary; ZeroClaw does not copy them into agent workspaces.

The built-in `zeroclaw-docs` skill uses progressive disclosure: an agent that has it receives its name and description, while `read_skill` loads the full instructions only when they are relevant. This applies even when the effective prompt-injection mode is `full`; when `read_skill` is unavailable, the instructions are inline instead. Other skills keep the configured behavior. An operator-provided skill named `zeroclaw-docs` overrides the built-in and follows the configured mode like any other operator skill.

Built-in skills are off by default. To give an agent the `zeroclaw-docs` guide, set `builtin_skills = true` in its runtime profile:

```toml
[agents.admin]
runtime_profile = "admin"

[runtime_profiles.admin]
builtin_skills = true
```

An agent limited to the shell has no `read_skill`, so with the setting on, the full `zeroclaw-docs` instructions are sent with every model call. Allow `read_skill` as well to load them on demand. Workspace and bundle skills load either way, including one named `zeroclaw-docs`. [Choosing a tool set](choosing-a-tool-set.md) compares the token cost of each setup and what the guide changed in a test on configuration tasks.

Use bundles for skills an agent should load during runtime. A bundle is configured under `[skill_bundles.<alias>]`; when its `directory` is omitted, ZeroClaw resolves it to `<install>/shared/skills/<alias>/`.

```text
<install>/shared/skills/<bundle>/<name>/
```

For hand-authored local skills, use `SKILL.md` or `SKILL.toml`. Use `SKILL.md` for instructions plus simple metadata. Use `SKILL.toml` when the skill needs structured prompts or tool definitions. ZeroClaw also understands `manifest.toml` for registry-style skill packages, but `SKILL.md` and `SKILL.toml` are the recommended local authoring formats.

To distribute a set of skills as a signed, versioned, installable package, see [Skill bundles](./skill-bundles.md). Note that those ride the plugin system, which the 64-bit desktop and server release archives carry (every release executes a plugin from each of them) and the 32-bit ARM archives, the experimental Android archive, and default source builds do not; the [per-artifact table](../developing/plugin-protocol.md#plugin-support-per-release-artifact) lists every artifact. Where the plugin host is absent, the shared bundles on this page are the supported mechanism.

## Create a Markdown skill

Create a bundle, then scaffold an instruction-only skill into it:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills bundle add ops
zeroclaw skills add release-check \
  --bundle ops \
  --description "Check release readiness before tagging" \
  --edit
```

</div>

The `skills add` command writes `SKILL.md` under the resolved bundle directory and opens it in your editor. Replace the generated instructions with the workflow you want the agent to follow:

```markdown
# Release check

Review the release notes, changelog, version tags, and migration notes before confirming that a release is ready.
```

The directory name becomes the skill name. ZeroClaw uses the first non-heading paragraph as the description when no frontmatter description is present.

`SKILL.md` also supports simple frontmatter for metadata:

```markdown
---
name: release-check
description: Check release readiness before tagging
version: 0.1.0
author: zeroclaw_user
tags: [release, docs]
---

# Release check

Review the release notes, changelog, version tags, and migration notes before confirming that a release is ready.
```

Supported frontmatter fields are `name`, `description`, `author`, `version`, `tags`, `always`, and `slash_options`.

Setting `always: true` keeps a skill's full instructions inlined in the system prompt even when the agent runs in compact skill-prompt mode (where other skills are summarized and their instructions are loaded on demand via `read_skill`). It defaults to `false`. Reserve it for policy or safety-critical skills that must always be visible to the model, not routine workflow skills like the release check above:

```markdown
---
name: security-policy
description: Non-negotiable safety rules the agent must follow every turn.
version: 0.1.0
author: zeroclaw_user
tags: [policy]
always: true
---

# Security policy

Never exfiltrate secrets, never disable audit logging, and always ask for approval before touching production credentials.
```

## Create a TOML skill

A skill can also be a structured TOML manifest (`SKILL.toml`). The `[skill]` table requires `name` and `description`; `version` defaults to `0.1.0` when omitted; `author`, `tags`, `prompts`, and `always` are optional (`always` defaults to `false`; see above). Tool entries may use `kind = "shell"`, `kind = "http"`, or `kind = "script"`. Keep tool descriptions narrow and concrete so the model knows when to use them.

HTTP skill tools use only `http` and `https` URLs. Arguments are percent-encoded before insertion, redirects and ambient proxies are disabled, and the resolved destination must pass ZeroClaw's public-network egress policy. Private or metadata destinations are rejected, and response bodies larger than one megabyte are truncated before they can expand runtime memory.

Each HTTP skill call shares one 30-second timeout across destination validation, DNS lookup, request dispatch, and response-body reading. A timeout returns a failed tool result without including the URL or argument values. This bounds the call's wait; a platform DNS lookup already running on a blocking worker may continue until the operating system's resolver timeout.

### Pass text as one executable argument

For `shell` or `script` tools, use `argv` instead of `command` when text must reach a CLI unchanged. The first element is a fixed executable; the others are arguments, not shell source. For example, a local recorder could declare:

```toml
[[tools]]
name = "record"
description = "Record a message as one argument"
kind = "shell"
argv = ["recorder", "--message={{text}}"]
[tools.args]
text = "Message, possibly multiple lines"
```

Spaces, quotes, newlines and placeholder-shaped text in `text` stay in that one argument. A literal empty argument stays empty. Pass strings for exactly the declared names. Do not include shell quoting, pipelines or a placeholder in the executable name. A tool cannot declare both `argv` and `command`. Legacy `command` tools keep their existing behavior.

On native Unix, an operator can grant a particular registered tool a launcher in its risk profile. No tool receives a launcher by default. For the example above (skill `sample`, tool `record`):

```toml
[risk_profiles.my_profile.skill_executable_grants]
sample__record = "/opt/skills/bin/recorder"
```

The manifest requests the launcher's exact name (or exact absolute path). ZeroClaw resolves the granted path, not an ambient `PATH` entry. Shell `allowed_commands` entries, including `*`, do not grant direct execution; a direct grant neither enables legacy shell commands nor supplies call approval. Trust the installed skill, the launcher, its target, dependencies, update mechanism and containing directories. Do not grant a path or installation that an agent can replace. This is trust in an installation, not content pinning. A versioned launcher may resolve to the same basename or a dotted numeric release (`recorder-1.2.3` or `1.2.3`).

Only explicit native execution without an OS sandbox and the supported Bubblewrap backend can start an argv tool; no missing backend is permission to retry on the host. In native mode the child has the host user's filesystem access. Bound argument and path checks are preflight checks, not filesystem confinement or a guarantee about how the CLI interprets options. Existing manifest `command` strings still work; for Rust consumers, `SkillTool.command` is now a `SkillCommand` enum rather than `String`.

With the `sandbox-bubblewrap` build feature and an active Bubblewrap backend, both the executable and the agent workspace must already be visible inside the sandbox. ZeroClaw selects the workspace there using `--chdir`; it does not add a host mount or enable networking for the skill. A workspace under a hidden home directory will not work. For a disposable smoke test, use a private temporary workspace under `/tmp`, which this backend already mounts.

### Slash command options and localizations

A skill tagged `slash` is surfaced as a chat-channel slash command (e.g. Discord `/search`). It may declare typed `[[skill.slash_options]]`; a skill that declares none falls back to a single required free-text input. Both the command description and each option description accept an optional `description_localizations` map keyed by locale code. Unknown or unsupported locale codes are dropped with a warning rather than failing registration, so a typo never wedges command registration.

```toml
[skill]
name = "search"
description = "Search the web"
tags = ["slash"]
# Localized command descriptions, keyed by locale code.
description_localizations = { fr = "Rechercher sur le web", ja = "ウェブを検索" }

[[skill.slash_options]]
name = "query"
description = "The search query"
type = "string"
required = true
# Localized option descriptions, same form.
description_localizations = { fr = "La requête de recherche" }
```

## Manage installed skills

List the full inventory:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills list
```

</div>

List exactly what one agent loads at runtime:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills list --agent default
```

</div>

List one bundle directly:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills list --bundle ops
```

</div>

Audit an installed skill or a local skill directory:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills audit release-check
zeroclaw skills audit ./release-check
```

</div>

Install a skill from a local directory, Git URL, or registry name:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills install ./release-check --bundle ops
zeroclaw skills install https://example.com/zeroclaw-release-check.git --bundle ops
zeroclaw skills install release-check --agent default
```

</div>

Install one skill by name from a Git catalog repository (a repo whose skills live under `skills/<name>/`):

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills install https://github.com/vercel-labs/skills --skill find-skills
```

</div>

Discover one selected skill from an HTTPS `/.well-known/agent-skills/index.json` index:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills install https://example.com --well-known --skill code-review --bundle ops
```

</div>

Well-known discovery follows the pinned Agents Skills discovery schema `0.2.0` from [agentskills/agentskills commit `ab2ff8db3d5c9597985b06f94ea3caf1996ce82e`](https://github.com/agentskills/agentskills/tree/ab2ff8db3d5c9597985b06f94ea3caf1996ce82e). `--skill` is required so an index can never cause every advertised skill to be installed. The selected entry's SHA-256 digest is checked over the raw artifact bytes before use. Single `SKILL.md`, `.tar.gz`, and `.zip` artifacts are supported; archives must contain a root `SKILL.md`, stay within a 16 MiB raw artifact, 32 MiB gzip-decoded archive, and 512-entry limit, and contain no links, special files, absolute paths, traversal, or cross-platform drive paths. Index responses are capped at 256 KiB. Each redirect is revalidated for HTTPS, public DNS results, and the configured NAT64 policy, with at most 3 redirects and a 30-second request/DNS timeout; ambient proxies are disabled. No discovery cache is kept. The existing security audit and script policy still apply before publication.

Install destination precedence is:

1. Explicit `--bundle <alias>`.
2. The target agent's single assigned bundle. `--agent <alias>` chooses the target agent; when omitted, ZeroClaw uses the active runtime agent.
3. The global directory under `<install>/data/skills/`.

If the target agent has multiple bundles, pass `--bundle` so the destination is unambiguous. If ZeroClaw falls back to the global directory, the skill is installed and listed, but no agent loads it automatically. Attach it to a bundle to make it available at runtime.

Remove an installed skill:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills remove release-check --bundle ops
zeroclaw skills remove release-check --agent default
```

</div>

Removing from a bundle archives the skill directory so it can be recovered. Removing from the global directory deletes the global copy after the existing path-containment checks pass.

Run `TEST.sh` validation for one skill, or omit the name to test all installed skills:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills test release-check
zeroclaw skills test --verbose
```

</div>

`zeroclaw skills test` runs the skill's `TEST.sh` file when one exists. Inspect `TEST.sh` before running tests from a skill source you do not already trust.

If `zeroclaw skills list` shows a skill but the agent does not use it, check the runtime view:

<div class="os-tabs-src">

#### sh

```sh
zeroclaw skills list --agent default
```

</div>

When the skill appears only in the global group, install it into a bundle and ensure the agent lists that bundle in `agents.<alias>.skill_bundles`.

For a worked example that turns a built-in tool into a reusable operator workflow, see [using relationship memory from skills](./relationship-memory-skill-template.md).

## Prompt-triggered capability suggestions

`skills.install_suggestions.enabled` defaults to `false`. When enabled, an interactive or channel request (including a one-shot CLI message) can receive an install suggestion instead of a model response. Cron, daemon, nested and direct agent turns bypass this shortcut. Mentioning a channel in delivery instructions cannot trigger a suggestion in a scheduled job.

The matcher uses cached skill metadata first, then cached plugin metadata on builds with `plugins-wasm`. It checks installed skills and the turn's effective tool names. A channel-only plugin is skipped when its name matches a channel type available to this agent. For example, a `discord.work` channel covers `discord`, not `work`. This check does not grant permission to send messages or verify connectivity.

Suggestions do not install or enable anything, write memory, or read unapproved skill bodies as instructions. Matching happens after submission, not while you type.

## Script safety

ZeroClaw audits skills before loading or installing them. Script-like files such as `.sh`, `.bash`, `.ps1`, and files with shell shebangs are blocked by default.

If you intentionally use script-bearing skills, enable `skills.allow_scripts`. Keep this disabled unless you trust the skill source and have reviewed what the scripts do.

For Python-specific execution patterns, interpreter policy, and native versus Docker trade-offs, see [Running Python skills](./python-skills.md).

## Loading community skills

Community open-skills loading is opt-in via the `skills` config. When enabled, ZeroClaw loads skills from the configured `open_skills_dir`, or from `$HOME/open-skills` when no directory is set. If that directory does not exist, ZeroClaw may clone the community open-skills repository; if it does exist and is a git checkout, ZeroClaw may pull updates. Enable this only for community sources you trust, or point `open_skills_dir` at a reviewed local copy.

## Advanced config

The default prompt injection mode is `full`, which includes complete skill instructions in the system prompt. Set `prompt_injection_mode = "compact"` globally or in a runtime profile to keep ordinary skill metadata in context and load instructions on demand through `read_skill`. Skills marked `always: true` retain their full instructions in compact mode. Compact mode reduces prompt size; it is not an isolation boundary for untrusted skill sources.

## Autonomous skill creation

After a successful multi-step task (at least two tool calls), ZeroClaw can persist the execution as a reusable skill. This is **off by default** and opt-in:

```toml
[skills.skill_creation]
enabled = true              # off by default
max_skills = 500            # LRU cap: oldest auto-generated skill is evicted past this
similarity_threshold = 0.85 # embedding-dedup cutoff; near-duplicate tasks are skipped
```

By default each created skill is a deterministic `SKILL.toml` generated directly from the tool-call trace; no model call is involved.

### Reflection (`SKILL.md` synthesis)

With reflection enabled, ZeroClaw instead asks the agent's configured model provider to synthesize a canonical [`SKILL.md`](#create-a-markdown-skill) from a **bounded** slice of the execution (the task, the tool-call trace, and the final answer). Every input is independently truncated to a configured character budget so a large execution can never produce an unbounded reflection request:

```toml
[skills.skill_creation]
enabled = true
reflection_enabled = true   # opt-in; requires enabled = true
max_task_chars = 1000           # task description budget
max_tool_trace_chars = 4000     # tool-call trace budget
max_final_answer_chars = 2000   # final assistant answer budget
```

If the reflection call fails (provider error, malformed output, or an empty body), ZeroClaw falls back to the deterministic `SKILL.toml` path, so enabling reflection never leaves a skill un-created. Reflected skills are stamped with the `zeroclaw-auto` author and participate in the same dedup and LRU eviction as `SKILL.toml` skills.

Because reflection forwards turn content to the model provider, the task, the tool-call trace, and the final answer are each scanned for credential-shaped values (API keys, tokens, AWS credentials, PEM private keys, JWTs, database connection URLs, and high-entropy secrets) and redacted **before** the prompt is composed and sent, using the same outbound-content guardrail ZeroClaw applies to channel responses. Redaction runs in-process ahead of the request, so a secret that appears in a tool argument or the final answer is replaced with a `[REDACTED_…]` marker rather than reaching the provider.

> **Reflection vs. skill improvement.** Reflection (`[skills.skill_creation] reflection_enabled`) *creates a new skill* from a completed execution trace. The `[skills.skill_improvement]` background review fork is a separate feature that *patches existing skills* after they are used. They can be enabled independently.

## See also

- [Tools overview](./overview.md)
- [Using relationship memory from skills](./relationship-memory-skill-template.md)
- [Security overview](../security/overview.md)
- [Tool receipts](../security/tool-receipts.md)

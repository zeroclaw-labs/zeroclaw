# Switch from Hermes Agent

Hermes Agent and ZeroClaw keep an agent's persona and notes in files with the same names, so your `SOUL.md`, `USER.md`, `MEMORY.md` and your own skills copy across. Model keys, channels, MCP servers and scheduled jobs are set up again in ZeroClaw's config. There is no automatic importer for Hermes, so this page walks through each step by hand.

## What carries over

| Hermes Agent | ZeroClaw | How |
|---|---|---|
| `~/.hermes/SOUL.md` | `SOUL.md` in the agent's workspace | Copy |
| `~/.hermes/memories/USER.md` | `USER.md` in the agent's workspace | Copy |
| `~/.hermes/memories/MEMORY.md` | `MEMORY.md` in the agent's workspace | Copy |
| Your own skills in `~/.hermes/skills/<category>/<name>/` | `skills/<name>/` in the agent's workspace | Copy one level deep, then tidy the frontmatter |
| `model:` in `config.yaml`, keys in `.env` | `[providers.models.<type>.<alias>]` | `zeroclaw quickstart`, then `zeroclaw config set` |
| Bot tokens in `.env` | `[channels.<type>.<alias>]` | `zeroclaw config set` |
| `*_ALLOWED_USERS` | `external_peers` in a `[peer_groups.<name>]` | Config |
| `mcp_servers:` | `[[mcp.servers]]` plus an `[mcp_bundles.<name>]` grant | Config |
| Jobs in `~/.hermes/cron/jobs.json` | `zeroclaw cron add` | Re-create each job |
| `approvals.mode` | A risk profile's `level` | Pick a level |
| Session history in `state.db` | None | Not imported |

## Before you start

- Run `hermes backup`. It writes a zip of your whole Hermes home, including config, keys, skills and cron jobs, so you can go back.
- Hermes keeps each named agent as a profile under `~/.hermes/profiles/<name>/`. Repeat these steps for each profile you move, with one ZeroClaw agent per profile.

## 1. Install ZeroClaw and create an agent

Install ZeroClaw and run `zeroclaw quickstart`, as described in [Quickstart](./quickstart.md). Quickstart asks for a model provider and its key, writes a working config and creates an agent. Find the agent's alias:

```sh
zeroclaw agents list
```

Each agent has its own workspace at `~/.zeroclaw/agents/<agent>/workspace`. Homebrew installs on macOS keep it under `$HOMEBREW_PREFIX/var/zeroclaw/agents/<agent>/workspace` instead.

## 2. Copy your persona and memory files

Set `agent` to your alias from `zeroclaw agents list`; the later steps use it too.

```sh
agent=assistant
dest=~/.zeroclaw/agents/$agent/workspace
mkdir -p "$dest"
for f in ~/.hermes/SOUL.md ~/.hermes/memories/USER.md ~/.hermes/memories/MEMORY.md; do
  [ -f "$f" ] && cp "$f" "$dest/"
done
```

- ZeroClaw writes default persona files only when they are missing or empty, so it keeps your copies.
- `SOUL.md` and `USER.md` go into every system prompt, and `MEMORY.md` into main sessions. See [Multi-agent setup](../agents/multi-agent-setup.md) for the full list of persona files.
- Each file is cut at 6,000 characters by default. Hermes caps `MEMORY.md` at 2,200 and `USER.md` at 1,375, so they fit.
- Hermes separates memory entries with a line holding `§`. ZeroClaw reads the file as plain text, so the separators do no harm; replace them with blank lines if you prefer.
- Don't point `zeroclaw migrate openclaw` at Hermes memories. It expects OpenClaw's layout: it skips `USER.md` and stores each line as a separate entry.

## 3. Bring over your skills

Both use the [agentskills.io](https://agentskills.io) `SKILL.md` format. Hermes usually keeps skills two levels deep, as `skills/<category>/<name>/SKILL.md`, and also copies the skills it ships into the same folder. ZeroClaw loads skills one level deep from the workspace's `skills/` folder.

This copies each of your own skills to `skills/<name>/` and skips the ones Hermes ships, which it lists in `~/.hermes/skills/.bundled_manifest`:

```sh
mkdir -p "$dest/skills"
bundled=$(cut -d: -f1 ~/.hermes/skills/.bundled_manifest 2>/dev/null)
find ~/.hermes/skills -name SKILL.md -not -path '*/.hub/*' | while read -r f; do
  dir=$(dirname "$f")
  printf '%s\n' "$bundled" | grep -qxF "$(basename "$dir")" && continue
  cp -R "$dir" "$dest/skills/"
done
```

Then check each copied skill:

- **Trim the frontmatter.** ZeroClaw reads `name`, `description`, `version`, `author`, `tags` and `always`, and ignores other keys. Its reader doesn't follow nesting, though, so an indented `description:` inside a Hermes-only block, such as `required_credential_files`, replaces the skill's real description. Delete Hermes-only blocks: `metadata.hermes`, `platforms`, `required_environment_variables`, `required_credential_files`, `prerequisites` and `setup`.
- **Shell scripts.** ZeroClaw's skill audit drops a skill that contains shell scripts (`.sh` and similar) unless you set `skills.allow_scripts = true`. See [Skills](../tools/skills.md).
- **Hermes-only syntax.** `${HERMES_SKILL_DIR}`, `${HERMES_SESSION_ID}` and inline `` !`cmd` `` are not expanded.
- **Tool names.** Instructions that name Hermes tools, such as `terminal`, `execute_code` or `skill_view`, need ZeroClaw's tool names instead, for example `shell`. See [Tools](../tools/overview.md).

Check what the agent loads:

```sh
zeroclaw skills list --agent "$agent"
```

## 4. Models and keys

Quickstart set up your first provider. ZeroClaw doesn't read Hermes's `.env` file or provider variables such as `OPENROUTER_API_KEY`. Enter each key with `zeroclaw config set`, which prompts without echoing and stores the key encrypted, or pass it as a `ZEROCLAW_` environment variable. See [Provider configuration](../providers/configuration.md) to add more providers and [Environment variables](../reference/env-vars.md) for the variable names.

There is no Nous Portal provider in ZeroClaw. Choose another provider, or a local model server such as Ollama, LM Studio, llama.cpp or vLLM.

## 5. Channels

Hermes reads bot tokens from `.env` and who may talk to it from `*_ALLOWED_USERS`. In ZeroClaw each bot is a channel, `[channels.<type>.<alias>]`, attached to an agent through `agents.<alias>.channels`. Who may talk to it is set in a [peer group](../channels/peer-groups.md): Hermes's `TELEGRAM_ALLOWED_USERS` becomes that group's `external_peers`.

For Telegram, with `home` as the channel alias:

```sh
zeroclaw config set channels.telegram.home.bot_token
zeroclaw config set channels.telegram.home.enabled true
zeroclaw config set agents.$agent.channels
```

The first command prompts for the token. The last opens the agent's channel list; add `telegram.home` to it.

Stop the Hermes gateway with `hermes gateway stop` before ZeroClaw starts using the same bot. Two programs reading one bot's messages conflict. Each channel's page, for example [Telegram](../channels/telegram.md), [Discord](../channels/discord.md) or [Slack](../channels/slack.md), has the full setup. WhatsApp needs to be linked again; see [WhatsApp](../channels/whatsapp.md).

To keep the agent running and its channels connected, install it as a service with `zeroclaw service install` and `zeroclaw service start`. That replaces `hermes gateway install`.

## 6. MCP servers

Hermes lists servers under `mcp_servers:` in `config.yaml`. In ZeroClaw a server is defined under `[[mcp.servers]]`, and an agent connects to it only when a bundle grants it:

```toml
[[mcp.servers]]
name = "filesystem"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me"]

[mcp_bundles.files]
servers = ["filesystem"]

[agents.assistant]
mcp_bundles = ["files"]
```

Re-enter secret `env` values and `headers`; they are stored as secrets. Tools are named `<server>__<tool>`. Hermes's per-server `tools.exclude` becomes the risk profile's `excluded_tools`, for example `filesystem__write_file`. A `tools.include` list has no direct counterpart: once a bundle grants a server, its tools are available unless excluded. See [MCP](../tools/mcp.md).

## 7. Scheduled jobs

Hermes keeps jobs in `~/.hermes/cron/jobs.json`. Re-create each one with `zeroclaw cron add`, using `--prompt` for a job the agent runs:

```sh
zeroclaw cron add '0 9 * * 1-5' 'US market open brief' --agent "$agent" --prompt --tz America/New_York
```

A Hermes `deliver` target such as `telegram:<chat id>` becomes `--channel telegram --to <chat id>`. ZeroClaw jobs don't attach skills; put what the job needs in its prompt or in a skill the agent already loads. Run `zeroclaw cron add --help` for interval and one-shot jobs.

## 8. Approvals

Hermes's `approvals.mode` covers dangerous shell commands. ZeroClaw's [autonomy levels](../security/autonomy.md) gate every tool call by risk and live on the agent's risk profile.

| Hermes `approvals.mode` | ZeroClaw `level` |
|---|---|
| `manual` | `supervised`, the default: medium-risk calls wait for your approval and high-risk ones are blocked |
| `off`, or `--yolo` | `full`; see [YOLO mode](./yolo.md) for a profile that also removes the guards |
| `smart` | No equivalent: ZeroClaw doesn't ask a model to judge risk. Start with `supervised` |

## What doesn't carry over

- **Session history.** Hermes's `state.db` isn't imported. Keep `hermes sessions export` output as an archive.
- **Sign-ins.** Logins stored in Hermes's `auth.json` aren't imported; sign in again in ZeroClaw.
- **Remote terminals.** Hermes's `ssh`, `modal`, `daytona` and `vercel_sandbox` terminal backends have no ZeroClaw equivalent. ZeroClaw runs tools on the host or in Docker; see [Sandboxing](../security/sandboxing.md).
- **Per-profile keys.** Each Hermes profile has its own `.env`. ZeroClaw keeps one secret store for the whole install.

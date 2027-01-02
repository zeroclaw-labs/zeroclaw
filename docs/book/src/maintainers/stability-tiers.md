# Stability Tiers

This reference is for contributors and maintainers who assign tiers or plan a release, and for plugin authors. If you run ZeroClaw, use it to judge how much an update may change the parts you rely on.

## Stability tier definitions

| Tier | How much you can rely on it | What you get when it breaks |
|---|---|---|
| **Stable** | Covered by the breaking-change policy | A published migration guide |
| **Beta** | Works and is tested, but may still change | A changelog entry with upgrade notes |
| **Experimental** | May break at any time | No guarantee |
| Not assigned (no tier recorded yet) | Unknown. Do not infer it from the version number or a related crate | No promise yet, so check the release notes |

## Versioning policy

The version and the tier answer different questions. The version tells you what kind of release this is. The tier tells you how much you can rely on one part of it. You need both to judge an update:

| Release | A Stable part | A Beta part | An Experimental part |
|---|---|---|---|
| **PATCH**: bug fixes, security patches and documentation corrections | Does not break | Does not break | May break |
| **MINOR**: new capabilities, tier promotions and deprecation announcements | Does not break | May break, with upgrade notes | May break |
| **MAJOR**: product-wide breaking changes | May break, with a migration guide | May break, with upgrade notes | May break |

A part with no assigned tier carries no promise in any release.

Some changes affect everyone, so they wait for a MAJOR release whatever the tier of the part involved:

- a required config migration
- removed or renamed commands
- incompatible changes to the plugin interface or local API

For example, `zeroclaw-memory` is Beta and `zeroclaw-channels` is Experimental. Under this policy, updating from 1.0.0 to 1.0.1 could break a channel but not memory. Updating to 1.1.0 could break either one, and the changelog would explain how to handle a memory change. Neither update could require a config migration.

A new version does not change a part's tier. Tiers change only through [a promotion](#change-a-tier).

[FND-001 §4.4.1](../foundations/fnd-001-intentional-architecture.md#what-breaking-means-for-the-product-version) owns these rules and lists every case.

Releases before 1.0.0 have not followed this policy exactly. For example, v0.9.0 was a minor release that required a config migration. Read the release notes before you update, and back up your config first.

## Change a tier

Tiers are promoted, never demoted, and only by a deliberate team decision. For a promotion:

1. Confirm that the component has held its current tier for at least one full release cycle.
2. Record the promotion in the changelog. For an architectural component, also record it in an [ADR](../architecture/decisions/index.md).
3. In the same pull request, change the tier in [the crate table](#crate-tiers).

## Crate tiers

This table is the official record of each crate's tier.

**Planned** is a target, not a promise. The crate keeps its listed tier until the promotion is recorded, even after that version ships.

| What it does | Crate | Tier | Planned |
|---|---|---|---|
| Runs the [agent loop](../architecture/request-lifecycle.md) and core tools | `zeroclaw-kernel` | Not assigned | |
| Applies [security policy](../security/overview.md) and approvals | `zeroclaw-security` | Not assigned | |
| [Connects to AI models](../providers/overview.md) | `zeroclaw-providers` | Beta | |
| [Connects to chat apps](../channels/overview.md) such as Telegram and Discord | `zeroclaw-channels` | Experimental | Plugin migration at v1.0.0 |
| [Runs tools](../tools/overview.md) such as the browser | `zeroclaw-tools` | Experimental | Plugin migration at v1.0.0 |
| Keeps [long-term memory](../architecture/memory-payload-lifecycle.md) | `zeroclaw-memory` | Beta | |
| Stores conversation history | `zeroclaw-infra` | Beta | |
| Reads and saves [settings](../architecture/config-lifecycle.md) | `zeroclaw-config` | Beta | Stable at v0.8.0 |
| [Serves the web dashboard](../gateway/web-dashboard.md) and gateway | `zeroclaw-gateway` | Experimental | Separate binary at v0.9.0 |
| [Provides the terminal interface](../zerocode/overview.md) | `zerocode` | Experimental | |
| Runs [scheduled jobs](../agents/scheduled-jobs.md) | `zeroclaw-runtime` | Experimental | |
| Runs [SOPs](../sop/index.md): loading, the run engine, approvals, triggers, and agent-facing SOP tools | `zeroclaw-sop` | Experimental | |
| [Runs plugins](../plugins/index.md) | `zeroclaw-plugins` | Experimental | |
| [Connects to hardware](../hardware/index.md) | `zeroclaw-hardware` | Experimental | |
| Tracks activity, usage and [cost](../ops/cost-tracking.md) | `zeroclaw-observability` | Not assigned | |
| Runs ZeroClaw as a [background service](../ops/service.md) | `zeroclaw-service` | Not assigned | |
| Opens [remote access](../ops/network-deployment.md) through services such as Tailscale and ngrok | `zeroclaw-tunnel` | Not assigned | |
| Talks to other agents over the [A2A protocol](../gateway/a2a-discovery.md) | `zeroclaw-a2a` | Not assigned | |
| Holds live voice conversations through Google Gemini | `zeroclaw-gemini-live` | Not assigned | |
| Translates command-line and tool text | `zeroclaw-i18n` | Not assigned | |
| Secures network connections | `zeroclaw-tls` | Not assigned | |
| Connects apps to a running ZeroClaw | `zeroclaw-rpc-client` | Not assigned | |
| Defines the messages apps and ZeroClaw exchange | `zeroclaw-rpc-proto` | Not assigned | |
| Defines the messages the relay uses | `zeroclaw-relay-proto` | Not assigned | |
| Defines the messages for controlling a desktop | `zeroclaw-desktop-proto` | Not assigned | |
| Describes SOPs as a graph for display | `zeroclaw-sop-graph` | Not assigned | |
| Lists the systems that releases are built for | `zeroclaw-dist` | Not assigned | |
| Holds the policy for goals | `zeroclaw-goal` | Experimental | |
| Lists the built-in slash commands | `zeroclaw-commands` | Experimental | |
| Defines the shared Rust types and traits | `zeroclaw-api` | Experimental | Stable at v1.0.0 (formal milestone) |
| Reads tool calls in model replies | `zeroclaw-tool-call-parser` | Beta | Stable at v0.8.0 |
| Writes logs | `zeroclaw-log` | Beta | |
| Starts background tasks with log attribution | `zeroclaw-spawn` | Beta | |
| Generates code for the config schema | `zeroclaw-macros` | Beta | |
| Replays recorded cases to test the agent | `zeroclaw-eval` | Experimental | |
| Stamps the version into builds | `zeroclaw-buildinfo` | Experimental | |

## Find a feature's crates

To judge a feature, look up its crates in [Crate tiers](#crate-tiers). The first crate holds most of the feature, but a change in any of them can affect it. Crates that nearly every feature uses, such as `zeroclaw-config`, `zeroclaw-api` and `zeroclaw-log`, are listed only where they hold code for that feature.

| Feature | Includes | Related crates |
|---|---|---|
| Team chat | [Slack](../channels/slack.md), [Discord](../channels/discord.md), [Microsoft Teams](../channels/msteams.md), [Mattermost](../channels/mattermost.md), [Zulip](../channels/zulip.md), [Matrix](../channels/matrix.md), [XMPP](../channels/xmpp.md), [Nextcloud Talk](../channels/nextcloud-talk.md) | `zeroclaw-channels`, `zeroclaw-gateway`, `zeroclaw-tools` |
| Personal messaging | [Telegram](../channels/telegram.md), [WhatsApp](../channels/whatsapp.md), [Signal](../channels/signal.md), [LINE](../channels/line.md), [iMessage, WeChat, WeCom, DingTalk, Lark, QQ, Mochat, Linq, Sendblue](../channels/chat-others.md) | `zeroclaw-channels`, `zeroclaw-gateway` |
| Social media | [Bluesky, Nostr, Reddit, X](../channels/social.md) | `zeroclaw-channels` |
| Email | [IMAP and SMTP, Gmail](../channels/email.md) | `zeroclaw-channels`, `zeroclaw-gateway`, `zeroclaw-tools` |
| Voice | [Phone calls, wake word, spoken replies](../channels/voice.md) | `zeroclaw-channels`, `zeroclaw-providers`, `zeroclaw-gemini-live` |
| Work events | [GitHub, Gitea, Forgejo](../channels/git.md), [Notion](../channels/chat-others.md) | `zeroclaw-channels` |
| Automation triggers | [Webhooks](../channels/webhook.md), [MQTT](../channels/mqtt.md), [AMQP](../channels/amqp.md), [file changes](../channels/filesystem.md) | `zeroclaw-channels`, `zeroclaw-gateway`, `zeroclaw-runtime` |
| Code editors | [Agent Client Protocol](../channels/acp.md) | `zeroclaw-channels`, `zeroclaw-infra`, `zeroclaw-gateway` |
| AI models, cloud | [Anthropic, OpenAI, Gemini, Bedrock, Azure OpenAI, OpenRouter and others](../providers/catalog.md) | `zeroclaw-providers` |
| AI models, local | [Ollama, Hailo-Ollama](../providers/catalog.md) | `zeroclaw-providers` |
| Speech to text | [Transcription services](../providers/transcription.md) | `zeroclaw-providers`, `zeroclaw-channels` |
| Shell commands and file reading | [`shell`, `file_read`](../tools/overview.md) | `zeroclaw-kernel`, `zeroclaw-config`, `zeroclaw-security` |
| Sub-agents | [`delegate`, `spawn_subagent`](../agents/delegation.md) | `zeroclaw-kernel`, `zeroclaw-config` |
| File editing and search | [`file_write`, `file_edit`, `glob_search`, `content_search`](../tools/overview.md) | `zeroclaw-tools` |
| Web access | [Web search, page fetch, HTTP requests](../tools/overview.md) | `zeroclaw-tools`, `zeroclaw-providers` |
| Browser control | [`browser`](../tools/browser.md) | `zeroclaw-tools` |
| MCP servers | [Model Context Protocol](../tools/mcp.md) | `zeroclaw-tools`, `zeroclaw-kernel` |
| Work apps | Google Workspace, Microsoft 365, Jira, Notion, LinkedIn, Composio | `zeroclaw-tools` |
| Coding assistants | Claude Code, Codex CLI, OpenCode | `zeroclaw-tools`, `zeroclaw-kernel` |
| Long-term memory | [SQLite, Markdown, PostgreSQL, MariaDB, Qdrant](../architecture/decisions/ADR-005-pluggable-memory-backends.md) | `zeroclaw-memory`, `zeroclaw-tools`, `zeroclaw-kernel` |
| Skills | [Skills and skill bundles](../tools/skills.md) | `zeroclaw-runtime`, `zeroclaw-kernel`, `zeroclaw-gateway`, `zerocode`, `zeroclaw-channels` |
| Scheduled jobs | [`cron_*`](../agents/scheduled-jobs.md) | `zeroclaw-runtime`, `zeroclaw-gateway`, `zerocode` |
| SOPs | [Standard operating procedures](../sop/index.md) | `zeroclaw-sop`, `zeroclaw-runtime`, `zeroclaw-gateway`, `zeroclaw-kernel`, `zerocode`, `zeroclaw-channels`, `zeroclaw-sop-graph` |
| Web dashboard and HTTP API | [Dashboard](../gateway/web-dashboard.md), [API](../gateway/api.md) | `zeroclaw-gateway` |
| Terminal interface | [ZeroCode](../zerocode/overview.md) | `zerocode`, `zeroclaw-runtime`, `zeroclaw-rpc-proto` |
| Plugins | [Tool, channel and memory plugins](../plugins/index.md) | `zeroclaw-plugins`, `zeroclaw-kernel`, `zeroclaw-gateway` |
| Hardware | [Arduino, STM32 Nucleo, Raspberry Pi](../hardware/index.md) | `zeroclaw-hardware`, `zeroclaw-kernel`, `zeroclaw-tools`, `zeroclaw-memory` |
| Sandboxing | [Limits on what commands can reach](../security/sandboxing.md) | `zeroclaw-security`, `zeroclaw-config`, `zeroclaw-kernel` |
| Approvals | [Asking before the agent acts](../security/autonomy.md) | `zeroclaw-kernel`, `zeroclaw-security`, `zeroclaw-runtime`, `zeroclaw-gateway`, `zeroclaw-channels` |
| Remote access | [Cloudflare, Tailscale, ngrok, Pinggy, OpenVPN](../ops/network-deployment.md) | `zeroclaw-tunnel`, `zeroclaw-gateway` |

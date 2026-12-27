# Anatomy of an agent

An agent is configured as a single `[agents.<alias>]` block. Every field is
either a reference to something configured elsewhere or a per-agent override.
The table below is generated from the config schema, so it always matches the
running build. Click a field to expand it; click again to see how to set it.

{{#config-fields agents}}

## Where the references point

Most of an agent's config is dotted aliases pointing at things configured in
their own sections. The agent owns none of them, it points, and the same target
can be shared by many agents. The field table above is the authoritative list;
here is where each kind of reference leads:

- **Providers** ([Model Providers](../providers/overview.md)): the agent's
  chat model and its companion text-to-speech, transcription, and classifier
  providers each name a `[providers.models.<type>.<alias>]` entry.
- **Profiles** ([Security & Autonomy](../security/autonomy.md)): the risk
  profile sets the autonomy and sandbox posture; the runtime profile sets
  operational tuning (tool-iteration caps, budgets, timeouts, context limits).
- **Channels** ([Channels](../channels/overview.md)): the messaging surfaces
  the agent answers on. When two agents share a channel, a
  [peer group](../channels/peer-groups.md) decides whether they can address each
  other.
- **Bundles** ([Tools](../tools/overview.md)): reusable groups of skills,
  knowledge, and MCP servers attached by alias.
- **Cron**: named scheduled jobs bound to the agent.

## The per-agent overrides

Some of an agent's config is not a reference but a per-agent block that
overrides a global default: the workspace, memory, and identity. Those are the
on-disk side of the join, covered in
[Filesystem components](./filesystem.md).

## Dashboard avatar

Set `avatar = "avatar.png"` in an existing `[agents.<alias>]` block to use
an image in that agent's workspace. Use a relative path with forward slashes
and a PNG, JPEG or WebP file up to 256 KiB. The dashboard never fetches a
remote image. Only operators can read workspace files. Chat-only accounts,
agents without an avatar and images that cannot be loaded keep the robot icon.

In the dashboard, open **Config > Agents**, choose the agent and look for
**Avatar** under **General**. Enter a path or choose a local image (up to
8 MiB). Choosing an image immediately uploads a center-cropped 128 by 128 PNG
thumbnail to `webui_uploads/` in that workspace. Save the setting to use it.
Clearing the field restores the robot. Discarding a draft or changing the
path does not delete uploaded files. Reload an open chat after replacing a
file in place. This setting does not change prompts or messaging channels.

## Validation

`Config::validate()` fails loud at startup if `model_provider` does not resolve
to a configured provider entry (or, for a three-segment
`<type>.<alias>.<model_alias>` ref, to a configured model entry under that
profile's `models` subtable), or if `risk_profile` does not resolve to a
configured risk profile. A bad reference is caught before the agent runs, not
silently ignored.

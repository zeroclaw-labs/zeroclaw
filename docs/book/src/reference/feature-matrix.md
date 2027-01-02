# Feature matrix: ZeroClaw vs OpenClaw vs Hermes Agent

A high-level inventory of selected ZeroClaw capability sets, compared against [OpenClaw](https://github.com/openclaw/openclaw) and [Hermes Agent](https://github.com/NousResearch/hermes-agent). It provides a quick starting point; feature-gated, non-default, and runtime-only capabilities may require the linked subsystem documentation.

The generated **ZeroClaw** sections below each reflect a specific source: the curated `ChannelsConfig::channels()` metadata list, canonical model-provider slots, TTS provider slots, transcription provider slots, the minimal default tool set, the built-in tool inventory, hardware board/transport/tool registries, `AutonomyLevel`, or `SandboxBackend`. They stay aligned with those inputs, but they are not exhaustive inventories of every compile-time channel or conditionally registered tool. The **OpenClaw** and **Hermes** columns come from `docs/book/feature-matrix-parity.toml`, the reviewable source for parity facts the binary has no knowledge of. Because the rows come from ZeroClaw's own lists, those columns show which ZeroClaw channels, providers and tools each project also covers; they do not list integrations OpenClaw or Hermes Agent have that ZeroClaw lacks.

## Status legend

| Status | Icon | Meaning |
|---|---|---|
| Supported | ✅ | Implemented and documented; safe to rely on |
| Partial | 🟡 | Works with caveats or covers a subset of the surface |
| Experimental | 🧪 | Present but may change; validate before depending on it |
| Planned | 📋 | Tracked but not yet implemented |
| None | ❌ | Not available on that runtime |
| Unknown | ❓ | Support not established: not yet assessed or the available evidence is inconclusive |

For a plain-language comparison of how the projects differ, with a source for each claim, see [ZeroClaw vs Hermes Agent](https://www.zeroclaw.com/compare/hermes-agent) and [ZeroClaw vs OpenClaw](https://www.zeroclaw.com/compare/openclaw) on the ZeroClaw website.

## Runtime and deployment modes

| Mode | Status | Reference |
|---|---|---|
| Local CLI (`zeroclaw agent`) | ✅ | [Quickstart](../getting-started/quickstart.md) |
| Daemon / OS service | ✅ | [Service](../ops/service.md) |
| Gateway HTTP + web dashboard | ✅ | [Gateway HTTP API](../gateway/api.md), [Web dashboard](../gateway/web-dashboard.md) |
| ZeroCode terminal UI | ✅ | [ZeroCode](../zerocode/overview.md) |
| Container | ✅ | [Container](../setup/container.md) |
| Linux / macOS / Windows | ✅ | [Linux](../setup/linux.md), [macOS](../setup/macos.md), [Windows](../setup/windows.md) |
| FreeBSD / NixOS | ✅ | [FreeBSD](../setup/freebsd.md), [NixOS](../setup/nixos.md) |
| SBC / edge (Raspberry Pi class) | ✅ | [Hardware](../hardware/index.md) |
| VPS / cloud VM | ✅ | [Network deployment](../ops/network-deployment.md) |

## Curated channel metadata support

Generated from the manually curated [`ChannelsConfig::channels()` metadata list](../channels/overview.md). Compile-only or non-config channel surfaces may be outside this table. The canonical per-channel setup detail lives on each channel's own page.

{{#include ../_snippets/feature-matrix-channels.md}}

## Provider slot support

Generated from the canonical model-provider slots
(`canonical_model_provider_slots`). See the
[Providers overview](../providers/overview.md) for per-provider configuration.

{{#include ../_snippets/feature-matrix-providers.md}}

## TTS provider slot support

Generated from the canonical TTS family slots (`TtsProviders::slot_names()`).
Voice channels such as Voice Call and Voice Wake stay in the channel table
above. TTS is an output service those channels call; setup lives on
[Voice & Telephony](../channels/voice.md) and the per-agent `tts_provider`
wiring on the [Providers overview](../providers/overview.md).

{{#include ../_snippets/feature-matrix-tts.md}}

## Transcription provider slot support

Generated from the canonical transcription family slots
(`TranscriptionProviders::slot_names()`). See
[Speech-to-text providers](../providers/transcription.md) for recorded-audio
and live-stream configuration.

{{#include ../_snippets/feature-matrix-transcription.md}}

## Default tool support

This table lists tools registered by `default_tools`. A session can use a
smaller set. See the [Tools overview](../tools/overview.md) and
[built-in tool inventory](../developing/tool-inventory.md) for gating rules.

**`deliver_file` is ACP-only.** ZeroClaw exposes it only on turns that can
deliver a file to the client as an ACP embedded resource. The comparison
covers file delivery to the client. OpenClaw transfers files to a node and
Hermes sends chat attachments. Both provide partial coverage through other
transports.

{{#include ../_snippets/feature-matrix-tools.md}}

## Built-in tool inventory

Generated from [`BUILTIN_TOOLS`](../developing/tool-inventory.md), skipping the
names already listed in the default tool table. Always-compiled tools are
**supported**. Tools behind `tools-external` or an opt-in `tool-*` feature are
**partial**, because a default source build does not compile them.

{{#include ../_snippets/feature-matrix-builtin-tools.md}}

## Hardware boards

Generated from unique board names in [`known_boards()`](../hardware/subsystem.md).
The hardware subsystem is compiled only with `--features hardware`, so ZeroClaw
marks these rows **partial**. USB-UART bridge names in the same registry
(`cp2102`, `cp2102n`) are identification entries, not controllable boards.

{{#include ../_snippets/feature-matrix-hardware-boards.md}}

## Hardware transports

Generated from [`TransportKind`](../hardware/subsystem.md). Serial needs the
`hardware` feature, SWD needs `probe`, and native GPIO needs `peripheral-rpi`.
None of those features is in the default set, so ZeroClaw marks these rows
**partial**. The Uno Q `bridge` transport is a config string outside
`TransportKind` and is not a row here.

{{#include ../_snippets/feature-matrix-hardware-transports.md}}

## Peripheral tools

Generated from [`BASE_TOOLS`](../hardware/subsystem.md). These GPIO tools are
registered only when the hardware subsystem is compiled and a board is
configured, so ZeroClaw marks them **partial**.

{{#include ../_snippets/feature-matrix-hardware-tools.md}}

## Autonomy levels

Generated from [`AutonomyLevel`](../security/autonomy.md): `readonly`,
`supervised`, and `full`. See that page for approval, path, and unattended-run
behavior.

{{#include ../_snippets/feature-matrix-autonomy.md}}

## Sandbox backends

Generated from [`SandboxBackend`](../security/sandboxing.md). Landlock and
Bubblewrap are compile-time features outside the default and dist sets, so
ZeroClaw marks those two rows **partial**. The other backends ship in a stock
build.

{{#include ../_snippets/feature-matrix-sandbox.md}}

## SOP support

[Standard Operating Procedures](../sop/index.md) are deterministic, trigger-matched
procedures run by the `SopEngine` with approval gates and auditable run state
([how they run](../sop/how-it-works.md), [syntax](../sop/syntax.md)). This row is
hand-recorded rather than code-walked: SOP is not part of the channel, provider,
TTS, transcription, tool, hardware, autonomy, or sandbox registries the tables
above are generated from.

| Capability | ZeroClaw | OpenClaw | Hermes |
|---|---|---|---|
| Deterministic SOP engine (trigger match, approval gates, audited runs) | 🧪 | ❌ | 🟡 |

ZeroClaw's `SopEngine` is present but still maturing: authenticated webhooks,
MQTT, filesystem, AMQP, and the daemon's cron maintenance tick are wired live
fan-in sources, while peripheral and calendar triggers are defined and matched
but not yet routed to a live source, so the capability is **experimental**.
OpenClaw has no deterministic-procedure engine
(its exec-approval flow is a per-tool permission prompt, not a step runner), so
it is **none**. Hermes ships cron and webhook "routines" that pair a trigger with
a free-form agent prompt but no deterministic multi-step engine, approval gates,
or audited run state, so it is **partial** on the trigger side only.

## ZeroClaw, OpenClaw, and Hermes

ZeroClaw is a from-scratch runtime, not a fork. The comparison columns state
factual support status per runtime; they are not a marketing scorecard. Where a
concept maps onto OpenClaw or Hermes, the migration and parity notes live with
the relevant feature page rather than in a standalone comparison.

## Integration prerequisites

Some capabilities require external infrastructure. Where a channel or tool needs
a gateway, public webhook, tunnel, cloud account, local model, or plugin, that
requirement is stated on the linked page. Consult the specific channel, provider,
or tool reference before assuming a setup works without one.

# API Reference

Full rustdoc for every public type in the workspace, auto-generated from the `///` comments on each type, function, and module. Use this when you need to know the exact shape of a struct, the methods on a trait, or what a function returns: anything the generated reference exposes better than prose can.

**[Open the rustdoc →](/api/neuro/index.html)**

## How to navigate it

- The rustdoc index lists every crate in the workspace. Open `neuro-api` to browse the shared trait contracts and boundary types.
- Use rustdoc's search box, keyboard search, or **All Items** to find a public name. Browser find searches only the current rendered page.
- Click a trait to see its methods and known implementors.

## Contract boundaries

`neuro-api` owns shared boundary types and trait definitions. Concrete implementations live in the owning capability crate and wire through that surface's existing construction boundary. Consumers depend on the applicable traits rather than concrete types.

The trait definitions are the source of truth for exact methods, defaults, and types. The generated rustdoc is the navigable reference built from them. Use [Architecture → Overview](./architecture/overview.md#core-traits) for the curated extension families and [ADR-002](./architecture/decisions/ADR-002-trait-driven-extensibility.md) for the accepted trait-driven boundary decision.

## Crate index

| Crate | What it exposes |
| --- | --- |
| [`neuro`](/api/neuro/index.html) | Top-level umbrella with re-exports |
| [`neuro-api`](/api/neuro_api/index.html) | Shared boundary types and first-party extension traits |
| [`neuro-config`](/api/neuro_config/index.html) | Config schema, autonomy types, secrets |
| [`neuro-runtime`](/api/neuro_runtime/index.html) | Agent loop, security, SOP, onboarding |
| [`neuro-providers`](/api/neuro_providers/index.html) | Every LLM-provider implementation |
| [`neuro-channels`](/api/neuro_channels/index.html) | Messaging integrations |
| [`neuro-gateway`](/api/neuro_gateway/index.html) | HTTP/WebSocket gateway |
| [`neuro-tools`](/api/neuro_tools/index.html) | Agent-callable tools |
| [`neuro-memory`](/api/neuro_memory/index.html) | Conversation memory, embeddings |
| [`neuro-plugins`](/api/neuro_plugins/index.html) | WASM plugin host |
| [`neuro-hardware`](/api/neuro_hardware/index.html) | GPIO / I2C / SPI / USB |
| [`neuro-log`](/api/neuro_log/index.html) | Workspace logging and observability integration |
| [`neuro-infra`](/api/neuro_infra/index.html) | Channel session backends, debouncing, and stall watchdog |

See [Architecture → Crates](./architecture/crates.md) for a plain-English description of how the crates fit together.

## Regenerating the API reference

The rustdoc ships with every doc deploy. For local builds:

<div class="os-tabs-src">

#### sh

```sh
cargo mdbook refs     # generates CLI + config reference + rustdoc
cargo mdbook build    # rebuilds the full book including rustdoc bridge
```

</div>

See [Maintainers → Docs & Translations](./maintainers/docs-and-translations.md).

# API Reference

Full rustdoc for every public type in the workspace, auto-generated from the `///` comments on each type, function, and module. Use this when you need to know the exact shape of a struct, the methods on a trait, or what a function returns: anything the generated reference exposes better than prose can.

**[Open the rustdoc →](/api/rusty/index.html)**

## How to navigate it

- The sidebar on the left lists every crate in the workspace
- Click `rusty-api` first; that's where the public traits (`Provider`, `Channel`, `Tool`) live
- Use `cmd/ctrl+F` in the rustdoc page to search within a crate
- Click on any trait to see implementors across the workspace

## Crate index

| Crate | What it exposes |
|---|---|
| [`rusty`](/api/rusty/index.html) | Top-level umbrella with re-exports |
| [`rusty-api`](/api/rusty_api/index.html) | Public traits: `Provider`, `Channel`, `Tool`, `StreamEvent` |
| [`rusty-config`](/api/rusty_config/index.html) | Config schema, autonomy types, secrets |
| [`rusty-runtime`](/api/rusty_runtime/index.html) | Agent loop, security, SOP, onboarding |
| [`rusty-providers`](/api/rusty_providers/index.html) | Every LLM-provider implementation |
| [`rusty-channels`](/api/rusty_channels/index.html) | Messaging integrations |
| [`rusty-gateway`](/api/rusty_gateway/index.html) | HTTP/WebSocket gateway |
| [`rusty-tools`](/api/rusty_tools/index.html) | Agent-callable tools |
| [`rusty-memory`](/api/rusty_memory/index.html) | Conversation memory, embeddings |
| [`rusty-plugins`](/api/rusty_plugins/index.html) | WASM plugin host |
| [`rusty-hardware`](/api/rusty_hardware/index.html) | GPIO / I2C / SPI / USB |
| [`rusty-infra`](/api/rusty_infra/index.html) | Tracing, metrics |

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

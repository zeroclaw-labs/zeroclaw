<!-- Canonical plugin component build steps. Edit here; reuse via {{#include}}. -->
Install the WASI Preview 2 target once, then build the component:

```bash
rustup target add wasm32-wasip2
cargo build --release --target wasm32-wasip2
```

The component lands at `target/wasm32-wasip2/release/<crate_name>.wasm`
(hyphens in the crate name become underscores). Rename it to whatever your
manifest's `wasm_path` declares when you assemble the plugin directory.

{{#include plugin-wasm-binary-warning.md}}

If the target host is a runtime-only build (no JIT backend compiled in), it
cannot compile `.wasm` on load; it deserializes a precompiled `.cwasm` instead.
Because deserializing native machine code requires Wasmtime compiler provenance,
runtime-only hosts refuse `.cwasm` artifacts unless the manifest is signed by a
key in `trusted_native_builder_keys` (distinct from ordinary plugin publisher
keys) and matches its `wasm_sha256` digest. Only custom embedders constructing
`PluginHost::from_plugins_dir_with_native_builders` can supply
`trusted_native_builder_keys` today; stock installations have an empty builder
allowlist (so `.cwasm` loads fail closed) and should use a standard build with
`plugins-wasm-cranelift` enabled so the host compiles portable `.wasm`
components directly. Precompile with a matching Wasmtime CLI version when
building for a custom runtime-only host — a version-mismatched artifact is
rejected by Wasmtime's deserialization check, not silently misloaded.

# Writing a Tool Plugin

This is the entry-level guide of the series: a complete worked path from empty
crate to a tool the model calls in conversation. The tool built here is
`redact`, which masks emails, known credential prefixes, and operator-supplied
patterns in text. It is deliberately config-driven, because reading your own
jailed config section is the thing every non-trivial plugin needs and the
thing easiest to get wrong.

Everything on this page is checked against the contract source: the
`tool-plugin` world in `wit/v0/tool.wit`, the host-side call path in
`crates/zeroclaw-plugins/src/runtime.rs` and `wasm_tool.rs`, and manifest
validation in `host.rs`. Source paths are citations into the ZeroClaw
repository for verification; the plugin itself is your own crate in your own
repository. You never need a ZeroClaw checkout to build one, only the `wit/`
contract files (fetched in step 1) and an installed `zeroclaw` binary with
the plugin host compiled in to run it.

> **Check which binary you have.** The release archives for the 64-bit
> desktop and server targets carry the plugin host and the compiler that
> loads `.wasm` components, and every release executes a plugin from each of
> them before it publishes. The 32-bit ARM archives and the experimental Android archive do
> not (`zeroclaw plugin ...` is an unrecognized subcommand there), and
> `plugins-wasm` is not in the crate's default feature set, so a source build
> with Cargo defaults has no host either. For those, build the host side from
> source with an execution backend; every backend feature carries the
> `plugins-wasm` umbrella itself, so one flag is enough:
>
> ```bash
> cargo build --release --features plugins-wasm-cranelift
> ```
>
> The [protocol page](../developing/plugin-protocol.md#build-features)
> documents the backend choices and
> [lists plugin support per artifact](../developing/plugin-protocol.md#plugin-support-per-release-artifact).

## How a tool call flows

Understand the runtime shape before writing code:

1. At startup, discovery finds your plugin directory, validates the manifest
   shape, runs signature policy, and then validates `config_schema`. Before
   registration, the host materializes the plugin's operator values to typed
   JSON and validates them. Survivors become `WasmTool` instances.
2. At registration, the host instantiates the component once to read
   `name`, `description`, and `parameters-schema`. These are cached; they are
   never re-asked. If that probe fails, registration fails; the host never
   substitutes synthetic metadata for a broken component.
3. Per call, `WasmTool::execute` resolves and validates config from canonical
   state, creates a **fresh store** (new WASI context, new fuel budget, no state
   from the previous call), and instantiates the component. That one resolved
   object serves the whole frame: the host injects only its non-secret values
   under `__config`, serves the schema-marked secrets through the scoped
   `secrets` import, and invokes `execute`.

The fresh-store-per-call model is the design constraint that matters most:
a tool plugin is stateless by construction. Anything you want to persist
between calls has to live outside the plugin (in the text you return, or in
operator config).

## 1. Crate setup

{{#include ../_snippets/plugin-crate-setup.md}}

## 2. Split logic from glue

Put the actual behavior in a plain Rust module with no wit-bindgen imports,
and keep the component glue thin. The reason is testability: the component
target cannot run `cargo test` natively, so logic trapped in the glue is logic
you can only verify end to end through a wasm host. The glue should be too
thin to be wrong.

`src/redact.rs` holds a config struct and a pure function:

```rust
pub const DEFAULT_REPLACEMENT: &str = "[REDACTED]";

/// Redaction policy resolved from the plugin's own config section.
#[derive(Debug, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RedactConfig {
    pub replacement: String,
    pub redact_emails: bool,
    pub patterns: Vec<String>,
}

impl Default for RedactConfig {
    fn default() -> Self {
        Self {
            replacement: DEFAULT_REPLACEMENT.to_string(),
            redact_emails: true,
            patterns: Vec::new(),
        }
    }
}

/// Redact the input. Returns the output and the number of masked spans.
pub fn redact(input: &str, cfg: &RedactConfig) -> (String, usize) {
    // Mask emails when cfg.redact_emails, credential prefixes
    // (sk-, ghp_, AKIA, xoxb-), and each literal in cfg.patterns,
    // replacing every hit with cfg.replacement.
    // ...
}
```

The guest receives the schema-materialized public JSON object, so deserialize it
once instead of repeating string parsing. This example's schema makes every
field optional, and `Default` owns their behavior when the host supplies `{}`.
An empty object is normal when the operator has not configured the plugin or
when the host denies the requested `config_read` grant. If a plugin cannot
operate without a value, mark it required in `config_schema`; the host will then
reject an empty object before guest code starts.

## 3. Implement the world

`wit/v0/tool.wit` defines the surface you must export. The world is:

```wit
world tool-plugin {
    import logging;
    import secrets;
    export plugin-info;
    export tool;
}
```

and the `tool` interface is four functions:

```wit
record tool-result {
    success: bool,
    output: string,
    error: option<string>,
}

name: func() -> string;
description: func() -> string;
parameters-schema: func() -> json-string;
execute: func(args: json-string) -> result<tool-result, string>;
```

`src/lib.rs` generates the guest bindings and implements both exports:

```rust
pub mod redact;

#[cfg(target_family = "wasm")]
mod component {
    wit_bindgen::generate!({
        path: "wit/v0",
        world: "tool-plugin",
        features: ["plugins-wit-v0"],
    });

    use crate::redact::{redact, RedactConfig};
    use exports::zeroclaw::plugin::plugin_info::Guest as PluginInfo;
    use exports::zeroclaw::plugin::tool::{Guest as Tool, ToolResult};
    use zeroclaw::plugin::logging::{
        log_record, LogLevel, PluginAction, PluginEvent, PluginOutcome,
    };

    struct RedactPlugin;

    #[derive(serde::Deserialize)]
    struct ExecuteArgs {
        text: String,
        #[serde(rename = "__config", default)]
        config: RedactConfig,
    }

    impl PluginInfo for RedactPlugin {
        fn plugin_name() -> String {
            "my-redact-plugin".to_string()
        }
        fn plugin_version() -> String {
            "0.1.0".to_string()
        }
    }

    impl Tool for RedactPlugin {
        fn name() -> String {
            "redact".to_string()
        }

        fn description() -> String {
            "Redact secrets and PII from text before it reaches a log, \
             channel, or model. Masks emails, credential prefixes, and \
             operator-configured literal patterns."
                .to_string()
        }

        fn parameters_schema() -> String {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "The text to redact."
                    }
                },
                "required": ["text"]
            })
            .to_string()
        }

        fn execute(args: String) -> Result<ToolResult, String> {
            let parsed: ExecuteArgs = match serde_json::from_str(&args) {
                Ok(a) => a,
                Err(e) => {
                    return Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some(format!("invalid arguments: {e}")),
                    });
                }
            };

            let (output, count) = redact(&parsed.text, &parsed.config);

            log_record(
                LogLevel::Info,
                &PluginEvent {
                    function_name: "my_redact_plugin::tool::execute".into(),
                    action: PluginAction::Complete,
                    outcome: Some(PluginOutcome::Success),
                    duration_ms: None,
                    attrs: Some(format!("{{\"redactions\":{count}}}")),
                    message: "redacted input".into(),
                },
            );

            Ok(ToolResult { success: true, output, error: None })
        }
    }

    export!(RedactPlugin);
}
```

Contract points, each anchored in the host source:

- **`plugin-info` is a required export of every world.** It reports the
  component's own name and version. Keep both in sync with the manifest.
- **Metadata is read once.** `call_tool_metadata` in `runtime.rs` reads
  `name`, `description`, and `parameters-schema` at registration and caches
  them. Do not compute them from anything dynamic; they will never be
  re-observed.
- **The schema is the model's entire view of your tool.** The host parses it
  as JSON at load (`tool parameters-schema is not valid JSON` is a hard
  registration failure) and forwards it to the LLM verbatim. Describe every
  property. Do not declare `__config` or `__agent` in it. The host reserves
  those keys and strips caller-supplied values so the model cannot spoof
  operator configuration or executing-agent identity.
- **`success: false` versus `Err`.** A `ToolResult` with `success: false`
  flows back to the model as a normal tool response it can react to (retry
  with fixed arguments, apologize, pick another tool). An `Err(String)`
  crosses the boundary as a plugin fault: the host wraps it as
  `plugin execute returned error` and the call fails. Reserve `Err` for
  genuinely broken states, and report bad input via `success: false`.
- **Log through the imported `logging` interface, never `wasi:logging`.**
  `log-record` is fire-and-forget; the host absorbs all errors so a failed
  log write can never crash your call, and events land in every destination
  `zeroclaw_log` writes to, carrying the
  [`zeroclaw.*` attribution](../ops/observability.md#zeroclaw-attribution)
  (`agent_alias`, `session_key`, provider, channel) of the host span your
  call runs under. Note the `attrs` field on `plugin-event` is **not**
  attribution: it is the free-form `attributes` payload of the log row.
  Attribution is alias-bound, inherited from the ambient tracing span on the
  host side, and nothing a plugin sends can set or clobber it.
  `PluginAction` and `PluginOutcome` are closed enums mirroring the host
  taxonomies; there is no free-form variant on purpose. Pick the closest.

## 4. The `__config` jail

A plugin never reads process environment variables and never sees global
config. A manifest that requests `config_read` must also declare
`config_schema`; a schema without that permission is equally invalid. The
schema is Draft 2020-12, its root must be an object with a `properties` map and
`additionalProperties = false`, and every top-level property must explicitly
resolve to `string`, `boolean`, `integer`, `number`, `array`, or `object`.

The host resolves the section stored under the versioned config-entry key
derived from this instance's package, `tool` capability, and binding,
materializes it according to the package schema, validates the complete typed
object, and only then partitions it. Only the non-secret properties are merged
into `execute` under the reserved `__config` key:

- Any `__config` already present in the model-supplied arguments is deleted
  first. Spoofing is structurally impossible.
- Operator storage remains an encrypted string map. Store strings directly;
  encode booleans and numbers as JSON scalars (`"true"`, `"4"`, `"0.5"`) and
  arrays and objects as JSON (`'["secret-a","secret-b"]'`). The guest receives
  real JSON booleans, numbers, arrays, and objects, not those storage strings.
- A direct top-level string property marked `x-secret = true` is excluded from
  `__config`. Read it explicitly with the generated
  `zeroclaw::plugin::secrets::get` function. Nested markers, false/non-boolean
  markers, and secret non-string properties fail manifest admission.
- The host enables secret reads only while dispatching `execute`. Calls from
  component initialization or metadata exports return `unavailable` without
  resolving config. Public `__config` and secret reads during one execution use
  the same resolved config view.
- If `config_read` was requested but not effectively granted, the host resolves
  `{}` and validates it. This example's optional schema therefore causes the
  tool to omit `__config` and `#[serde(default)]` selects `RedactConfig::default`.
  A required schema fails closed instead of running without credentials.
- Unknown keys, invalid JSON encodings, wrong types, and schema constraint
  failures reject the plugin before its code runs. Operators currently set
  values under the installation-printed instance key through TOML or the
  generic `zeroclaw config set` path; those values encrypt at rest under the
  config's secret key. Schema-driven zerocode and gateway editors are future
  SDK/config-surface work.

For this tool the typed section has three optional keys: `replacement` is a
string, `redact_emails` is a boolean, and `patterns` is an array of strings.

## 5. The manifest

{{#include ../_snippets/plugin-manifest-fields.md}}

For this plugin: `name` and `version` matching what `plugin-info` reports,
`wasm_path` naming the component file you will ship next to it,
`capabilities` containing exactly `tool`, and `permissions` containing exactly
`config_read`. Add `http_client` only if your tool makes outbound HTTP calls.
The tool adapter implements `wasi:http`, but links it only after that grant is
validated; without both adapter support and the grant there is no HTTP surface.

The matching manifest contract for the typed `RedactConfig` is:

```toml
name = "my-redact-plugin"
version = "0.1.0"
wasm_path = "my_redact_plugin.wasm"
capabilities = ["tool"]
permissions = ["config_read"]

[config_schema]
"$schema" = "https://json-schema.org/draft/2020-12/schema"
type = "object"
additionalProperties = false

[config_schema.properties.replacement]
type = "string"
minLength = 1

[config_schema.properties.redact_emails]
type = "boolean"

[config_schema.properties.patterns]
type = "array"
items = { type = "string" }
```

These properties are optional, matching the guest's defaults. For a credential
that must exist, add its name to `required` in `[config_schema]`; a denied grant
or missing value will then prevent the component from starting.

Add `caller_identity` only if the tool needs to distinguish the executing
agent. The host strips any caller-supplied `__agent` and injects the effective
agent alias as a string only when this permission is granted and the host
knows the caller. Identity-dependent plugins should refuse the call if the
field is absent; do not fall back to model-supplied identity. This field does
not identify the user or their permissions, and is not available during
metadata discovery. It does not change which tools bounded delegates inherit.

Add `agent_dispatch` only if the tool needs to enqueue asynchronous wake turns
for configured agents: bind `wit/v0` with `features: ["plugins-wit-v0",
"plugins-wit-v0-dispatch"]` and call `zeroclaw::plugin::dispatch::wake`.
Declaring `agent_dispatch` seeds an empty instance row on install, and every
target still stays denied until an operator adds aliases (or `"*"`) to
`plugins.entries.<key>.dispatch_agents`. A dispatch-capable tool is available
only to unrestricted principals: non-admin RPC sessions do not receive it, even
when their tool selectors name it, because a wake does not carry the caller's
agent and tool restrictions into the target turn.

### Tools that call the network

Arguably the most common real-world tool shape is not a pure transform like
`redact` but a bridge to an external API: declare `http_client` in the
manifest, read credentials through the scoped secret service, and make an
outbound request. Mark the credential in the signed schema:

```toml
[config_schema]
required = ["api_key"]

[config_schema.properties.api_key]
type = "string"
minLength = 1
x-secret = true
```

The missing piece relative to this guide is an HTTP client that works inside a
component: `reqwest` and friends do not, because there is no socket surface,
only `wasi:http`. A client known to work against this host is
[`waki`](https://crates.io/crates/waki), which is blocking and therefore fits
`execute`'s synchronous signature directly. Add it gated to the component
target so your pure-logic modules stay natively testable:

```bash
cargo add waki --target 'cfg(target_family = "wasm")'
```

The shape of a call, inside `execute` after parsing public `__config`:

```rust
let api_key = zeroclaw::plugin::secrets::get("api_key")
    .map_err(|_| "api_key is unavailable".to_string())?;
let resp = waki::Client::new()
    .get("https://api.example.com/search")
    .query([("q", term.as_str())])
    .header("Authorization", format!("Bearer {api_key}"))
    .connect_timeout(std::time::Duration::from_secs(5))
    .send()
    .map_err(|e| format!("request failed: {e}"))?;
```

Two version facts that look like breakage but are not: waki vendors its own
wit-bindgen (0.34) alongside the 0.46 your world bindings use; the two
coexist, each generating its own bindings. And waki emits `wasi:http@0.2.4`
imports while the current toolchain baseline is `@0.2.6`; the host links
both without issue. Neither requires action.

One version fact that **is** breakage: the world you vendor must match the host's
exported world exactly. `wit/v0` is experimental and can gain a variant under the
same `@0.1.0` (for example, `memory-audit` is a case of the
`zeroclaw:plugin/logging` `plugin-action` enum). A component built against an
older copy may compile cleanly but fail during instantiation. The host preserves
the Wasmtime error chain and adds a conditional WIT-drift hint; inspect that
chain, then diff your vendored `wit/v0` against the WIT from the host revision
you run.

Remember the trust framing from the [overview](./index.md): `http_client` is
all-or-nothing. The sandbox does not bound where a granted plugin sends
data, so operators running `strict` signature policy are trusting your code,
not a URL allowlist.

## 6. Test the logic natively

Because `redact.rs` has no wasm dependency, plain `cargo test` covers it on
the host:

```rust
#[test]
fn empty_config_falls_back_to_defaults() {
    let cfg: RedactConfig = serde_json::from_str("{}").unwrap();
    let (out, n) = redact("mail me at a@b.example", &cfg);
    assert_eq!(n, 1);
    assert!(out.contains("[REDACTED]"));
}
```

Cover at minimum: the jail case (empty section), the configured case, and
clean pass-through of text with nothing to mask. Every behavior the glue
forwards should be provable here without a wasm toolchain in sight.

## 7. Build

{{#include ../_snippets/plugin-build-component.md}}

## 8. Install and verify

{{#include ../_snippets/plugin-install-layout.md}}

## 9. Run it

Ask the agent to use the tool:

```text
> redact this before you log it: key sk-live-abc123, mail ops@example.com
```

The model sees `redact` in its catalog with your schema, calls it, and the
host runs the component in a fresh store under the configured fuel and memory
limits. Plugin tools are not in the builtin read-only auto-approve set, so at
non-full autonomy the call surfaces the operator approval prompt like any
other privileged tool; anticipate that in your tool description rather than
being surprised by it. Your `log-record` events appear in the structured log
with the
[span attribution](../ops/observability.md#zeroclaw-attribution) of the host
call site.

Two operational constraints worth repeating from the
[plugins overview](./index.md):

- **Package and tool names must not conflict with a registered tool or an
  always-reserved name.**
  Registration refuses a conflict instead of letting one tool shadow another.
  If your package name (the manifest `name`) matches an already registered
  tool or an always-reserved name, the plugin is refused before its component
  is instantiated, and the host logs a `WARN` event with `error_key`
  `plugin_package_name_conflict` in
  its `attributes`. If the name your `name` export returns matches one, the
  tool is not registered, and the `error_key` is `plugin_tool_name_conflict`.
  A `name` export that contains `__` is never registered either: MCP tools use
  that separator (`<server>__<tool>`), and the `error_key` is
  `plugin_tool_name_reserved`.
  The names checked are the host's built-in tools, including ones the
  current tool selection leaves out, plus plugin tools accepted before yours.
  `mcp_resources` and `mcp_prompts` are always reserved, and
  `execute_pipeline` is reserved when `[pipeline] enabled = true`. The set
  depends on the host's build and config, so a name that loads on one host
  can be refused on another. A tool named like one a connected peripheral or
  a skill contributes is dropped later, when the agent's tools are assembled,
  with the same `plugin_tool_name_conflict` `error_key`. Pick names that are
  unique outright. The native session-prompt names `session_prompt_list`,
  `session_prompt_set`, and `session_prompt_delete` are always reserved, even
  when `channels.session_prompts_enabled = false`, so plugins cannot
  impersonate these sensitive operations. See
  [Tool name conflicts](../developing/how-plugins-work.md#tool-name-conflicts)
  for the operator view.
- **One tool per component.** The `tool-plugin` world exports a single `tool`
  interface. A toolbox is several plugin directories, one component each.

## Troubleshooting

| Symptom | Likely cause |
|---|---|
| `zeroclaw plugin install` fails with `does not load against this host` | The component was built against a WIT that differs from this host's `wit/v0` (a stale `configure` signature, a capability flag the host does not share), or for the wrong target (a core module or `wasm32-wasip1`). The install-time load check is the same instantiation the daemon runs at startup, so nothing was installed. Rebuild against the shipped WIT and reinstall; `--no-verify` installs it anyway, and the daemon will then skip it at startup with the same diagnostic. |
| Plugin missing from `zeroclaw plugin list` | Plugin system disabled; malformed manifest; `wasm_path` file missing; signature policy rejected it. The startup log carries the specific skip warning. |
| Present in `zeroclaw plugin list` but the tool never loads | `plugins.auto_discover` is `false` (the default). Auto-discovered tool and skill capabilities load only when `plugins.auto_discover = true`; `plugins.enabled = true` alone activates only explicitly-declared channels. Run `zeroclaw config set plugins.auto_discover true`. |
| Tool rejected during registration | Config validation or the metadata probe failed, the package or tool name conflicts with an already registered tool, or the tool name contains the MCP separator `__`. Check the log for the specific error: a name conflict carries `error_key` `plugin_package_name_conflict` or `plugin_tool_name_conflict`, a name containing `__` carries `plugin_tool_name_reserved`, and a probe failure usually means the component was built against mismatched WIT. |
| Tool never selected by the model | The description/schema do not tell the model when the tool applies. A tool that is missing from the model's catalog entirely is a loading problem instead; start with the rows above. |
| `__config` absent despite configured section | The effective scope denied `config_read`, the entry does not use the installation-printed full-instance key, the validated object is empty, or every validated property is marked secret. A `config_schema`/permission mismatch rejects the plugin instead. |
| `secrets.get` returns `not-found` | The property is missing or is not a direct top-level string marked `x-secret = true` in the admitted schema. |
| `secrets.get` returns `unavailable` | The call ran outside `execute`, config resolution failed, or the execution exhausted its fixed host-call budget. |
| Call fails or traps | Fuel, wall-clock, or memory ceiling hit. Raise `plugins.limits.call_fuel`, `plugins.limits.call_timeout_ms`, or `plugins.limits.max_memory_mb` as appropriate, or do less per call. |
| Load fails on a runtime-only host | You shipped `.wasm` to a host with no JIT; ship a version-matched `.cwasm` instead. |

## Next

- [Writing a channel plugin](./writing-a-channel-plugin.md) for the warm-store
  lifecycle, capability flags, and host-fed inbound.
- [Distributing plugins](./distributing-plugins.md) when this tool should
  leave your machine.

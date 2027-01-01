# Building the web dashboard

The web dashboard at `web/` is a Vite + React + TypeScript app. Its TypeScript API client is generated from the gateway's runtime OpenAPI spec, not hand-written.

## Quickstart

<div class="os-tabs-src">

#### sh

```sh
cargo web build         # production bundle into web/dist/
cargo web dev           # vite dev server with HMR
cargo web check         # typecheck only (gen-api + tsc -b)
cargo web gen-api       # regenerate web/src/lib/api-generated.ts
cargo web install       # npm ci --ignore-scripts in web/
```

</div>

`cargo web` is an alias for `cargo run -p xtask --bin web --` (defined in the cargo config). Every subcommand auto-runs `npm ci --ignore-scripts` if `web/node_modules/` is missing or older than `web/package-lock.json`. It installs exactly what the lockfile pins and runs no dependency install scripts. After editing `web/package.json`, run `npm install --ignore-scripts` in `web/` to update the lockfile; `npm ci` refuses a lockfile that does not match `package.json`.

## What gets generated

| Path                            | Generator                | Tracked?   |
| ------------------------------- | ------------------------ | ---------- |
| `web/src/lib/api-generated.ts`  | `cargo web gen-api`      | gitignored |
| `target/openapi.json`           | `cargo web gen-api`      | gitignored |
| `web/dist/`                     | `cargo web build`        | gitignored |

`cargo web gen-api` renders the OpenAPI spec in-process from `zeroclaw_gateway::openapi::build_spec()`, writes it to `target/openapi.json`, and feeds that file to `openapi-typescript`. The same `build_spec()` serves `/api/openapi.json` at runtime, so `build_spec()` is the single contract source and the generated files are rebuilt on demand.

## Editing flow

1. Change a gateway handler or schema in `crates/zeroclaw-gateway/`.
2. Run `cargo web check`: `gen-api` regenerates `api-generated.ts` from the new spec, then `tsc -b` typechecks the dashboard against it. Any consumer that relies on a now-removed field fails to compile.
3. Update consumers in `web/src/` to match.
4. `cargo web build` for the final bundle.

## Shared styles

Use the existing Tailwind theme tokens and shared controls before adding new
styles. Reuse the `loading-ring` and `error-panel` utilities in
`web/src/index.css` for themed loading rings and standard error panels; keep
size, spacing, layout, and accessibility attributes with the calling component.
Extract a shared utility when multiple components need the same styling rather
than copying the declarations. Reserve inline styles for values that are
actually dynamic.

## Logic tests

Tests for plain functions sit next to the code they cover and end in `.logic.test.ts`. `npm run test:logic` runs every such file under `src/` with Node's test runner, so a new one runs without being added to `package.json`. A `.logic.test.ts` file, and every module it imports, must therefore load under plain Node with type stripping:

- import other modules at runtime by relative path, with the `.ts` extension (`import type` statements are erased);
- use the `@/` alias only in `import type` statements;
- avoid JSX and TypeScript syntax that type stripping can't remove, such as enums and constructor parameter properties.

Tests that need the alias at runtime, JSX, or a DOM stub use another name and run under `jiti`, listed explicitly in a `test:*` script. CI runs `npm run test:logic` in the Web Permission Tests job, with most of the dashboard's other test scripts.

## CI and release builds

The required CI gate runs `cargo web check` when the dashboard, its toolchain, the Rust crates that own the exported schemas (`zeroclaw-config`, `zeroclaw-gateway`, `zeroclaw-runtime`, and `zeroclaw-sop-graph`), the `xtask` generator, workspace manifests, or this workflow changes. This regenerates the ignored TypeScript client and typechecks the dashboard without producing a bundle. The Rust lint/build/test jobs still use a `web/dist/.gitkeep` placeholder so the gateway crate can compile without the bundle. Producing a release artifact that includes the dashboard is a separate step:

<div class="os-tabs-src">

#### sh

```sh
cargo web build
cargo build --release --features gateway
```

</div>

The gateway loads `web/dist/` from the filesystem at runtime via `static_files.rs`, so the Rust compile and the web build are decoupled. Ship the populated `web/dist/` alongside the binary for installs that should serve the dashboard.

## Nix builds

`nix/web.nix` exposes `packages.zeroclaw-web` (the `dist/` bundle at
`$out/share/zeroclaw-web/`) and `packages.zeroclaw-openapi-spec` (the
hermetic spec dump). The chain is split so each sandbox stays single-language:

1. `zeroclaw-openapi-spec` builds `cargo xtask web` and runs
   `web spec-dump --out $out`: pure Rust, no npm. `api-generated.ts` is
   deliberately *not* produced here.
2. `zeroclaw-web` (`buildNpmPackage`, Node 24 per `.nvmrc`) copies the dumped
   helpers into `src/lib/`, derives `api-generated.ts` from `openapi.json`
   with the vendored `openapi-typescript`, then runs the standard
   `npm run build`.

```sh
nix build .#zeroclaw-web
nix build .#zeroclaw-openapi-spec
```

The NixOS module (`nix/module.nix`, `webUiPackage` option) points
`gateway.web_dist_dir` at the bundle; see `nix/README.md`.

## Required tools

| Tool   | Install                                |
| ------ | -------------------------------------- |
| `npm`  | <https://nodejs.org/> or `nvm install && nvm use` from the repo root |
| `cargo`| <https://rustup.rs>                    |

The repo root `.nvmrc` pins the Node major version used by release web builds.
Use it for local dashboard work so `npm install`, `cargo web check`, and
manual release builds all run against the same Node line.

`cargo web` fails fast with an install hint if `npm` is missing.

## Supported browsers (minimum)

The dashboard targets evergreen browsers with support for both `color-mix()`
and `structuredClone()`.

- Chrome 111+
- Edge 111+
- Firefox 113+
- Safari 16.2+

## Browser voice controls

An OIDC session needs `features.config` to open **Config → Other → Browser
Voice and Audio**. Enabling browser voice and using its chat controls requires
both `features.config` and `features.chat`. A Chat-only session cannot open the
settings page or enable the OIDC voice controls. Preferences remain in the
browser profile under a SHA-256 digest of the verified account ID. The browser's
microphone permission and the gateway's existing permissions for chat and
global settings still apply.

When the dashboard requires sign-in again, local capture, narration and voice
previews stop. Pending voice work is discarded; the existing message draft and
saved preferences remain. Signing in again as the same account makes those
preferences available without restarting old audio. Preferences persist in this
browser profile across sign-out and UI rollback. Reverting the UI does not erase
them; clear this dashboard origin's site data to remove its locally saved data.

Paired browsers can open **Config → Other → Browser Voice and Audio** to enable microphone and
speaker controls in chat. Preferences live in the gateway's `devices.db`, on the
existing paired-device record, and survive page reloads and gateway restarts.
`GET` and `PUT /api/devices/me/voice` resolve that record from the authenticated
paired bearer token; the own-device route cannot choose a different device ID. The device selector
uses `GET/PUT /api/devices/{id}/voice` under the same operator authorization as
listing/revoking devices. A `PUT` changes only the fields in its body; fields left
out keep their saved values, so a settings screen that has not reloaded cannot
revert a change made from another computer. The selected record is distinct from the calling
browser: chat controls always load their own paired record. Revoking
or rotating a device removes its preferences along with the existing device
record. Cookie-only OIDC sessions and unpaired access do not have a paired-device
identity and cannot use the own-device preference API. Administrator sessions
may manage registered devices through the operator routes; non-administrators
are refused. The selector shows each record’s saved voice; choosing/sampling
available OS voices is performed in that device’s own browser.

Within one dashboard page, split chat panes and the settings preview share
browser-audio ownership. Manual microphone, speaker and preview clicks show a busy message while
another pane owns audio; click again after it ends. Only continuous narration
keeps replies pending and retries after capture or playback ends. Capture end
or cancellation releases that ownership. Other browser tabs and applications
are outside this page-local coordination.

Dictation defaults to on-device recognition. It requires HTTPS (or localhost),
a compatible browser, microphone permission, and an available language pack.
Downloading a pack requires an explicit action. An unavailable local recognizer
never silently falls back to a network service. Users can explicitly choose the
browser-service mode, which may send microphone audio to the browser provider.
The gateway does not receive microphone audio; final transcriptions enter the
message draft. By default, 15 seconds of silence after recognized speech sends
that draft automatically. The shared timeout is adjustable in Browser voice and
audio settings; set it to `0` for manual-only sending. Click the microphone again
to stop dictation and review the draft, or use Send to submit it manually.
Stopping dictation manually cancels its pending automatic send, and so does typing
in the message box: an edited draft waits for Send. Empty capture is
never submitted, and hiding or leaving the conversation cancels capture.

Reading uses a voice reported by the browser. The selector identifies local and
online voices; availability can change with the OS or browser. No particular
voice or gender is guaranteed. Click the speaker to read the latest assistant
reply or stop active reading. Hold it to enable continuous reading; click again
to disable it. Shift+Enter on the focused speaker toggles continuous reading.
This chat-scoped override does not alter the saved automatic-reading default.
Automatic reading excludes historical hydration, tool output, and reasoning.
Capture and playback stop when their chat closes, changes session, or becomes
hidden. Permissions Policy allows microphone and on-device speech recognition
only for the gateway origin; user microphone consent remains required.

History materialized into chat bubbles is marked at the hydration boundary, so
reconnection cannot make regenerated message IDs look like new live answers.
Returning to a browser tab/window reloads voice preferences from the gateway;
controls remain inactive until that read succeeds. Other tabs also receive an
invalidation-only BroadcastChannel notification and fetch their own record.
No browser preference store
or cross-tab copy becomes an additional source of truth. Device-registry schema
and I/O failures are returned to gateway startup with context instead of panicking.

## Prompt in the chat URL

A link to an agent's chat can carry a prompt in a `q` parameter:

```text
http://127.0.0.1:42617/agent/<alias>?q=<text>
```

Opening it puts the text in the message box, with the caret after it. Nothing is
sent until you press Enter or click Send, so a link can fill the box but cannot
make the agent act. Dictation's automatic send after a silence waits for that
too: while the link's text is in the box, what you dictate is added after it,
and both are sent when you press Enter. Once you delete or rewrite the link's
text, or send it, dictation sends on its own again. If the box already held an
unsent draft, the link's text goes above it, and Enter sends both. Once the
text is in the box, `q` is removed from the address bar, and a reload does not
add it again.

This form uses the conversation in the agent's selected or first open tab. If
the agent has no open tab, the link resumes the conversation you last used with
that agent in this browser. On the dashboard's home page, `q` stays the search
filter.

Use `/agent/<alias>/new` to start an empty conversation, or add `?q=<text>` to
fill its message box. The link reuses the agent's open tab when there is one.
The earlier conversation stays in the Conversations menu, and any running turn
continues on the gateway. When the gateway does not store conversations, the
link uses the current conversation. Once the link is handled, the address drops
`/new` and `q` so reloading resumes the conversation on screen.

Add the dashboard as a custom search engine with `%s` where your browser puts
the query.

```text
http://127.0.0.1:42617/agent/<alias>/new?q=%s
```

Give it a keyword such as `zc`. Typing `zc` and a question in the address bar
then opens a fresh chat with the question ready to send.

The prompt is part of the URL the browser requests. It can stay in the browser's
history, and a reverse proxy in front of the gateway can log it.

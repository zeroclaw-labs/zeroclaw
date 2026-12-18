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

## Workspace navigation

**Classic** is the default layout, including when the browser has no saved
layout or cannot read it. It keeps Dashboard at `/`, the full desktop navigation
rail and mobile drawer, chat tabs, and the SOP collection, read-only view, and
editor routes. Existing `/system`, `/memory`, and configuration bookmarks remain
available.

Choose **Focused** explicitly in **Appearance > Workspace layout** or the optional
layout choice in Quickstart. The same choice is reversible and local to this
browser, independent of color themes. Missing layout storage never triggers
setup: the gateway's Quickstart state and agents still determine first run.
Switching layouts preserves mounted conversations, approvals, helpers, and SOP
drafts. A Classic SOP view displays the saved definition; choose Edit to return
to an unsaved draft. Sessions and runtime configuration keep their existing owners.

In Focused, Home (`/`) summarizes ready agents, active work, recorded daily model spend,
and system health, followed by recent sessions and SOP activity. The main
workspaces have short descriptions, and an expandable feature directory keeps
supporting tools discoverable. These read-only views use existing gateway and
runtime APIs; unavailable data is shown as unknown rather than zero.

**Agent**, **Code**, **S.O.P**, and **Admin** form a centered switcher in the persistent
header, including on Home. The page scrolls below it. Focused has no global
navigation rail; Classic retains the full rail and mobile drawer. Search, appearance, language, and sign-out remain available
from the header. **Operator Dark/Light** use the same default palette and cyan
accent behavior as `master`. They apply when no appearance preference is saved.
The softer graphite/teal and ivory/green palettes remain available as
**Calm Dark/Light** under **Appearance > Themes**. Switching appearance modes
keeps these dark/light pairs together. Calm uses contrasting primary-button text;
other palettes retain the button text and accent behavior from `master`.

Admin (`/admin`) collects dashboards for system health, spending, channels,
memory, sessions, workflow runs, logs, and diagnostics, plus agent/resource
management and advanced tools. Its searchable directory uses the shared
navigation catalogue. Quick settings resolve available sections and labels from
the gateway's configuration catalogue and open the existing floating editor.
Searching the directory includes all available settings sections; Cmd/Ctrl+K on
Admin searches configuration fields. Admin remains selected on management and
operational routes, while workflow run details belong to S.O.P. This is a
navigation grouping, not a new permission role or authentication boundary.

Agent resumes the browser's last active agent conversation. Its sidebar switches
between configured agents while open conversations stay connected. The active
agent's settings button opens its existing schema-driven editor in a modal.
Code restores the last selected code session, falling back to the newest eligible
session when that selection no longer exists. Its sidebar lists previous code
sessions, and a collapsible workspace file preview sits beneath the conversation.

**Cmd+K / Ctrl+K** opens search scoped to the current feature. The persistent
header shows a **Search settings** button with both shortcuts at every screen
width; on narrower screens it occupies a second row below the workspace switcher.
Agent and Code search include the active agent's schema-declared provider and
profile references;
"Search everything" expands to all features, history, and settings. Selecting a
field opens a focused editor without changing the workspace URL or connection.
"All related settings" opens the owning form. Edits use the existing config draft
store, gateway validation, save operations, and reload indicators. Shared profile
and provider forms identify their owner because changes affect all agents using
them. Search never indexes secret values.

The SOP workspace centers manual authoring on a full-height node canvas, with
zoom, fit, drag, and wiring controls. The searchable library on the left can be
hidden. One toggleable panel on the right contains **Runs**, **Node**, and
**Agent** tabs. Selecting a node opens its inspector; SOP settings and triggers
use the same panel. The palette creates agent tasks, planned tool actions,
conditional branches, and approval checkpoints. Deterministic workflows also
offer a bounded wait capability. These are presets for existing runtime step
fields, not new execution kinds.

New SOPs open the helper with a **Start blank** option. Each sent helper message
includes the current draft as inspectable context. A complete JSON proposal can
be validated by the gateway and applied to the draft; saving remains explicit.
The helper uses an ordinary configured Code agent and its existing permissions.
Opening it alone does not call a model. Editors and opened helpers remain
mounted while switching SOPs or workspaces, including when a new SOP is saved.
Pending assistant approvals link back to the owning SOP.

Fields, graph edits, applied proposals, and **Advanced / Source** share one
local draft. Per-SOP session-storage recovery keeps unsaved edits in the browser
tab; it is not a shared definition store. Source changes must be applied or
reset before other edits or saving. Saving reloads the backend-normalized
step numbers and bindings. **Reset to saved** restores the persisted definition.

**Run** displays the current saved graph with the existing live overlay. The
Runs tab switches between active runs across SOPs and recent runs for the
selected SOP, and can start a saved workflow with a manual trigger. The Node
tab inspects captured tool arguments, results, and errors. Existing approval,
deny, and safe-stop controls use the gateway's decision APIs; an accepted stop
remains visible while the current step drains. Run selection preserves the
editor draft and rejects late updates from a previously selected run.

The current backend does not bind a run to an immutable definition revision,
so the canvas labels its use of the current saved definition. Deferred work
beyond v1 has no milestone: [persistent SOP managers and conversations][sop-manager],
[run-definition revisions][sop-revisions], [helper authority and live adaptation][sop-authority],
[reviewable gate artifacts and supported decisions][sop-approval],
[shared named groups][sop-groups], and [child-SOP composition][sop-nested].

[sop-manager]: https://github.com/zeroclaw-labs/zeroclaw/issues/11546
[sop-revisions]: https://github.com/zeroclaw-labs/zeroclaw/issues/11547
[sop-authority]: https://github.com/zeroclaw-labs/zeroclaw/issues/11548
[sop-approval]: https://github.com/zeroclaw-labs/zeroclaw/issues/11549
[sop-groups]: https://github.com/zeroclaw-labs/zeroclaw/issues/11550
[sop-nested]: https://github.com/zeroclaw-labs/zeroclaw/issues/11551

The Code workspace uses the daemon's zerocode RPC dispatcher through the paired
`/ws/code` bridge. It supports session history, streaming output, approvals,
choice questions, cancellation, and read-only file previews. Agents edit files
through their runtime tools and existing permission checks. You can switch
between Code chats while turns run. The sidebar marks chats that need a
decision, and each turn's tool steps collapse into an Activity section after
it finishes.

On desktop, resize the Code sidebar and the optional Files drawer by dragging
their separators or focusing them and pressing the arrow keys. The browser
remembers the open panels and their widths. On narrow screens the panels open
over the conversation.

Press **Esc** from the composer to focus the transcript. **j/k** scrolls the
conversation. Press **Esc** again to focus the workspace. **h/l** moves between
Agent, Code, and SOP, and **j/k** selects a row in the current section. A subtle
outline marks the active area. **i** returns focus to the composer.

Hold **Shift** until the hints appear, then press the displayed letters. This
works from the composer as well. A quick shifted letter still types a capital.
**Shift+M**, **Shift+R**, and **Shift+F** open the Code model picker, reasoning
picker, and Files drawer when available. **Cmd+Enter / Ctrl+Enter** sends a prompt.

Model choices are drawn from the daemon's configured providers and routes.
The daemon reports the supported reasoning levels for the selected model.
A setting picked during a turn takes effect before the next turn. The
controls edit the current Code session. Refreshing or closing the browser
disconnects the client. On reconnect, Code reads the daemon's current state
and transcript before enabling turn actions.

Availability comes from `GET /api/workspace`. Empty or unavailable workspaces
provide setup or reconnect paths. Operational metrics remain at `/system`, and
existing `/?tab=...` bookmarks still work. The Tauri wrapper loads this same web
application; this change adds no native commands or filesystem permissions.

### Browser verification

`web/scripts/workspace-smoke.cjs` exercises the real web renderer with synthetic
HTTP and RPC fixtures. It covers the workspace entries, modal settings search
and focus, approvals across page changes, stale turn events, resumed task
recovery, unavailable capabilities, mobile layout, and light mode. It writes
screenshots to `/tmp/zeroclaw-workspace-evidence` by default.
`web/scripts/code-keyboard-smoke.cjs` covers navigation and Shift hints,
simultaneous Code chats, session-scoped approvals, queued settings,
saved panel sizes, and transport recovery.

Start Vite on port 5178, then run the script with an existing Playwright module
and Chrome installation. `PLAYWRIGHT_MODULE` can be an absolute path to that
module; when omitted, Node resolves `playwright` normally. `WEB_SMOKE_URL` and
`WEB_SMOKE_OUTPUT` override the server URL and screenshot directory.

```sh
node web/scripts/workspace-smoke.cjs
```

`web/scripts/sop-workspace-smoke.cjs` exercises SOP draft recovery, explicit save
and reset, gateway validation failures, zoomed node movement and undo, quick run
switching, approvals, accepted cancellation during a refresh outage, helper
proposals, and helper-session retention on first save. It checks keyboard tabs
and 390px/320px layouts with synthetic HTTP/RPC fixtures and writes screenshots
to `/tmp/zeroclaw-sop-evidence`. Start Vite on port 5179 and use the same environment
overrides as the workspace script:

```sh
node web/scripts/sop-workspace-smoke.cjs
```

These fixtures verify browser behavior without model calls. The gateway's
`code::tests` separately exercise real authentication, HTTP/WebSocket upgrade,
local IPC, the runtime dispatcher, and session history in an isolated install.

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
Stopping dictation manually cancels its pending automatic send. Empty capture is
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

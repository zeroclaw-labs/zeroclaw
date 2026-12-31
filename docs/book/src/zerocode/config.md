# Config pane

zerocode's **Config** pane configures a running ZeroClaw. Each setting has a typed control, validation, and an inline explanation. A successful save persists the change, while application to running components depends on the setting and target. Open Config from any zerocode session to edit settings.

Settings still persist to your config, and the docs
describe the relevant fields so you can see exactly what a given control writes. Read
those descriptions as the persisted result, not as an
instruction to open the file in an editor. Hand editing is a fallback for
headless hosts and scripted provisioning, where the docs call it out
explicitly.

## Save and cancel drafts

The editor shows your current Save and Cancel shortcuts and whether edits are pending. Save works for text, choices, arrays, personality files, and Skills. Enter also saves text and choices; in multiline editors it inserts a newline. Cancel discards the current edit without saving. In a filtered choice list, Cancel clears the filter first.

Switching to another pane parks your draft. Navigation that would replace a pending draft asks you to stay or discard it. Failed saves keep the draft for retry. Saving an inline personality file keeps its content open for further edits.

Before opening an external personality or Skills editor, Config explains that a successful editor exit imports and saves changed content. You can cancel before launch and continue in the inline editor.

## Rename provider aliases

Model, TTS, and transcription provider aliases can be renamed from Config. Select the alias in its provider family's alias list, or open the alias's settings, and press `e`; the configured `rename_alias` action can replace that key. The editor opens with the current name in it: replace it with the new name and press Enter to review. The confirmation shows the alias's map path with the old and new names, and a second Enter applies the rename. Escape cancels without changing settings; a rename started from the alias's settings returns to the same tab and field.

The daemon performs the rename and updates the references to the alias that the rename covers. That is not every setting that can name a provider: `multimodal.vision_model_provider`, for one, keeps the old name, so check such settings afterwards. The confirmation does not list which settings refer to it. On success, Config reloads the list and selects the new name, showing any warnings the daemon returned. If the daemon answers that nothing was renamed, the editor stays open. A rename the daemon rejects as invalid, such as a name already in use, or does not support at all, stays open for editing. Any other failure counts as an unknown outcome, including a lost reply and a rename refused for lack of permission: Config reports that, closes the editor, and reloads the aliases; check the current names before renaming again. In Config, rename covers these three provider categories only.

## Delete entries and reset fields

By default, `x` opens a deletion confirmation for the selected alias or Costs entry. The `d` shortcut opens a reset confirmation for an optional field or a secret-map entry. It no longer deletes Costs entries. Rebound shortcuts appear in the pane's help and footer. Fields that cannot be cleared have no reset footer hint; pressing `d` shows a message to edit the value instead.

The confirmation shows the captured target before any mutation. Reset removes the configured value; defaults or environment overrides can still determine the effective value. Press Enter after the dialog appears to confirm, or Escape to cancel. Input buffered before the first dialog frame is discarded. The result panel also requires a fresh Enter after it appears, so a double Enter cannot skip a cleanup warning. Use the navigation keys or mouse wheel to scroll either panel. A click closes the panel.

The current daemon exposes deletion previews through the gateway HTTP API, but not through Config RPC. Deletion therefore shows the unavailable-preview notice, and the daemon checks the mutation when confirmed. Preview blockers and reference cleanup details require a daemon that supports `config/delete-plan` over RPC. An agent deletion reports cleanup it could not finish in the response's `owned_state.warnings`, and the result panel shows those warnings. The affected state is kept, and running `zeroclaw agents delete <alias> --yes` again retries that cleanup after the alias has left the list. Preview support, and warnings outside `owned_state`, are forward compatibility with #11172.

The new confirmation messages use English fallback in `es`, `fr`, `ja`, and `zh-CN`. Translations are deferred to a focused `cargo fluent fill --catalog zerocode` pass, as described in [Localization catalog lifecycle](../architecture/localization-catalog-lifecycle.md). The message for an unavailable field reset is translated in all five catalogs.

## Keybinding modifiers

Keybindings use canonical modifier names: `control` is literal Control, `primary` is Command on macOS and Control elsewhere, and `super` is literal Super/Command. For example, `control+c`, `primary+r`, and `alt+shift+up` are portable persisted values. Older `ctrl+...` values are migrated once when the config loads and rewritten to the corresponding canonical spelling.

## Why the pane over the file

- **Validation.** Controls reject malformed values before they reach the
  daemon, so a typo cannot leave the config in a state that fails to load.
- **Discoverability.** Every setting carries an inline description, so you do
  not have to cross-reference the config reference to know what a field does.
- **Application feedback.** Saved changes show acknowledged application results for the affected running targets when the daemon supports them. Other settings require an explicit reload.
- **Registry-backed lists.** Provider, channel, model, and theme choices come
  from the backend registry, so the options you see are exactly the ones this
  build supports.

## Field labels and full details

Config field rows use readable labels and keep long values to a one-line preview. Open Help while a field is selected to read its exact configuration path, complete description, and current value. The help view scrolls, including long array values and paths. Filtering matches the relative configuration path or the full readable label, ignoring case.

An unset field is shown as `<unset>`, secret values remain hidden, and environment overrides are marked. Unit and default explanations come from the field description. A current value does not establish whether you explicitly configured it or inherited a default.

## Saved and applied changes

After a daemon Config edit succeeds, the application summary keeps the saved property and its revision separate from the running targets' outcomes. Press `s` outside an editor or search field to open application status. Use Up/Down or Page Up/Page Down to scroll and Escape to return. The configured `application_status` action can replace the default shortcut.

Each result shows canonical path components, its revision, and the daemon or session instance it describes. A session can report **Applied live** while the daemon still reports **Reload required** for the same change. **Pending** means the target has not acknowledged the update; **Rejected** means the attempted target did not accept it. Schema capability and a successful save alone do not establish application.

A missing receipt, unsupported status API, failed read, replacement daemon epoch, or missing result displays **Application status unavailable**. The daemon retains a bounded set of observed changes, not a complete inventory or persistent history. Truncation and absent records never imply success. Results for an unrelated older edit retain their actual revision; results from another writer's later edit cannot acknowledge your save. Alias operations routed through separate lifecycle methods may have no save receipt and remain unavailable for exact-save feedback.

Application status refreshes while Config is visible. Leaving Config or losing the connection invalidates its cached application view. Reload continues through the existing explicit reload action and confirmation; reading status does not trigger it. Local ZeroCode settings, personality files and skill files keep their own save feedback because they do not share the daemon configuration application ledger.

## Local UI settings (`zerocode-config.toml`)

Some settings describe how *zerocode itself* draws its panes rather than how the
daemon behaves. Those live in zerocode's own file,
`<config-dir>/zerocode-config.toml`, and are edited from zerocode's **Config**
pane.

The TodoWrite tracker is one of them. It is a display-only concern: the daemon
just emits plan updates, and over ACP the client controls formatting entirely,
so it is owned by zerocode:

```toml
[todotracker]
enabled = true           # master switch; when false the tracker never renders
enabled_at_start = false # visible at launch, before the first plan arrives
location = "right"       # "bottom", "left", or "right"
width = 32               # side-panel target column width (left/right)
max_height = 5           # bottom-strip maximum height in rows
```

The shell-level agent sidebar is stored in the same file. The default section
is serialized explicitly so environment overrides have a schema node to
target:

```toml
[sidebar]
visible = true # show the agent/session sidebar at launch
width = 24     # target width in terminal columns
```

zerocode reopens the sessions that were open when it last quit, in the same
order and with the same session focused, on the pane you left. The list is kept
per daemon under `<config-dir>/open-sessions/`, and holds only session ids and
agent aliases; transcripts stay with the daemon. Only Code sessions are pruned
against the daemon's session list, with a notice for skipped sessions. Chat
listings can be incomplete, so saved Chat sessions are checked against their
stored transcripts instead. A Chat session with no stored history, for example
one deleted while zerocode was closed, is skipped with the same notice.
Queued messages and unsent drafts are not saved, and a turn that was running
when zerocode quit is not resumed or rerun.
Each zerocode window on a daemon keeps its own list. A second window starts
empty the first time; close it and open it again while the first is still
running, and it reopens the sessions the second window had. A session another
running window has open is not reopened twice, because two windows on one live
session can cancel each other's turns.

This applies to local daemon connections. A remote (`--connect`) window does not
save or reopen its list: the daemon admits a remote resume only from the client
identity that owns the session, and a relaunched window has a new one.

```toml
[sidebar]
restore_sessions = true # reopen last launch's sessions (default)
```

Run `zerocode --fresh` to start one launch with an empty sidebar. That launch
still saves its own list, so the next ordinary launch reopens what it had open.

Press `Ctrl+B` to show or hide the sidebar. Quickstart remains reachable from
the keyboard mode bar and also appears as a sidebar launcher, including at
narrow terminal widths. When the dock's configured width would leave the
conversation less than 40 columns, the dock folds itself for the frame instead
of squeezing the pane; the preference is kept and it comes back when the
terminal grows again. Selecting an existing agent from the
sidebar starts a new Chat or Code session without replacing the other sessions
already tracked by that pane.

Each Chat or Code pane tracks at most eight sessions by default, including its focused session, background sessions, and retained reconnect entries. Headless and scripted setups can raise or lower that client-side bound in `zerocode-config.toml`; this field is not yet exposed as a Config-pane control:

```toml
[sessions]
max_tracked_per_pane = 8 # valid range: 1 through 32
```

This is a ZeroCode memory and background-work bound, not daemon capacity. The daemon's ACP and WSS session limits are enforced independently, so increasing this value cannot exceed a lower server-side limit.

ZeroCode resolves this setting at startup, so file changes take effect after restarting ZeroCode; reconnects within the same run keep the original value.

TodoWrite values are re-read at every session boundary, so an edit made in the
Config pane applies to the next session you start, restart, or switch to, with
no zerocode restart needed.

### Environment overrides

Any field can be overridden for a single run with a `ZEROCODE_` variable. The
spelling is the prefix followed by the lowercase config path, with `.` written
as `__`:

```sh
ZEROCODE_todotracker__enabled=false zerocode
ZEROCODE_todotracker__location=bottom zerocode
ZEROCODE_sidebar__visible=false zerocode
ZEROCODE_sessions__max_tracked_per_pane=12 zerocode
```

These overrides are process-transient: they affect the running instance only and
are never written back to `zerocode-config.toml`. Saving an unrelated field in
the Config pane will not bake an env-injected value into the file.

### Upgrading from a daemon-owned `[todotracker]`

Before this setting moved, `[todotracker]` was a section of the *daemon's*
`config.toml`. If you set it there, copy the values across:

1. Open your daemon `config.toml` and note the `[todotracker]` values.
2. Put the same block into `<config-dir>/zerocode-config.toml` (shown above), or
   set them from **Config → Todo tracker**.
3. Delete the `[todotracker]` section from the daemon `config.toml`.

Existing `ZEROCLAW_todotracker__*` environment variables do **not** need to be
removed before upgrading: the five recognized fields (`enabled`,
`enabled_at_start`, `location`, `width`, `max_height`) are accepted and ignored
by the daemon so a previously working deployment still starts. They no longer
have any effect, so move them to the `ZEROCODE_` spelling above.

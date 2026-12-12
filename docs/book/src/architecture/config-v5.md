# Configuration V5 boundary

V4 was released with ZeroClaw 0.9.0 and is frozen. Its fixture and
`zeroclaw config generate 4` output remain unchanged. Connections, capability
models, presets and the fallback graph are V5 configuration.

The V4 → V5 migration converts legacy profiles and route-owned model settings
into independently named connections and models. Earlier V1–V3 inputs first
run the existing migrations through V4, then the same V5 conversion.
Runtime consumers resolve canonical references and never project old profiles.

Use `zeroclaw config migrate` to persist V5. Loading also admits older input
through the migration boundary, while offline edits, including the
`model_routing_config` agent tool, require the current V5 file. Versioned
backups preserve the old file; rollback to a V4 binary requires its
pre-upgrade configuration backup.

Check the end of the migrated file for comments from settings that moved
or disappeared. For example, a note on a V4 profile could refer to either
its new connection or its model. Migration keeps these notes together so
you can place them beside the relevant V5 settings.

## Change one agent's default

With the supervised daemon running, choose an exact chat model key from the
registry. For an agent named `research` and a configured model named
`chat.local`, run `zeroclaw config set agents.research.model_provider chat.local`.
The CLI routes the edit to the daemon's `config/set` handler.

An active RPC turn finishes with its current provider, including replies to
tools and retries. The session can accept the replacement while the turn
streams. Its `config/status` record for the saved revision stays `pending`
until the agent installs the binding. An `applied_live` record means the
session can use that binding on the next turn. An explicit selection in the
session takes precedence over its agent's default. Check the session's own
record when the daemon also reports a queued reload for other consumers.

Repeating the same edit while the turn runs keeps the original pending
acknowledgement. If a tool switches the session to an explicit model during
that turn, the pending default ceases to apply to that session. If the editor
removes an explicitly selected model, choose an existing model with
`/model-provider` in ZeroCode before sending another prompt.

The Web editor saves a changed connection for reload. Existing RPC sessions
can keep using the installed connection. A new binding that needs the
replacement, including through a fallback, is refused before it can send a
request. Reload the daemon, restore the original connection in the Web
editor, or select a model on another connection. A successful registry edit
through RPC can instead refresh idle sessions. A busy registry write can
return `SESSION_BUSY` before anything is saved.

This handoff covers a direct agent-default edit. A change to a shared
connection, a route, or several fields together can still require an idle
session or a full reload. A hand edit to the file takes effect on the next
load or reload. If the on-disk agent selection, model registry or hint
routes have changed outside the daemon, reconcile the edits and reload
before retrying. See [application status](./config-lifecycle.md#application-status).

## Restore a V4 installation

Before upgrading, keep the old binary and a private copy of the config.
Record the path of the versioned backup created on the first rewrite,
normally `config.toml.v4.backup`. If a backup already exists, use the path
reported for this migration. To downgrade, stop the new daemon, preserve
the V5 file separately, restore the V4 backup as `config.toml` with its
owner-only permissions, and start the V4 binary. Reapply any later edits
using V4 profile names. Clear or reselect any session overrides that only
exist in V5. See [rollback and repair](./config-lifecycle.md#rollback-and-repair).

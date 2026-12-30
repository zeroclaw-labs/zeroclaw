cli-about = The fastest, smallest AI assistant.
cli-no-command-provided = No command provided.
cli-try-quickstart = Try `zeroclaw quickstart` to create your first agent.

cli-tool-file-read-directory = Cannot read a directory as a file. Specify a file path.
cli-tool-file-read-failed = Failed to read file: {$error}

cli-quickstart-about = Create your first agent end-to-end
cli-agent-about = Start the AI agent loop
cli-gateway-about = Manage the gateway server (webhooks, websockets)
cli-acp-about = Start the ACP server (JSON-RPC 2.0 over stdio)
cli-daemon-about = Start the long-running autonomous daemon
cli-service-about = Manage OS service lifecycle (launchd/systemd user service)
cli-doctor-about = Run diagnostics for daemon/scheduler/channel freshness
cli-status-about = Show system status (full details)
cli-status-format-local-health = Output format: "exit-code" exits 0 when the local daemon answers health with daemon status "ok", and 1 otherwise.
cli-estop-about = Emergency stop (not enforced: every form of this command refuses to run)
cli-cron-about = Configure and manage scheduled tasks
cli-models-about = Manage provider model catalogs
cli-providers-about = List supported AI providers
cli-channel-about = Manage communication channels
cli-integrations-about = Browse 50+ integrations
cli-integrations-unknown = Unknown integration: {$name}. Check README for supported integrations or run {$quickstart} to configure a model provider, then {$channel_config} for channels.
cli-integrations-category-heading = Category
cli-integrations-category-chat = Chat Providers
cli-integrations-category-ai-model = AI Models
cli-integrations-category-tools-automation = Tools & Automation
cli-integrations-category-platform = Platforms
cli-integrations-status-heading = Status
cli-integrations-status-active = Active
cli-integrations-status-available = Available
cli-integrations-setup-heading = Setup
cli-integrations-setup-macos-heading = Setup (macOS only)
cli-integrations-builtin-heading = Built-in
cli-integrations-chat-telegram-prepare = Message {$botfather} on {$channel} to create a bot and obtain its token.
cli-integrations-chat-discord-prepare = Create a bot at {$url}, obtain its token, and enable the {$intent} intent.
cli-integrations-chat-slack-prepare = Create an app at {$url}, configure its bot scopes, enable Socket Mode and create an app-level token, then install the app to obtain its bot token.
cli-integrations-chat-configure = Run {$command}, open Config, and configure a {$channel} instance and its credentials.
cli-integrations-chat-bind = Bind the channel alias to an agent and review peer-group access.
cli-integrations-chat-enable = Enable the channel instance only after reviewing its settings and access.
cli-integrations-chat-imessage-transport = Sends messages through AppleScript automation and receives messages by reading the local Messages database.
cli-integrations-chat-imessage-permissions = Grant macOS Automation access to control Messages and Full Disk Access to read the Messages database.
cli-integrations-chat-generic-setup = Run {$command}, open Config, configure the required fields, routing, and access for {$channel}, review the settings, then enable it.
cli-skills-about = Manage skills (user-defined capabilities)
cli-plugin-about = Manage WASM plugins
cli-sop-about = Manage standard operating procedures (SOPs)
cli-migrate-about = Migrate data from other agent runtimes
cli-auth-about = Manage provider subscription authentication profiles
cli-hardware-about = Discover and introspect USB hardware
cli-peripheral-about = Manage hardware peripherals
cli-memory-about = Manage agent memory entries
cli-config-about = Manage ZeroClaw configuration
cli-update-about = Check for and apply ZeroClaw updates
cli-self-test-about = Run diagnostic self-tests
cli-completions-about = Generate shell completion scripts
cli-desktop-about = Launch the companion desktop app, or open its download page

cli-config-schema-about = Dump the full configuration JSON Schema to stdout
cli-config-list-about = List all config properties with current values
cli-config-get-about = Get a config property value
cli-config-set-about = Set a config property (secret fields auto-prompt for masked input)
cli-config-init-about = Initialize unconfigured sections with defaults (enabled=false)
cli-config-migrate-about = Migrate config.toml to the current schema version on disk (preserves comments)

cli-service-install-about = Install daemon service unit for auto-start and restart
cli-service-start-about = Start daemon service
cli-service-stop-about = Stop daemon service
cli-service-restart-about = Restart daemon service to apply latest config
cli-service-status-about = Check daemon service status
cli-service-uninstall-about = Uninstall daemon service unit
cli-service-logs-about = Tail daemon service logs

cli-channel-list-about = List all configured channels
cli-channel-start-about = Start all configured channels
cli-channel-doctor-about = Run health checks for configured channels
cli-channel-add-about = Add a new channel configuration
cli-channel-remove-about = Remove a channel configuration
cli-channel-send-about = Send a one-off message to a configured channel
cli-wechat-pairing-required = 🔐 WeChat pairing required. One-time bind code: {$code}
cli-wechat-send-bind-command = Send `{$command} <code>` from your WeChat.
cli-wechat-qr-login = 📱 WeChat QR Login ({$attempt}/{$max})
cli-wechat-scan-to-connect = Scan with WeChat to connect.
cli-wechat-qr-url = QR URL: {$url}
cli-wechat-qr-expired-giving-up = WeChat QR code expired {$max} times, giving up.
cli-wechat-qr-fetch-failed = Failed to fetch WeChat QR code.
cli-wechat-qr-fetch-status-failed = WeChat QR code fetch failed ({$status}): {$body}
cli-wechat-missing-response-field = Missing {$field} in WeChat response.
cli-wechat-scanned-confirm = 👀 Scanned! Confirm on your phone...
cli-wechat-qr-expired-refreshing = ⏳ QR code expired, refreshing...
cli-wechat-login-confirmed-missing-field = Login confirmed but {$field} missing.
cli-wechat-connected = ✅ WeChat connected!
cli-wechat-bound-success = ✅ WeChat account bound successfully. You can talk to ZeroClaw now.
cli-wechat-invalid-bind-code = ❌ Invalid bind code. Please try again.
cli-wechat-bind-denied = ❌ This account is blocked by an `ignore` entry in the runtime config. Ask the operator to remove it, then retry with the same code.
cli-wechat-bind-not-saved = ❌ Could not save the binding, so nothing changed. Your code is still valid; ask the operator to check the config file, then retry.

cli-skills-list-about = List all installed skills
cli-skills-audit-about = Audit a skill source directory or installed skill name
cli-skills-audit-failed = Skill audit failed.
cli-skills-install-about = Install a new skill from a URL or local path
cli-skills-remove-about = Remove an installed skill
cli-skills-test-about = Run TEST.sh validation for a skill (or all skills)
cli-skills-review-summary = { "  " }💾 Skill review: {$summary}
cli-skills-install-start = Installing skill from: {$source}
cli-skills-install-resolving-registry = { "  " }Resolving '{$source}' from skills registry...
cli-skills-install-resolving-extra-registry = { "  " }Resolving '{$source}' from registry '{$registry}'...
cli-skills-install-skill-requires-git = --skill <name> requires a git repository URL as the source (got '{$source}')
cli-skills-install-catalog-failed = failed to install skill '{$skill}' from catalog {$source}
cli-skills-install-invalid-skill-name = invalid --skill name '{$skill}': use a bare skill name (letters, digits, '-', '_')
cli-skills-install-catalog-clone-failed = failed to clone skill catalog {$url}
cli-skills-install-skill-not-in-catalog-empty = skill '{$skill}' not found in {$url}: no skills/ directory, or it is empty
cli-skills-install-skill-not-in-catalog =
    skill '{$skill}' not found in {$url}.
    Available skills: {$available}
cli-skills-install-catalog-root-symlink = skill catalog {$url} has a symlinked skills/ directory; refusing to inspect it
cli-skills-install-catalog-root-escapes = skill catalog {$url} has a skills/ directory that resolves outside the cloned catalog; refusing to inspect it
cli-skills-install-catalog-skill-symlink = skill '{$skill}' in {$url} is a symlink; catalog skills must be real directories inside the repository
cli-skills-install-catalog-skill-escapes = skill '{$skill}' in {$url} resolves outside the cloned catalog; refusing to install
cli-skills-install-git-failed = failed to install git skill source: {$source}
cli-skills-install-registry-failed = failed to install skill from registry: {$source}
cli-skills-install-extra-registry-failed = failed to install skill from extra registry: {$source}
cli-skills-install-local-failed = failed to install local skill source: {$source}
cli-skills-install-well-known-requires-skill = --well-known requires --skill <name>; refusing to install every advertised skill
cli-skills-install-resolving-well-known = { "  " }Resolving selected skill '{$skill}' from well-known index at {$source}...
cli-skills-install-well-known-failed = failed to install well-known skill '{$skill}' from {$source}
cli-skills-install-installed-audited = { "  " }{$status} Skill installed and audited: {$path} ({$files} files scanned)
cli-skills-install-security-audit-completed = { "  " }Security audit completed successfully.
cli-skills-install-into-bundle = { "  " }Installed into bundle '{$alias}'. Agents that list this bundle in skill_bundles will load it.
cli-skills-install-global-note = { "  " }Note: installed into the global skills dir, which no agent loads automatically. Re-run with --bundle <alias>, or assign a bundle to an agent, to make it loadable.
cli-skills-removed-archived = { "  " }{$status} Skill '{$name}' removed from bundle '{$bundle}' (archived under shared/skills/_deleted/).
cli-skills-removed-global = { "  " }{$status} Skill '{$name}' removed from the global skills dir.
cli-skills-install-tier-official = Installing {$name} v{$version} — Official (zeroclaw-labs maintained)
cli-skills-install-tier-community =
    Installing {$name} v{$version} — Community submission
    This skill is not audited by ZeroClaw. Review the skill content
    and run `zeroclaw skills audit {$name}` before granting any
    permissions or running it in production.

cli-skills-add-scaffolded = Scaffolded skill {$target} at {$dir}

cli-skills-bundle-add-prompt =
    To create skill-bundle '{$alias}' with directory '{$dir}', run:
      zeroclaw config map-key skill-bundles {$alias}
      zeroclaw config set skill-bundles.{$alias}.directory {$dir}

    (Direct bundle creation through `zeroclaw skills bundle add` would duplicate the config mutation surface.)

cli-skills-bundle-remove-prompt =
    To remove skill-bundle '{$alias}', run:
      zeroclaw config map-key-delete skill-bundles {$alias}

    (Removes the config entry; the bundle's directory on disk is left in place.)

cli-skills-bundle-list-empty =
    No skill bundles configured.
      Create one: zeroclaw config set skill-bundles.default.directory shared/skills/default
cli-skills-bundle-list-header = Skill bundles ({$count}):
cli-skills-bundle-entry = {$alias} -> {$dir}
cli-skills-bundle-include = include: {$values}
cli-skills-bundle-exclude = exclude: {$values}
cli-skills-bundle-show-no-skills = (no skills installed)
cli-skills-bundle-show-skills-header = skills ({$count}):
cli-skills-bundle-show-skill = {$name}: {$description}

cli-cron-list-about = List all scheduled tasks
cli-cron-add-about = Add a new recurring scheduled task
cli-cron-add-at-about = Add a one-shot task that fires at a specific UTC timestamp
cli-cron-add-every-about = Add a task that repeats at a fixed interval
cli-cron-once-about = Add a one-shot task that fires after a delay from now
cli-cron-remove-about = Remove a scheduled task
cli-cron-update-about = Update one or more fields of an existing scheduled task
cli-cron-pause-about = Pause a scheduled task
cli-cron-resume-about = Resume a paused task

cli-auth-login-about = Login with OAuth (OpenAI Codex, Gemini, or xAI)
cli-auth-refresh-about = Refresh OAuth access token using refresh token
cli-auth-logout-about = Remove auth profile
cli-auth-use-about = Set active profile for a provider
cli-oidc-unknown-alias = No [oidc.{ $alias }] entry in the config. Configured entries: { $known }
cli-oidc-device-visit = To sign in, visit { $uri } and enter code { $code }
cli-oidc-device-waiting = Waiting for identity-provider approval (the code expires in { $seconds } seconds)...
cli-oidc-device-expired = The device code expired before approval; run the command again.
cli-oidc-enrolled = Enrolled with [oidc.{ $alias }]. The access token is on stdout; present it as auth_token in the RPC handshake or export it as ZEROCLAW_AUTH_TOKEN.
cli-oidc-token-expiry = The token expires in { $seconds } seconds.
cli-oidc-browser-open = Opening your browser to sign in. If nothing opens, visit:
    { $uri }
cli-oidc-browser-waiting = Waiting for the browser sign-in to complete...
cli-oidc-browser-start-failed = could not start sign-in
cli-auth-list-about = List auth profiles
cli-auth-status-about = Show auth status with active profile and token expiry info
cli-auth-usage-about = Show ChatGPT/Codex subscription usage (5-hour and weekly) for an `openai.<alias>` route

cli-memory-list-about = List memory entries with optional filters
cli-memory-list-long-about = Filter memory entries by category or session. Use --limit and --offset to page through the matching entries, newest updates first on SQLite.
cli-memory-get-about = Get a specific memory entry by key
cli-memory-stats-about = Show memory backend statistics and health
cli-memory-clear-about = Clear memories by category, by key, or clear all
cli-memory-clear-long-about = Clear all memories or choose one filter. --key and --category cannot be combined. On SQLite, a batch clear includes matching entries on every page.
cli-memory-clear-conflicting-filters = --key and --category cannot be combined. Use only one filter.
cli-memory-clear-unsupported-backend = memory clear is unsupported for append-only backend '{$backend}'; switch to a deletable backend (sqlite or postgres)

cli-estop-status-about = Not enforced: refuses to run
cli-estop-resume-about = Not enforced: refuses to run

cli-models-refresh-about = Refresh and cache provider models
cli-models-list-about = List cached models for a provider
cli-models-set-about = Set the default model in config
cli-models-status-about = Show current model configuration and cache status

cli-doctor-models-about = Probe model catalogs across providers and report availability
cli-doctor-traces-about = Query runtime trace events (tool diagnostics and model replies)
cli-doctor-update-context-windows-about = Update context_window in config.toml from provider /models endpoints

cli-hardware-discover-about = Enumerate USB devices and show known boards
cli-hardware-introspect-about = Introspect a device by its serial or device path
cli-hardware-info-about = Get chip info via USB using probe-rs over ST-Link

cli-peripheral-list-about = List configured peripherals
cli-peripheral-add-about = Add a peripheral by board type and transport path
cli-peripheral-flash-about = Flash ZeroClaw firmware to an Arduino board

cli-sop-list-about = List loaded SOPs
cli-sop-validate-about = Validate SOP definitions
cli-sop-show-about = Show details of an SOP

cli-migrate-openclaw-about = Import memory from an OpenClaw workspace into this ZeroClaw workspace
cli-migrate-openclaw-qdrant-unsupported = Qdrant is not currently supported as an OpenClaw migration target. Set memory.backend to sqlite or markdown and retry.
cli-migrate-openclaw-target-agent = Agent:  {$alias}
cli-migrate-openclaw-agent-markdown-unsupported = --agent is not supported with the markdown memory backend
cli-migrate-openclaw-agent-not-configured = Agent '{$alias}' is not configured. Configured agents: {$agents}
cli-migrate-openclaw-no-agents = (none)
cli-migrate-openclaw-agent-choice-required = Several agents are configured ({$agents}); pass --agent <alias> to choose which one receives the imported memory
cli-migrate-openclaw-agent-backend-incompatible = Agent '{$alias}' uses the {$backend} memory backend and cannot read memory imported into the install-wide {$store} store. Choose an agent that uses the install-wide store, or change agents.{$alias}.memory.backend before migrating.

# migrate session-ownership (operator admin command)
cli-migrate-session-ownership-about = Backfill session ownership metadata for pre-migration sessions
cli-migrate-session-ownership-list-help = List unowned sessions without claiming them
cli-migrate-session-ownership-claim-help = Claim a session by key. Requires --agent-alias to identify the new owner
cli-migrate-session-ownership-agent-alias-help = Assign ownership to this agent alias
cli-migrate-session-ownership-yes-help = Skip the confirmation prompt
cli-migrate-session-ownership-err-open-backend = open session backend
cli-migrate-session-ownership-err-backend-unsupported = session backend does not implement atomic ownership claim; refusing to run rather than fall back to a non-atomic read-then-overwrite that could silently overwrite a concurrent owner. Re-run on a backend that implements the contract (e.g. sqlite) or add atomic claim support to this backend first.
cli-migrate-session-ownership-err-missing-alias = --claim requires --agent-alias <alias> to record an owner; refusing to write ownership for an unowned session without a target agent
cli-migrate-session-ownership-confirm-claim = Claim session "{$key}" for agent "{$alias}"? [y/N]
cli-migrate-session-ownership-aborted = Aborted.
cli-migrate-session-ownership-claimed-one = Session "{$key}" now owned by agent "{$alias}".
cli-migrate-session-ownership-err-already-owned = session "{$key}" already owned by agent "{$existing}"; use --agent-alias "{$existing}" or clear ownership first
cli-migrate-session-ownership-err-write = write ownership for session "{$key}"
cli-migrate-session-ownership-err-unknown-agent = unknown agent alias "{$alias}"; it is not a configured agent — refusing to write ownership that would be permanently inaccessible
cli-migrate-session-ownership-err-unknown-session = session "{$key}" does not exist; refusing to create a ghost session
cli-migrate-session-ownership-none-found = No unowned non-empty sessions found.
cli-migrate-session-ownership-found-count = Found {$count} unowned non-empty session(s):
cli-migrate-session-ownership-list-header = Unowned non-empty sessions:
cli-migrate-session-ownership-list-item = {$key}  ({$count} messages)
cli-migrate-session-ownership-prompt-alias = Agent alias to assign as owner:
cli-migrate-session-ownership-no-alias = No alias provided; aborting.
cli-migrate-session-ownership-skip-owned = Skipping "{$key}": already owned by "{$existing}"
cli-migrate-session-ownership-skip-error = Skipping "{$key}": {$error}
cli-migrate-session-ownership-summary = Done: claimed {$claimed}, skipped {$skipped}, failed {$failed}.
cli-migrate-session-ownership-err-partial = {$failed} session(s) failed to claim

cli-agent-long-about =
    Start the AI agent loop.

    Launches an interactive chat session with the configured AI provider. Use --message for single-shot queries without entering interactive mode.

    Examples:
      zeroclaw agent                              # interactive session
      zeroclaw agent -m "Summarize today's logs"  # single message
      zeroclaw agent -p anthropic --model claude-sonnet-4-20250514
      zeroclaw agent --peripheral nucleo-f401re:/dev/ttyACM0

cli-gateway-long-about =
    Manage the gateway server (webhooks, websockets).

    Start, restart, or inspect the HTTP/WebSocket gateway that accepts incoming webhook events and WebSocket connections.

    Examples:
      zeroclaw gateway start              # start gateway
      zeroclaw gateway restart            # restart gateway
      zeroclaw gateway get-paircode       # show pairing code

cli-acp-long-about =
    Start the ACP server (JSON-RPC 2.0 over stdio).

    Launches a JSON-RPC 2.0 server on stdin/stdout for IDE and tool integration. Supports session management and streaming agent responses as notifications.

    Methods: initialize, session/new, session/prompt, session/stop.

    Examples:
      zeroclaw acp                        # start ACP server
      zeroclaw acp --agent fable         # default new sessions to agent fable
      zeroclaw acp --max-sessions 5       # limit concurrent sessions

cli-daemon-long-about =
    Start the long-running autonomous daemon.

    Launches the full ZeroClaw runtime: gateway server, all configured channels (Telegram, Discord, Slack, etc.), heartbeat monitor, and the cron scheduler. This is the recommended way to run ZeroClaw in production or as an always-on assistant.

    Use 'zeroclaw service install' to register the daemon as an OS service (systemd/launchd) for auto-start on boot.

    Examples:
      zeroclaw daemon                   # use config defaults
      zeroclaw daemon -p 9090           # gateway on port 9090
      zeroclaw daemon --host 127.0.0.1  # localhost only

cli-cron-long-about =
    Configure and manage scheduled tasks.

    Schedule recurring, one-shot, or interval-based tasks using cron expressions, RFC 3339 timestamps, durations, or fixed intervals.

    Cron expressions use the standard 5-field format: 'min hour day month weekday'. Timezones default to UTC; override with --tz and an IANA timezone name.

    Examples:
      zeroclaw cron list
      zeroclaw cron add '0 9 * * 1-5' 'Good morning' --agent sentinel --prompt --tz America/New_York
      zeroclaw cron add '*/30 * * * *' 'Check system health' --agent sentinel --prompt
      zeroclaw cron add '*/5 * * * *' 'echo ok' --agent sentinel
      zeroclaw cron add-at 2099-01-15T14:00:00Z 'Send reminder' --agent sentinel --prompt
      zeroclaw cron add-every 60000 'Ping heartbeat' --agent sentinel --prompt
      zeroclaw cron once 30m 'Run backup in 30 minutes' --agent sentinel --prompt
      zeroclaw cron pause TASK_ID
      zeroclaw cron update TASK_ID --expression '0 8 * * *' --tz Europe/London

cli-channel-long-about =
    Manage communication channels.

    Add, remove, list, send, and health-check channels that connect ZeroClaw to messaging platforms. Supported channel types: telegram, discord, slack, whatsapp, matrix, imessage, email.

    Examples:
      zeroclaw channel list
      zeroclaw channel doctor
      zeroclaw channel add telegram '{ "{" }"bot_token":"...","name":"my-bot"{ "}" }'
      zeroclaw channel remove my-bot
      zeroclaw channel bind-telegram zeroclaw_user
      zeroclaw channel send 'Alert!' --channel-id telegram --recipient 123456789

cli-hardware-long-about =
    Discover and introspect USB hardware.

    Enumerate connected USB devices, identify known development boards (STM32 Nucleo, Arduino, ESP32), and retrieve chip information via probe-rs / ST-Link.

    Examples:
      zeroclaw hardware discover
      zeroclaw hardware introspect /dev/ttyACM0
      zeroclaw hardware info --chip STM32F401RETx

cli-peripheral-long-about =
    Manage hardware peripherals.

    Add, list, flash, and configure hardware boards that expose tools to the agent (GPIO, sensors, actuators). Supported boards: nucleo-f401re, rpi-gpio, esp32, arduino-uno.

    Examples:
      zeroclaw peripheral list
      zeroclaw peripheral add nucleo-f401re /dev/ttyACM0
      zeroclaw peripheral add rpi-gpio native
      zeroclaw peripheral flash --port /dev/cu.usbmodem12345
      zeroclaw peripheral flash-nucleo

cli-memory-long-about =
    Manage agent memory entries.

    List, inspect, and clear memory entries stored by the agent. Supports filtering by category and session, pagination, and batch clearing with confirmation.

    Examples:
      zeroclaw memory stats
      zeroclaw memory list
      zeroclaw memory list --category core --limit 10
      zeroclaw memory get KEY
      zeroclaw memory clear --category conversation --yes

cli-config-long-about =
    Manage ZeroClaw configuration.

    View, set, or initialize config properties by dotted path. Use 'schema' to dump the full JSON Schema for the config file.

    Properties are addressed by dotted path (e.g. channels.matrix.mention-only).
    Secret fields (API keys, tokens) automatically use masked input.
    Enum fields offer interactive selection when value is omitted.

    Examples:
      zeroclaw config list                                  # list all properties
      zeroclaw config list --secrets                        # list only secrets
      zeroclaw config list --filter channels.matrix         # filter by prefix
      zeroclaw config get channels.matrix.mention-only      # get a value
      zeroclaw config set channels.matrix.mention-only true # set a value
      zeroclaw config set channels.matrix.access-token      # secret: masked input
      zeroclaw config set channels.matrix.stream-mode       # enum: interactive select
      zeroclaw config init channels.matrix                  # init section with defaults
      zeroclaw config schema                                # print JSON Schema to stdout
      zeroclaw config schema > schema.json

    Property path tab completion is included automatically in `zeroclaw completions <shell>`.

cli-update-long-about =
    Check for and apply ZeroClaw updates.

    By default, downloads and installs the latest release with a 6-phase pipeline: preflight, download, backup, validate, swap, and smoke test. Automatic rollback on failure.

    Use --check to only check for updates without installing.
    Use --force to skip the confirmation prompt.
    Use --version to target a specific release instead of latest.
    Use --standard in a CLI-only build to switch it to the standard build, which adds the dashboard and web gateway.

    Examples:
      zeroclaw update                      # download and install latest
      zeroclaw update --check              # check only, don't install
      zeroclaw update --force              # install without confirmation
      zeroclaw update --version 0.6.0      # install specific version
      zeroclaw update --standard           # CLI-only build: switch to the standard build

cli-self-test-long-about =
    Run diagnostic self-tests to verify the ZeroClaw installation.

    By default, runs the full test suite including network checks (gateway health, memory round-trip). Use --quick to skip network checks for faster offline validation.

    Examples:
      zeroclaw self-test             # full suite
      zeroclaw self-test --quick     # quick checks only (no network)

cli-skills-install-suggestion =
    It looks like this request needs the `{$name}` skill, but it is not installed.

    Matched capability: {$matched}
    Next: Run `{$install_command}` to install it.

cli-plugin-install-suggestion =
    It looks like this request needs the `{$name}` plugin, but it is not installed.

    Matched capability: {$matched}
    Next: Run `{$install_command}` to install it.

cli-completions-long-about =
    Generate shell completion scripts for `zeroclaw`.

    The script is printed to stdout so it can be sourced directly:

    Examples:
      source <(zeroclaw completions bash)
      zeroclaw completions zsh > ~/.zfunc/_zeroclaw
      zeroclaw completions fish > ~/.config/fish/completions/zeroclaw.fish

cli-desktop-long-about =
    Launch the ZeroClaw companion desktop app.

    The companion app is a lightweight menu bar / system tray application that connects to the same gateway as the CLI. It provides quick access to the dashboard, status monitoring, and device pairing.

    Use --install to open the download page for your platform. It does not install anything itself.

    Examples:
      zeroclaw desktop              # launch the companion app
      zeroclaw desktop --install    # open the download page

# Channel-side reply emitted when chat dispatch refuses because the
# gateway has no model configured. Used by the gateway crate channel
# webhook handlers (WhatsApp, Linq, Nextcloud Talk).
channel-needs-quickstart-reply = This agent isn't fully set up yet. The operator needs to run Quickstart before I can reply.

channel-whatsapp-web-feature-missing-warning =   ⚠ WhatsApp Web is configured but the 'whatsapp-web' feature is not compiled in.
channel-whatsapp-web-feature-missing-build =     Build/run with: cargo build --features whatsapp-web
channel-whatsapp-web-feature-missing-install =     If installed to PATH, reinstall with: cargo install --path . --force --locked --features whatsapp-web
channel-whatsapp-web-feature-missing-error = WhatsApp Web channel requires the 'whatsapp-web' feature. Enable with: cargo build --features whatsapp-web (or, if installed to PATH: cargo install --path . --force --locked --features whatsapp-web)

channel-wecom-ws-stream-bootstrap = Working on it, please wait.
channel-wecom-ws-stop-ack = Stopped the current message.
channel-wecom-ws-voice-unavailable = I can't process voice messages right now {$emoji}
channel-wecom-ws-unsupported-message = This message type is not supported yet.
channel-wecom-ws-welcome = Hi, welcome to chat with me {$emoji}
channel-wecom-ws-supplemental-message =
    {"["}Supplemental message]
    {$extra}
channel-wecom-ws-group-allowlist-missing =
    The WeCom allowlist is not configured, so this bot is not accepting group messages.

    Group chatid: {$chatid}
    Sender userid: {$userid}

    Add an allowed entry to {$allowed_groups_path} or {$allowed_users_path}. You can also temporarily set it to ["*"] for testing.
channel-wecom-ws-group-access-denied =
    This group is not allowed to use this bot.

    Group chatid: {$chatid}
    Sender userid: {$userid}

    Ask an administrator to add this group to {$allowed_groups_path}, or add your userid to {$allowed_users_path}.
channel-wecom-ws-dm-allowlist-missing =
    The WeCom allowlist is not configured, so this bot is not accepting messages.

    Your userid: {$userid}

    Add an allowed entry to {$allowed_users_path}. You can also temporarily set it to ["*"] for testing.
channel-wecom-ws-dm-access-denied =
    You do not have permission to use this bot.

    Your userid: {$userid}

    Ask an administrator to add your userid to {$allowed_users_path}.
channel-discord-interaction-unauthorized = You're not authorized to use this command here.
channel-discord-interaction-malformed = Unknown or malformed command.
channel-discord-interaction-unavailable = That command is no longer available, or its input was empty.
channel-discord-component-expired = This button or menu has expired or was already used.
channel-discord-approval-recorded = Your decision has been recorded.
channel-discord-delivery-failure-note-one = (note: I couldn't deliver {$count} file.)
channel-discord-delivery-failure-note-many = (note: I couldn't deliver {$count} files.)
channel-discord-command-sent = Sent `{ $command }`.
command-clear-description = Clear this conversation session
command-new-description = Start a new conversation session
command-stop-description = Cancel the current in-flight task
command-model-description = Show or switch the current model
command-models-description = List available model providers or switch provider
command-config-description = Show current configuration
command-thinking-description = Show or set the reasoning effort
channel-whatsapp-web-delivery-failure-note-one = (note: I could not deliver {$count} WhatsApp media attachment.)
channel-whatsapp-web-delivery-failure-note-many = (note: I could not deliver {$count} WhatsApp media attachments.)
channel-whatsapp-web-voice-drop-not-configured = ⚠️ Audio message skipped: audio messages cannot be transcribed here. Please send your message as text.
channel-whatsapp-web-voice-drop-too-long = ⚠️ Audio message skipped: it is longer than the { $limit_secs }s limit. Send a shorter recording or split it into parts.
channel-whatsapp-web-voice-drop-download-failed = ⚠️ Audio message skipped: the recording could not be downloaded from WhatsApp. Please send it again.
channel-whatsapp-web-voice-drop-transcription-failed = ⚠️ Audio message skipped: the recording could not be transcribed. Please try again, or send your message as text.
channel-whatsapp-web-voice-drop-empty-transcript = ⚠️ Audio message skipped: nothing could be recognized in the recording. Please try again with a clearer recording.
channel-signal-delivery-failure-note-one = (note: I couldn't deliver {$count} file.)
channel-signal-delivery-failure-note-many = (note: I couldn't deliver {$count} files.)
channel-line-bind-success = ✅ Paired! You can now chat.
channel-line-bind-persist-failed = Pairing could not be saved. Ask the bot administrator for a new pairing code and try again.
channel-line-bind-invalid-code = ❌ Invalid code. Please try again.
channel-line-bind-rate-limited = ⏳ Too many attempts. Retry in { $secs }s.
channel-line-bind-denied = ❌ This account is blocked by an `ignore` entry. Ask the operator to remove it, then retry.
channel-line-bind-not-saved = ❌ Could not save the binding, so nothing changed. Your code is still valid; ask the operator to check the config file, then retry.
channel-telegram-cmd-new-desc = Start a new conversation session
channel-telegram-cmd-clear-desc = Clear this conversation session
channel-telegram-cmd-stop-desc = Cancel the current in-flight task
channel-telegram-cmd-model-desc = Show or switch the current model
channel-telegram-cmd-models-desc = List available model_providers or switch model_provider
channel-telegram-cmd-config-desc = Show current configuration

# ── Telegram: unauthorized-sender notice ──
# Sent to a sender who is not on this channel's allowlist. Two variants: the
# bind form while startup pairing is active, and the allowlist form when the
# allowlist already resolves peers — that deployment authorizes from
# configuration, so the sender has no operator terminal to reach.
# `channels.telegram.<alias>.unauthorized_message` overrides both.
channel-telegram-unauthorized-bind =
    🔐 This bot requires operator approval.

    Copy this command to the operator terminal:
    `{ $bindCommand }`

    After the operator runs it, send your message again.
channel-telegram-unauthorized-allowlist =
    🔐 This bot requires operator approval.

    Ask the operator to authorize this Telegram account: { $identity }

    After the operator authorizes it, send your message again.

# ── Matrix: owner notice for turned-away senders ──
# Delivered as a DM to `channels.matrix.<alias>.owner_user_id` when the
# sender allowlist turns an inbound message away. Unlike Telegram, Matrix
# sends no public stub to the turned-away sender, so this notice is the only
# signal about the attempt — there is deliberately no sender-echo guard.
# The sender allowlist runs before room and mention filtering.
# Limited to one notice per (sender, room) pair and one in total per alias
# every five minutes. Owner changes apply after the listener is rebuilt.
channel-matrix-unauthorized-owner-notice =
    ⚠️ Unauthorized message turned away.

    Sender: { $sender }
    Room: { $room }
    Preview: { $preview }

    To authorize this sender, add their MXID to the channel's `peer_groups` `external_peers` (channel alias: { $alias }).

# Onboarding — OpenAI auth picker
onboard-openai-auth-note =
    OpenAI authentication:
    • API key — standard API access via platform.openai.com (sk-...)
    • Codex subscription — uses your ChatGPT Plus/Pro account (no API key needed)
onboard-openai-auth-prompt = Authentication
onboard-openai-auth-api-key = API key
onboard-openai-auth-codex = Codex subscription
onboard-openai-codex-followup =
    Codex subscription auth uses your ChatGPT account.
    Run `zeroclaw auth login --model-provider openai-codex` to authenticate before starting your agent.

# Diagnostics emitted by `zeroclaw doctor` and `zeroclaw self-test` for
# `gateway.web_dist_dir` values that rely on shell-style expansion the
# gateway never performs (a leading `~` or any `$VAR` / `${VAR}`).
# Issue #6079; companion runtime check in
# `crates/zeroclaw-runtime/src/doctor/mod.rs` and `src/commands/self_test.rs`.
cli-web-dist-dir-reason-tilde = starts with `~` which is not expanded
cli-web-dist-dir-reason-dollar = contains `$` which is not expanded
cli-doctor-web-dist-dir-expansion-warning = gateway.web_dist_dir = "{$path}" — {$reason}; gateway.web_dist_dir is read verbatim, so expand the value yourself (e.g. an absolute path)
# Diagnostics emitted by `zeroclaw doctor` cross-checking OpenAI Codex
# (OAuth/subscription) credentials against OpenAI provider slots that opt in
# via `requires_openai_auth = true`. A signed-in credential with no slot — or a
# slot with no credential — otherwise stays silent until the first model call,
# where it surfaces as a confusing auth error. Companion runtime check in
# `crates/zeroclaw-runtime/src/doctor/mod.rs`.
cli-doctor-codex-auth-profile-no-slot = OpenAI Codex credentials are signed in but no model provider slot uses them. Set `requires_openai_auth = true` on an OpenAI provider slot and point an agent's `model_provider` at it, or run `zeroclaw quickstart`.
cli-doctor-codex-auth-slot-no-profile = OpenAI slot(s) {$slots} set `requires_openai_auth = true` but no OpenAI Codex credentials are signed in. Run `zeroclaw auth login --provider openai-codex`.
cli-doctor-codex-auth-ok = OpenAI Codex credentials are signed in and referenced by a model provider slot.
# Bootstrap files over the per-file cap the agent-loop and channel prompt
# paths apply while the agent's effective `compact_context` setting is on.
# Prospective wording: ACP sessions load these files through a separate
# 20000-char loader and AIEOS identities load none of them (see the
# exclusions in `crates/zeroclaw-runtime/src/doctor/mod.rs`); the counts are
# the per-file stage, before the whole-prompt budget, and the same counts
# are logged under `agent.bootstrap_file_truncated` when a file is cut.
cli-doctor-bootstrap-file-truncated-compact = [{$alias}] {$file}: on agent-loop and channel turns that inject it, the per-file cap retains {$retained} of {$total} chars ({$discarded} discarded, before the whole-prompt budget). compact_context is on for this agent and caps each bootstrap file at {$limit} chars. Set `compact_context = false` in `[runtime_profiles.{$profile}]`, or shorten the file.
cli-doctor-bootstrap-file-truncated-compact-no-profile = [{$alias}] {$file}: on agent-loop and channel turns that inject it, the per-file cap retains {$retained} of {$total} chars ({$discarded} discarded, before the whole-prompt budget). compact_context is on for this agent (the default, no runtime profile assigned) and caps each bootstrap file at {$limit} chars. Add a `[runtime_profiles.<name>]` with `compact_context = false` and set `runtime_profile = "<name>"` on the agent, or shorten the file.
cli-doctor-bootstrap-file-truncated = [{$alias}] {$file}: on agent-loop and channel turns that inject it, the per-file cap retains {$retained} of {$total} chars ({$discarded} discarded, before the whole-prompt budget). Each bootstrap file is capped at {$limit} chars; shorten the file.
cli-doctor-systemd-linger-enabled = systemd user lingering enabled
cli-doctor-systemd-linger-disabled = systemd user lingering disabled; user service may stop after logout. Enable with: loginctl enable-linger {$user}
cli-doctor-systemd-linger-unknown = systemd user lingering could not be checked with loginctl
cli-self-test-web-dist-dir-name = web_dist_dir
cli-self-test-web-dist-dir-pass-unset = not set (using auto-detect)
cli-self-test-web-dist-dir-pass-literal = {$path} (literal path)
cli-self-test-web-dist-dir-fail-expansion = WARNING: {$path} — {$reason}; gateway.web_dist_dir is read verbatim, so expand the value yourself (e.g. an absolute path)
cli-self-test-gateway-not-in-build = not included in this build (CLI-only)

# Service lifecycle warnings.
cli-service-systemd-linger-disabled-warning = systemd user lingering is disabled. ZeroClaw's user service may stop after logout. Enable it with: loginctl enable-linger {$user}
cli-config-lifecycle-dir-not-directory =
    Config lifecycle path {$path} is not a directory. ZeroClaw creates it as a directory, so something else replaced it. Check what it is, remove it, then retry:
    {$command}
cli-config-lifecycle-dir-root-owner =
    Config lifecycle directory {$path} belongs to root, usually because ZeroClaw was run with sudo. Run ZeroClaw as {$user}, not with sudo. Other files written during that run may belong to root too. Check the directory's contents, then give it back and retry:
    {$command}
    If chown has no effect, the data directory is on a filesystem that does not keep Unix permissions; point data_dir at a local filesystem.
cli-config-lifecycle-dir-running-as-root = Config lifecycle directory {$path} belongs to {$owner}, but ZeroClaw is running as root. Run ZeroClaw as {$owner}, without sudo.
cli-config-lifecycle-dir-foreign-owner =
    Config lifecycle directory {$path} belongs to {$owner}, but ZeroClaw is running as {$user}. If it should belong to {$user}, check its contents first, because chown -R also hands over anything another user hard-linked into it (ZeroClaw's .lifecycle holds only config-lifecycle.lock, with a link count of 1). Then take it over and retry:
    {$command}
    Otherwise run ZeroClaw as {$owner}. If chown has no effect, the data directory is on a filesystem that does not keep Unix permissions; point data_dir at a local filesystem.
cli-config-lifecycle-dir-writable =
    Config lifecycle directory {$path} is writable by its group or by other users (mode {$mode}), so they could replace its config lock. ZeroClaw creates it owner-only and does not change the permissions of an existing directory. Check its contents, then restrict it and retry:
    {$command}
    If chmod has no effect, the data directory is on a filesystem that does not keep Unix permissions; point data_dir at a local filesystem.
cli-config-data-dir-root-owner =
    Data directory {$path} belongs to root, so ZeroClaw cannot create its config lock directory there. If an earlier run with sudo created it, give it back and retry:
    {$command}
    If it belongs to root on purpose, run ZeroClaw as its owner or point data_dir elsewhere.
cli-config-data-dir-running-as-root = Data directory {$path} belongs to {$owner}, but ZeroClaw is running as root. Run ZeroClaw as {$owner}, without sudo.
cli-config-data-dir-foreign-owner =
    Data directory {$path} belongs to {$owner}, so ZeroClaw, running as {$user}, cannot create its config lock directory there. Run ZeroClaw as {$owner}, or point data_dir at a directory of your own. If the directory really is yours, check its contents first, because chown -R also hands over anything another user hard-linked into it, then take it over and retry:
    {$command}
    If chown has no effect, the data directory is on a filesystem that does not keep Unix permissions; point data_dir at a local filesystem.
cli-standalone-daemon-owned = Cannot run `zeroclaw {$command}` while another ZeroClaw process owns the config state at {$path}. Stop the owning process or use its daemon-backed interface, then retry. No agent work was started.

# ── peripherals (zeroclaw peripheral) ──
cli-peripherals-none = No peripherals configured.
cli-peripherals-add-hint = Add one with: zeroclaw peripheral add <board> <path>
cli-peripherals-add-example = {"  "}Example: zeroclaw peripheral add nucleo-f401re <serial-path>
cli-peripherals-config-hint = Or add to config.toml:
cli-peripherals-configured = Configured peripherals:
cli-peripherals-already-configured = Board {$board} at {$path} already configured.
cli-peripherals-added = Added {$board} at {$path}. Restart daemon to apply.
cli-peripherals-flash-needs-hardware = Arduino flash requires the 'hardware' feature.
cli-peripherals-unoq-needs-hardware = Uno Q setup requires the 'hardware' feature.
cli-peripherals-nucleo-needs-hardware = Nucleo flash requires the 'hardware' feature.

# ── skills (zeroclaw skills list) ──
cli-skills-none-installed = No skills installed.
cli-skills-create-hint = {"  "}Create one: zeroclaw skills add my-skill --bundle <alias>
cli-skills-install-hint = {"  "}Or install: zeroclaw skills install <source>
cli-skills-installed-header = Installed skills ({$count}):
cli-skills-list-group-bundle = bundle: {$alias}
cli-skills-list-group-agent = loaded by agent '{$alias}'
cli-skills-list-group-global = global / open-skills / plugins (not from a bundle)
cli-skills-agent-not-configured = agent '{$alias}' is not configured
cli-skills-agent-multiple-bundles = agent '{$alias}' has multiple skill bundles ({$bundles}); pass --bundle to choose one
cli-skills-multiple-locations-bundle = skill '{$name}' exists in multiple locations ({$locations}); pass --bundle to choose one
cli-skills-multiple-locations-path = skill '{$name}' exists in multiple locations ({$locations}); pass an explicit path to disambiguate
cli-skills-tags = Tags:  {$tags}
cli-skills-skipped-header = Skipped ({$count}):
cli-skills-skipped-reason = {"    "}Reason: {$reason}
cli-skills-skipped-scripts-hint = {"    "}Set `skills.allow_scripts = true` in your zeroclaw config to enable it.

# ── sop (zeroclaw sop) ──
cli-sop-none = No SOPs found.
cli-sop-pending-none = No SOP runs waiting for approval.
cli-sop-pending-header = SOP runs waiting for approval:
cli-sop-pending-row = {"  "}{$run_id} [{$sop_name}] step {$step}/{$total}
cli-sop-logs-none = No persisted logs found for SOP run {$run_id}.
cli-sop-logs-header = Logs for SOP run {$run_id}:
cli-sop-logs-row = {$timestamp} {$severity} {$category}.{$action} {$message}
cli-sop-logs-disabled = Log persistence is not enabled.
cli-sop-logs-incomplete = Some retained log segments could not be read; this history may be incomplete.
cli-sop-status-failure-reason = Failure reason: {$reason}
cli-sop-run-copy-stale = Run {$run_id} changed in the store since this engine last read it (revision {$seen_revision} -> {$stored_revision}, now {$status} on step {$step}); this engine adopted the stored record and did not apply the transition
cli-sop-run-copy-revision-unknown = unknown
cli-sop-run-copy-changed = Run {$run_id} changed in the store since this engine last read it
cli-sop-run-copy-reload-failed = Run {$run_id} changed in the store since this engine last read it, and reloading it failed: {$error}
cli-sop-llm-generate-goal-adapter-unsupported = llm.generate is not available inside a Goal operation because this llm adapter cannot report its model usage to the Goal
# gateway WebSocket SOP approval error frames (UI-surfaced)
cli-sop-ws-invalid-approval = sop approval_response requires run_id and a decision of approve or deny
cli-sop-ws-resolve-failed = sop resolve failed: {$error}
cli-sop-ws-engine-lock-poisoned = SOP engine lock poisoned
cli-sop-ws-subsystem-disabled = SOP subsystem not enabled
# gateway WebSocket ask_response error frame (UI-surfaced)
cli-ws-invalid-ask-response = ask_response requires request_id and exactly one of a non-empty answer (one of the choices, when offered) or dismissed: true
cli-sop-create-hint = {"  "}Create one: mkdir -p <shared>/sops/my-sop
cli-sop-create-hint-2 = {"              "}then add SOP.toml and SOP.md
cli-sop-loaded-header = Loaded SOPs ({$count}):
cli-sop-none-to-validate = No SOPs found to validate.
cli-sop-valid = ✅ {$name} — valid
cli-sop-deleted = Deleted SOP: {$name}
cli-sop-renamed = Renamed SOP {$from} to {$to}
cli-sop-warnings = ⚠️  {$name} — {$count} warning(s):
cli-sop-unknown-step-bullet = Step {$step}: unknown step bullet '{$key}'
cli-sop-all-passed = All SOPs passed validation.
cli-sop-load-failed = ❌ {$name} — failed to load: {$error}
cli-sop-load-failed-summary = {$count} SOP(s) failed to load.
cli-sop-priority = {"  "}Priority:       {$value}
cli-sop-execution-mode = {"  "}Execution mode: {$value}
cli-sop-deterministic = {"  "}Deterministic:  {$value}
cli-sop-cooldown = {"  "}Cooldown:       {$value}s
cli-sop-max-concurrent = {"  "}Max concurrent: {$value}
cli-sop-admission-policy = {"  "}Admission:      {$value}
cli-sop-max-pending-approvals = {"  "}Max pending:    {$value}
cli-sop-location = {"  "}Location:       {$value}
cli-sop-triggers = {"  "}Triggers:
cli-sop-steps = {"  "}Steps:
cli-sop-step-tools = Tools: {$tools}
cli-sop-workshop-description = Description for a generated SOP. Required only when manifest_toml is missing or blank.
cli-sop-workshop-manifest = Complete SOP.toml content for propose. Leave this blank or omit it to generate a manual trigger from sop_name and description.

# ── memory (zeroclaw memory) ──
cli-memory-reindex-about = Rebuild memory indexes and fill missing embeddings
cli-memory-reindex-long-about = Rebuild memory indexes and fill missing embeddings. The count includes only successful updates. Check warnings for failed requests and retry when the provider is available.
cli-memory-reindexing = Reindexing memory backend...
cli-memory-reindex-zero = Re-embedded 0 entries.
cli-memory-none = No memory entries found.
cli-memory-none-at-offset = No entries at offset {$offset} (total: {$total}).
cli-memory-next-page = Use --offset {$offset} to see the next page.
cli-memory-key-not-found = No memory entry found for key: {$key}
cli-memory-prefix-matched = Prefix '{$key}' matched {$n} entries:
cli-memory-narrow-prefix = Specify a longer prefix to narrow the match.
cli-memory-key = Key:       {$value}
cli-memory-category = Category:  {$value}
cli-memory-timestamp = Timestamp: {$value}
cli-memory-session = Session:   {$value}
cli-memory-stats-header = Memory Statistics:
cli-memory-backend = {"  "}Backend:  {$value}
cli-memory-total = {"  "}Total:    {$value}
cli-memory-by-category = {"  "}By category:
cli-memory-none-to-clear = No entries to clear.
cli-memory-found-in-scope = Found {$count} entries in '{$scope}'.
cli-memory-aborted = Aborted.
cli-memory-deleted-key = Deleted key: {$key}
cli-memory-key-ambiguous = Key '{$key}' exists for {$n} agents; refusing to delete it without an agent selector. Nothing was deleted.
cli-memory-entry-unattributed = Cannot clear memory entry '{$key}': it has no agent attribution.
cli-memory-key-hidden = Key '{$key}' exists but has no active rows; refusing to match a prefix. Nothing was deleted.

# ── cron (zeroclaw cron) ──
cli-cron-none = No scheduled tasks yet.
cli-cron-usage = Usage:
cli-cron-jobs-header = 🕒 Scheduled jobs ({$count}):
cli-cron-list-cmd = {"    "}cmd: {$cmd}
cli-cron-list-prompt = {"    "}prompt: {$prompt}
cli-cron-added-agent = ✅ Added agent cron job {$id}
cli-cron-added = ✅ Added cron job {$id}
cli-cron-added-oneshot-agent = ✅ Added one-shot agent cron job {$id}
cli-cron-added-oneshot = ✅ Added one-shot cron job {$id}
cli-cron-added-interval-agent = ✅ Added interval agent cron job {$id}
cli-cron-added-interval = ✅ Added interval cron job {$id}
cli-cron-agent = {"  "}Agent: {$v}
cli-cron-updated = ✅ Updated cron job {$id}
cli-cron-owner-empty = Cron job '{$id}': the agent alias cannot be empty
cli-cron-owner-declarative = Cron job '{$id}': the owning agent of a declarative job is set by [agents.<alias>].cron_jobs in config.toml, not the database. Move the id between agents' cron_jobs lists and restart the daemon.
cli-cron-update-owner-forbidden = cron_update cannot change a job's owning agent. Ask an operator to reassign it with `zeroclaw cron update <id> --agent <alias>`.
tool-cron-add-param-session-target = Agent session context: 'isolated' starts a fresh session each run; 'main' runs with the conversation this job is created from as context and records each run there (channel conversations only; created anywhere else, a 'main' job runs without conversation context)
tool-cron-update-param-session-target = Agent session context: 'isolated' starts fresh each run; 'main' runs with the conversation the job was created from as context and records each run there, when the job was created as 'main' from a channel conversation (otherwise it runs without conversation context)
cli-cron-update-no-field = At least one of --expression, --tz, --command, --name, --allowed-tool, --uses-memory, or a delivery flag (--channel, --to, --thread, --best-effort, --no-best-effort) must be provided
cli-cron-removed = ✅ Removed cron job {$id}
cli-cron-paused = ⏸️  Paused cron job {$id}
cli-cron-resumed = ▶️  Resumed cron job {$id}
cli-cron-expr = {"  "}Expr  : {$v}
cli-cron-expr2 = {"  "}Expr: {$v}
cli-cron-next = {"  "}Next  : {$v}
cli-cron-next2 = {"  "}Next: {$v}
cli-cron-next3 = {"  "}Next     : {$v}
cli-cron-prompt = {"  "}Prompt: {$v}
cli-cron-prompt3 = {"  "}Prompt   : {$v}
cli-cron-cmd = {"  "}Cmd : {$v}
cli-cron-cmd3 = {"  "}Cmd      : {$v}
cli-cron-at = {"  "}At    : {$v}
cli-cron-at2 = {"  "}At  : {$v}
cli-cron-every = {"  "}Every(ms): {$v}
cli-cron-delivery = {"  "}Delivery: {$v}
cli-cron-delivery-disabled = disabled (output is not sent anywhere)
cli-cron-runs-header = 🕒 Recent cron runs (showing {$count}):
cli-cron-runs-none = No cron runs found.

# ── main / status / quickstart / pairing / desktop ──
cli-no-command = No command provided.
cli-press-enter = Press Enter to exit...
cli-quickstart-title = Quickstart — create one working agent end-to-end.
cli-quickstart-needs-tty = Quickstart is interactive and needs a terminal on stdin and stderr. Run it from an interactive shell, or use `zeroclaw config set <path> <value>` for headless configuration.
cli-quickstart-terminal-size-unknown = Quickstart could not determine the terminal size, so it cannot verify the checklist fits. Run it from a terminal that reports its dimensions, or use `zeroclaw config set <path> <value>` for headless configuration.
cli-quickstart-terminal-too-narrow = Quickstart needs a terminal at least {$min_width} columns wide; the current terminal is {$width} columns. Widen the terminal and try again.
cli-quickstart-terminal-too-short = Quickstart needs a terminal at least {$min_height} rows tall; the current terminal is {$height} rows. Make the terminal taller and try again.
cli-quickstart-terminal-resized = The terminal changed from {$initial_width}x{$initial_height} to {$current_width}x{$current_height} while the Quickstart checklist was open. Reopen the checklist to continue.
cli-quickstart-empty-checklist = Quickstart cannot open an empty checklist.
cli-quickstart-cancelled = Quickstart cancelled. Nothing was configured.
cli-quickstart-incomplete = {"  "}Not all selectors are filled yet.
cli-quickstart-create-agent = ── Create agent
cli-quickstart-create-agent-locked = ── Create agent (locked — fill every selector first)
cli-quickstart-open-selector-prompt = Open a selector (Enter), or pick Create. Esc to quit.
cli-quickstart-use-existing = Use existing
cli-quickstart-create-new = Create new
cli-quickstart-model-provider-prompt = Model provider
cli-quickstart-pick-configured-provider = Pick a configured provider
cli-quickstart-row-model-provider = {$glyph} Model provider     — {$summary}
cli-quickstart-row-risk-profile = {$glyph} Risk profile       — {$summary}
cli-quickstart-row-memory = {$glyph} Memory             — {$summary}
cli-quickstart-row-channels = {$glyph} Channels (0..N)    — {$summary}
cli-quickstart-row-peer-groups = {$glyph} Peer groups        — {$summary}
cli-quickstart-row-plugins = {$glyph} Plugins            — {$summary}
cli-quickstart-row-agent-identity = {$glyph} Agent identity     — {$summary}
cli-quickstart-summary-not-yet-chosen = not yet chosen
cli-quickstart-summary-not-yet-visited = not yet visited
cli-quickstart-summary-not-yet-named = not yet named
cli-quickstart-summary-provider-fresh = {$name} (alias: {$alias}, model: {$model})
cli-quickstart-summary-use-existing = use existing {$reference}
cli-quickstart-summary-preset-fresh = preset: {$name}
cli-quickstart-summary-channels-none = none (chat via `zeroclaw agent` only)
cli-quickstart-summary-agent = alias: {$alias}, system prompt: {$chars} chars, {$files} personality file(s)
cli-quickstart-summary-peer-groups-none = none — channels accept no peers
cli-quickstart-channel-remove-row = {"  "}{$reference} (remove)
cli-quickstart-peer-group-row = {$channel} → {$name} ({$count} peers)
cli-quickstart-provider-local-label = {$name} (local)
cli-quickstart-provider-type-prompt = Provider type
cli-quickstart-alias-for = Alias for {$name}
cli-quickstart-openai-auth-mode-label = Authentication
cli-quickstart-openai-auth-mode-help = Choose `codex` to use a ChatGPT/Codex subscription auth profile. If you already signed in with the Codex CLI, run `zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json`; otherwise run `zeroclaw auth login --model-provider openai-codex`.
cli-quickstart-anthropic-auth-mode-label = Authentication
cli-quickstart-anthropic-auth-mode-help = Choose `api_key` for an Anthropic Console key, or `setup_token` if you will run `claude setup-token` for Claude Max and paste the generated token.
cli-quickstart-anthropic-api-key-help = Paste an Anthropic Console API key or the token generated by `claude setup-token`.
cli-quickstart-auth-codex-prompt = Sign in to OpenAI Codex with your ChatGPT account now?
cli-quickstart-auth-codex-import-prompt = Found an existing Codex login (~/.codex/auth.json) — import it now?
cli-quickstart-auth-codex-skip-hint = {"  "}Finish later with: zeroclaw auth login --model-provider openai-codex
cli-quickstart-auth-anthropic-prompt = Run `claude setup-token` for Anthropic provider `{$alias}` now?
cli-quickstart-auth-anthropic-token-prompt = Paste the token from `claude setup-token`
cli-quickstart-auth-anthropic-saved = {"  "}Saved Claude setup token for anthropic.{$alias}
cli-quickstart-auth-anthropic-skip-hint = {"  "}Finish later with: claude setup-token, then zeroclaw config set providers.models.anthropic.{$alias}.api_key <token>
cli-quickstart-auth-failed = {"  "}Auth setup didn't complete: {$error}
cli-quickstart-model-field-missing-warning = WARN: schema produced no `model` field for `{$provider}` — falling back to manual entry. Please report this.
cli-quickstart-model-id-for = Model id for {$name}
cli-quickstart-model-type-id = Type a model ID…
cli-quickstart-risk-profile-prompt = Risk profile
cli-quickstart-risk-locked-down-help = Tightest defaults. Workspace-only filesystem access, approval required for medium risk, high-risk commands blocked outright even when allowlisted, no shell environment passthrough.
cli-quickstart-risk-balanced-help = Trusted daily driver for a personal dev box. Supervised, workspace-scoped with sensitive paths blocked and the sandbox on. Any command runs without an allowlist, but high-risk commands stay blocked even when allowlisted; set block_high_risk_commands = false to allow them under approval. Recommended for most users.
cli-quickstart-memory-backend-prompt = Memory backend
cli-quickstart-add-channel = + Add a channel
cli-quickstart-channels-done = Done (channels selector counts as visited)
cli-quickstart-channels-prompt = Channels (optional, 0..N)
cli-quickstart-channel-source-prompt = Channel source
cli-quickstart-all-channels-bound = {"  "}Every configured channel is already bound to an agent. Free one with `zeroclaw config set agents.<alias>.channels ...` before reusing it here.
cli-quickstart-pick-configured-channel = Pick a configured channel
cli-quickstart-channel-type-prompt = Channel type
cli-quickstart-add-peer-group = + Add peer group
cli-quickstart-done = Done
cli-quickstart-peer-groups-prompt = Peer groups (Enter on a row to remove, + Add to create)
cli-quickstart-channel-to-authorize-prompt = Channel to authorize
cli-quickstart-external-peers-prompt = External peers (comma- or newline-separated, blank for none)
cli-quickstart-agent-alias-prompt = Agent alias
cli-quickstart-editor-unavailable = No text editor was found. Continuing without changes. Set VISUAL or EDITOR before running Quickstart to edit these files.
cli-quickstart-editor-failed = Could not edit the text: { $error }. Continuing without changes. Check VISUAL or EDITOR if this keeps happening.
cli-quickstart-edit-system-prompt = Edit system prompt in a text editor? (blank if you skip)
cli-quickstart-personality-start-template = Start with template (open in editor)
cli-quickstart-personality-start-current = Start from current content (open in editor)
cli-quickstart-personality-start-scratch = Start from scratch (open in editor)
cli-quickstart-personality-skip = Skip
cli-quickstart-esc-go-back = {" "}(Esc to go back)
cli-quickstart-esc-return-checklist = {" "}(Esc to return to checklist)
cli-quickstart-personality-file-prompt = {$filename}{$position} — what next?{$back_hint}
cli-quickstart-next-agent-command = {"  "}zeroclaw agent -a {$alias}  # chat with this agent in your terminal
cli-quickstart-fix-and-rerun = Your existing config is untouched. Fix the following and run quickstart again:
cli-quickstart-partial-personality-failure = The agent config for {$alias} was saved, but installing its personality files failed. Repair the reported paths or permissions, then create or edit the intended personality files in this existing agent's workspace. Do not rerun Quickstart for this saved alias.
cli-quickstart-could-not-finish = quickstart could not finish: {$count} problem(s) to fix
cli-quickstart-pick-preset = Pick a preset
cli-quickstart-pick-existing-prompt = Pick an existing {$prompt}
cli-quickstart-pick-preset-prompt = Pick a {$prompt} preset
cli-quickstart-step-model-provider = Model provider
cli-quickstart-step-risk-profile = Risk profile
cli-quickstart-step-runtime-profile = Runtime profile
cli-quickstart-step-memory = Memory
cli-quickstart-step-channels = Channels
cli-quickstart-step-peer-groups = Peer groups
cli-quickstart-step-agent = Agent
cli-quickstart-error-internal-no-result = internal error: apply_into returned no result despite no validation errors
cli-quickstart-error-completion-flag = failed to flip quickstart-completed: {$err}
cli-quickstart-error-persist-config = failed to persist config: {$err}
cli-quickstart-goal-preparation = Goal policy preparation failed. The configuration was not saved or published.
cli-quickstart-goal-published = Agent saved and published. Setup did not finish; do not create the agent again.
cli-quickstart-goal-published-count = Agent saved and published. Do not create it again. Setup did not finish. Goals cancelled: { $count }.
cli-quickstart-goal-not-published = Configuration was not published. Setup did not finish.
cli-quickstart-goal-not-published-count = Configuration was not published. Setup did not finish. Goals cancelled: { $count }.
cli-quickstart-error-publish-config = failed to publish quickstart config: {$err}
cli-quickstart-error-auth-validation = authorization config rejected before persistence: {$err}
cli-quickstart-error-not-type-alias-ref = `{$reference}` is not a `<type>.<alias>` reference
cli-quickstart-error-no-configured-path = no `{$path}` configured
cli-quickstart-error-provider-required = provider type, alias, and model are required
cli-quickstart-error-unknown-provider-type = unknown model provider type `{$provider}` — pick one from the provider list
cli-quickstart-error-unknown-openai-auth-mode = unknown OpenAI auth mode `{$mode}` — pick `api_key` or `codex`
cli-quickstart-error-unknown-anthropic-auth-mode = unknown Anthropic auth mode `{$mode}` — pick `api_key` or `setup_token`
cli-quickstart-error-alias-exists = alias `{$alias}` already exists
cli-quickstart-error-no-profile = no `{$alias}` profile configured
cli-quickstart-error-unknown-risk-preset = unknown risk preset `{$preset}`
cli-quickstart-error-unknown-runtime-preset = unknown runtime preset `{$preset}`
cli-quickstart-error-channel-bound = channel `{$reference}` is already bound to agent `{$owner}`
cli-quickstart-error-channel-not-compiled = channel type `{$kind}` is not compiled into this binary
cli-quickstart-error-channel-required = channel type and alias are required
cli-quickstart-error-channel-field-not-advertised = channel field `{$field}` is not available in Quickstart
cli-quickstart-error-channel-token-required = Telegram bot token is required
cli-quickstart-error-channel-credentials-required = channel `{$reference}` requires `{$field}`
cli-quickstart-error-matrix-auth-required = Matrix requires `access_token`, or both `user_id` and `password`
cli-quickstart-error-webhook-secret-required = Webhook shared secret is required
cli-quickstart-error-webhook-port-conflict = webhook port {$port} is already used by enabled webhook `{$alias}` — each enabled webhook needs its own port
cli-quickstart-error-peer-group-name-required = peer-group name is required
cli-quickstart-error-peer-group-channel-required = peer-group channel ref is required
cli-quickstart-error-peer-group-unknown-channel = peer-group `{$name}` references unknown channel `{$channel}`
cli-quickstart-error-peer-group-exists = peer-group `{$name}` already exists
cli-quickstart-error-personality-workspace = could not create agent workspace: {$err}
cli-quickstart-error-personality-filename-required = filename is required
cli-quickstart-error-personality-not-editable = `{$filename}` is not an editable personality file
cli-quickstart-error-personality-too-large = content exceeds {$limit} char limit
cli-quickstart-error-personality-stage-failed = stage {$filename} failed: {$err}
cli-quickstart-error-personality-write-failed = write {$path} failed: {$err}
cli-quickstart-error-agent-name-required = agent name is required
cli-quickstart-error-agent-exists = agent `{$name}` already exists
cli-quickstart-plugins-summary-none = none
cli-quickstart-plugins-summary-installed = {$name} (installed)
cli-quickstart-plugins-registry-unavailable = The plugin registry index could not be fetched: {$error}
cli-quickstart-plugins-registry-unpopulated = The public plugin registry is not populated yet. To use another registry, set the ZEROCLAW_PLUGIN_REGISTRY_URL environment variable to its index URL and run Quickstart again.
cli-quickstart-plugins-registry-prompt = Plugin registry unavailable
cli-quickstart-plugins-registry-retry = Retry
cli-quickstart-plugins-registry-continue = Continue without plugins
cli-quickstart-plugins-row-failed = The plugin list could not be opened: {$error}
cli-quickstart-plugins-section-unreadable = The [plugins] section of {$path} could not be read, so Quickstart cannot install plugins. Repair that section, then run Quickstart again to install them.
cli-quickstart-plugins-none-available = The registry offers no tool plugins right now.
cli-quickstart-plugins-select-prompt = Tool plugins to install (Space toggles, Enter confirms, Esc goes back)
cli-quickstart-plugins-choice-available = {$name} {$version}: {$description}
cli-quickstart-plugins-choice-installed = {$name} {$version} (installed): {$description}
cli-quickstart-plugins-choice-installed-other = {$name} {$version} (installed; the registry has {$registry_version}): {$description}
cli-quickstart-plugins-installing = Installing the selected plugins before creating the agent.
cli-quickstart-plugins-resolving = Resolving {$name} {$version} from the plugin registry...
cli-quickstart-plugins-not-available = {$name} is no longer installed and is not in the registry, so nothing was installed for it.
cli-quickstart-plugins-no-integrity-hash = Refused {$name}: its registry entry has no sha256 digest, so the download cannot be verified. Nothing was installed.
cli-quickstart-plugins-not-a-tool = Skipped {$name}: its manifest provides no tool, and Quickstart installs tool plugins only. Nothing was installed.
cli-quickstart-plugins-failed = {$name} was not installed: {$error}
cli-quickstart-plugins-legacy-row-refused = {$name} was not installed: its config entry would go beside the [[plugins.entries]] row named '{$legacy}', which is in the pre-1.0 key format from before typed config. Rename that row to '{$key}' in your config file, save, then run Quickstart again.
cli-quickstart-plugins-load-check-failed = {$name} was not installed: it does not load against this host: {$error}. To install it anyway, knowing it is skipped at startup, run: {$command}. That command asks no signature or network access question, and seeds a config entry it creates with the HTTP destinations the manifest declares.
cli-quickstart-plugins-rollback-failed = {$name} could not be configured: {$error}. Undoing its install failed too ({$rollback_error}), so it is still installed. Remove it with: {$command}
cli-quickstart-plugins-about-name = Plugin {$name} {$version}
cli-quickstart-plugins-about-author = Author: {$author}
cli-quickstart-plugins-about-author-claimed = Author (publisher's claim, not verified): {$author}
cli-quickstart-plugins-about-signature-verified = Signature: verified, signed with the trusted publisher key {$key}
cli-quickstart-plugins-about-signature-unsigned = Signature: none, so nothing verifies who published this plugin.
cli-quickstart-plugins-about-signature-untrusted = Signature: present, but its publisher key is not in plugins.security.trusted_publisher_keys, so who published this plugin is not verified.
cli-quickstart-plugins-about-signature-invalid = Signature: invalid. The manifest does not verify against the signature it carries, so it may have been changed after it was signed.
cli-quickstart-plugins-about-description = Description: {$description}
cli-quickstart-plugins-about-capabilities = Capabilities: {$list}
cli-quickstart-plugins-about-permissions = Permissions: {$list}
cli-quickstart-plugins-about-destinations = Declared network destinations: {$list}
cli-quickstart-plugins-about-none = none
cli-quickstart-plugins-unverified-prompt = Install {$name} although nothing verifies who published it?
cli-quickstart-plugins-existing-row = {$name} already has a config entry. Quickstart keeps its network grant and its settings as they are.
cli-quickstart-plugins-egress-prompt = Network access for {$name}
cli-quickstart-plugins-egress-grant = Grant the declared destinations
cli-quickstart-plugins-egress-withhold = Install without network access
cli-quickstart-plugins-egress-skip = Skip this plugin
cli-quickstart-plugins-skipped = Skipped {$name}. Nothing was installed for it.
cli-quickstart-plugins-config-heading = Settings for {$name}:
cli-quickstart-plugins-config-unsupported = {$name} has settings Quickstart cannot prompt for: {$keys}. Set them later with `zeroclaw config set`.
cli-quickstart-plugins-config-required-unsupported = {$name} requires settings Quickstart cannot prompt for: {$keys}. No answers here could complete its settings, so Quickstart asks for none of them.
cli-quickstart-plugins-config-optional-prompt = Configure the optional settings for {$name}?
cli-quickstart-plugins-config-invalid = These settings do not satisfy the schema of {$name}: {$error}
cli-quickstart-plugins-config-defaults-prompt = Install {$name} without these settings? You can set them later with `zeroclaw config set`.
cli-quickstart-plugins-config-undeclared-prompt = The settings schema of {$name} requires settings it does not declare: {$keys}. No config entry can satisfy it, so the plugin's tool would not be usable. Install it anyway?
cli-quickstart-plugins-config-cancelled = Configuration of {$name} was cancelled.
cli-quickstart-plugins-config-saved = Saved settings for {$name}: {$keys}
cli-quickstart-plugins-config-save-failed = {$name} is installed, but its settings ({$keys}) could not be saved: {$error}. Set each one with:
cli-quickstart-plugins-field-json-array = Enter a JSON array.
cli-quickstart-plugins-field-json-object = Enter a JSON object.
cli-quickstart-plugins-installed = Installed {$name} {$version}.
cli-quickstart-plugins-already-installed = {$name} is already installed. Quickstart leaves the installed version as it is.
cli-quickstart-plugins-kept-not-configured = {$name} stays installed, but Quickstart could not finish setting it up: {$error}
cli-quickstart-plugins-missing-row = {$name} has no config entry, so Quickstart creates one. Choose what network access it grants.
cli-quickstart-plugins-row-skipped = {$name} stays installed without a config entry, so it reaches no network destination. To create the entry later, without network access, run: {$command}
cli-quickstart-plugins-grant-declared-later = To let {$name} reach its {$count} declared destination(s), also run this after creating the entry: {$command}
cli-quickstart-plugins-no-declared-hosts = {$name} requests network access but declares no destinations, so its config entry grants none. To grant the hosts your deployment uses, append them to this command as one comma-separated value: {$command}
cli-quickstart-plugins-activation-heading = Activating plugins turns on {$settings}, which activates:
cli-quickstart-plugins-activation-tool = tool plugin {$name}
cli-quickstart-plugins-activation-skill = skill plugin {$name}
cli-quickstart-plugins-activation-channel = channel plugin.{$alias} (package {$name})
cli-quickstart-plugins-activation-others = This also activates plugins or channel instances that this run did not install or finish setting up.
cli-quickstart-plugins-activation-unverified = The plugins directory could not be read ({$error}), so this list may leave out plugins that would also activate.
cli-quickstart-plugins-activation-prompt = Activate plugins now?
cli-quickstart-plugins-activation-declined = The plugins stay installed but inactive. Activate them later with:
cli-quickstart-plugins-activation-enabled = Plugin activation is on.
cli-quickstart-plugins-activation-save-failed = Plugin activation could not be saved: {$error}. Activate plugins later with:
cli-quickstart-plugins-readiness-heading = Plugin status:
cli-quickstart-plugins-ready = {$name}: admitted as a tool (config entry {$key}). The tool registry registers it when it is next built, unless its name clashes with a tool already registered or its tool description cannot be read.
cli-quickstart-plugins-ready-plugins-disabled = {$name}: inactive, because plugins.enabled is off.
cli-quickstart-plugins-ready-auto-discover-disabled = {$name}: inactive, because plugins.auto_discover is off.
cli-quickstart-plugins-ready-not-installed = {$name}: not installed.
cli-quickstart-plugins-ready-not-a-tool = {$name}: installed, but it provides no tool.
cli-quickstart-plugins-ready-does-not-load = {$name}: installed, but it does not load against this host, so ZeroClaw skips it at startup. See why with: {$command}
cli-quickstart-plugins-ready-ceiling = {$name}: inactive, because the plugins.max_active_instances limit ({$max}) is reached.
cli-quickstart-plugins-ready-unknown = {$name}: status unavailable: {$error}
cli-quickstart-plugins-ready-rejected = {$name}: installed, but not usable, because its config entry does not satisfy the plugin's settings schema: {$error}
cli-quickstart-plugins-ready-missing-settings = {$name}: these required settings are not set: {$keys}. Set each one with:
cli-quickstart-plugins-ready-missing-nonportable = {$name}: these required settings are not set: {$keys}. Quickstart prints commands only for setting names of up to 128 ASCII letters, digits, `.`, `-` and `_`, which are safe to show and to paste into a shell. Set these in the config file, or with a `zeroclaw config set` command you quote yourself.
cli-quickstart-plugins-ready-undeclared-required = {$name}: its settings schema requires settings it does not declare, so no config entry can satisfy it until the plugin's publisher fixes the schema: {$keys}.
cli-quickstart-plugins-ready-no-row = {$name}: installed, but it has no config entry yet, so it has no settings and no network grant. Create the entry with: {$command}
cli-quickstart-plugins-ready-legacy-row = {$name}: installed, but its config entry is still the [[plugins.entries]] row named '{$legacy}', in the pre-1.0 key format from before typed config, which the runtime does not read, so the plugin has no settings and no network grant. Rename that row to '{$key}' in your config file, then save.
cli-quickstart-plugins-ready-legacy-row-listed = {$name}: installed, but its config entry is still the [[plugins.entries]] row named '{$legacy}', in the pre-1.0 key format from before typed config, which the runtime does not read, so the plugin has no settings and no network grant. Rename that row to '{$key}' in your config file, then save. To see the update steps, including any network grant the renamed row still needs, run: {$command}
cli-quickstart-plugins-ready-no-entry-needed = {$name}: admitted as a tool. It has nothing to configure, so it needs no config entry. The tool registry registers it when it is next built, unless its name clashes with a tool already registered or its tool description cannot be read.
cli-quickstart-plugins-readiness-unavailable = Plugin status is unavailable: {$error}
cli-quickstart-plugins-restart-note = A daemon that is already running keeps the configuration it loaded: the config entries, settings, network grants and plugin activation changes this run wrote reach it only after it restarts or reloads its configuration. If plugin activation was already on in that configuration, it can load a newly installed plugin sooner, the next time it builds its tool registry (for example for a new session), with the config entry it had loaded for that plugin, never one this run wrote: without one, the plugin has no settings and no network grant, and an older entry, such as one kept from an earlier install, applies with its settings and network grant. If it runs as the installed service, restart it with: {$command}. `zeroclaw agent` and other one-shot commands pick them up the next time they start.
cli-quickstart-plugins-stopped = Quickstart stopped before creating the agent. Plugins installed or configured in this run stay in place: {$names}.
cli-quickstart-plugins-stopped-none = Quickstart stopped before creating the agent. No plugin was installed or configured.
cli-quickstart-plugins-apply-failed-state = Plugins installed or configured before the agent step stay in place: {$names}. Re-running Quickstart will not reinstall them.
cli-quickstart-plugins-apply-failed-state-activated = Plugins installed or configured before the agent step stay in place: {$names}, and plugin activation stays on. Re-running Quickstart will not reinstall them.
cli-quickstart-plugins-apply-failed-activated = Plugin activation turned on before the agent step stays on.
cli-quickstart-plugins-agent-not-created = Your agent was not created.
cli-quickstart-plugins-remove-heading = To remove a plugin this run installed, run:
cli-quickstart-plugins-fix-and-rerun = Fix the following and run quickstart again:
cli-no-channels-compiled = {"  "}No channel types are compiled into this binary.
cli-quickstart-complete = Quickstart complete. Created agent `{$alias}`.
cli-next-steps = Next steps:
cli-agent-not-created = Your agent was not created — and nothing on disk was changed.
cli-onboard-deprecated = `zeroclaw onboard` is deprecated — use `zeroclaw quickstart`.
cli-otp-initialized = Initialized OTP secret for ZeroClaw.
cli-otp-enrollment-uri = Enrollment URI: {$uri}
cli-otp-received = {"  "}✓ OTP received
cli-secret-captured = {"  "}● Value captured — press Enter to save
cli-secret-received = {"  "}✓ Secret received
cli-secret-needs-tty = Secret input requires a terminal on stdin and stderr.
cli-secret-empty = Value cannot be empty.
cli-pairing-enabled = 🔐 Gateway pairing is enabled.
cli-pairing-use-code = {"  "}Use this one-time code to pair a new device:
cli-pairing-post = {"    "}POST /pair with header X-Pairing-Code: {$code}
cli-pairing-restart = {"   "}Restart the gateway to generate a new pairing code.
cli-pairing-disabled = ⚠️  Gateway pairing is disabled in config.
cli-pairing-fetch-failed = ❌ Failed to fetch pairing code from gateway at {$endpoint}
cli-pairing-no-code = 🔐 Gateway pairing is enabled, but no active pairing code is available.
cli-pairing-requests-accepted = All requests will be accepted without authentication.
cli-pairing-enable-config = To enable pairing, set [gateway] require_pairing = true.
cli-pairing-show-only = `zeroclaw gateway get-paircode` only displays an existing active code; it does not mint a new one.
cli-pairing-pair-another = To pair another device, run:
cli-pairing-revoke-replace = To revoke existing pairings and mint a replacement code, run:
cli-pairing-new-code-unavailable = The gateway did not mint a new pairing code. A code may already be pending, or pairing may need a reset.
cli-pairing-retry-or-rotate = Try again shortly, or revoke existing pairings and mint a replacement code:
cli-pairing-rotate-no-code = The rotate request completed without returning a replacement code.
cli-pairing-check-enabled = Check whether pairing is enabled, then request a new device code:
cli-pairing-inspect = To inspect the running gateway:
cli-pairing-bound-user = {"  "}This code pairs as { $principal }: the device that redeems it gets that roster user's permissions, not the operator's.
cli-pairing-shared-operator = {"  "}This code pairs as the shared operator, with the operator's full access.
cli-pairing-bound-no-code = No code was minted for user { $user }. Check that pairing is enabled and that [users.{ $user }] exists in the running gateway's config, then run:
cli-pairing-rotate-device-no-code = No replacement code was issued. To re-pair the device as a roster user, run:
cli-pairing-rotate-device-unbound = Mint an unbound code only for a device that should have the operator's full access:
cli-pairing-bound-unconfirmed = The gateway minted a pairing code but did not confirm it is bound to user { $user }, so the code is not shown. The gateway is probably older than this CLI: update it and run the command again. The unshown code stays pending, unbound, until it expires or another code is minted.
cli-gateway-running-q = {"   "}Is the gateway running? Start it with:
cli-status-title = 🦀 ZeroClaw Status
cli-security-status-title = ZeroClaw Security Status
cli-security-status-source = Source:      {$v}
cli-security-status-agent = Agent:       {$v}
cli-security-status-agent-enabled = Agent enabled: {$enabled}
cli-security-status-risk-profile = Risk profile: {$v}
cli-security-status-autonomy = Autonomy:   {$v}
cli-security-status-approvals = Approvals:  medium-risk approval required: {$medium}, high-risk commands blocked: {$high}
cli-security-status-sandbox = Sandbox:    requested {$requested}, active {$active} ({$description})
cli-security-status-sandbox-description-docker-runtime = Docker runtime container isolation (runtime.kind = "docker"; no additional sandbox wrapper)
cli-security-status-filesystem = Filesystem: application-layer enforcement active for {$covered}; backend consumes canonical policy: {$backend}; guardrails: {$guardrails} ({$exceptions} exception(s))
cli-security-status-sandbox-description-firejail-args-rejected = Firejail selected, but firejail_args were rejected; commands are blocked ({$reason})
cli-security-firejail-args-error-empty = firejail_args rejected: an entry is empty
cli-security-firejail-args-error-whitespace = firejail_args rejected: {$arg} has leading or trailing whitespace
cli-security-firejail-args-error-not-option = firejail_args rejected: {$arg} is not a Firejail option; write each option as one `--option` or `--option=value` entry
cli-security-firejail-args-error-conflict = firejail_args rejected: {$name} conflicts with the options ZeroClaw's Firejail wrapper sets
cli-security-status-workspace = Workspace:  {$dir}; workspace-only: {$workspace_only}; rw roots: {$read_write_roots}; read-only roots: {$read_only_roots}; write-only roots: {$write_only_roots}; env passthrough: {$env_passthrough}
cli-security-status-credentials = Credentials: encryption: {$encryption}; secrets set: {$secrets_set}/{$secrets_total}; classified fields: {$classified_total}; classes: {$classification_summary}
cli-security-status-credentials-classes-none = none
cli-security-status-gateway = Gateway:    {$host}:{$port}; pairing required: {$pairing}; public bind: {$public_bind}; TLS: {$tls}
cli-security-status-warnings = Warnings:   {$v}
cli-security-status-warnings-none = Warnings:   none
cli-security-status-warning-agent-disabled = agent is disabled
cli-security-status-warning-sandbox-disabled = sandboxing is disabled for this agent risk profile
cli-security-status-warning-optional-sandbox-disabled-docker-runtime = additional OS sandboxing is disabled; Docker runtime containment remains active
cli-security-status-warning-sandbox-none = active sandbox is application-layer only
cli-security-status-warning-filesystem-app-layer-only = filesystem policy is enforced at the application layer for the covered file/repository tools only; arbitrary shell or child-process I/O is not confined, and no OS sandbox backend consumes sandbox_policy yet (RFC 6996 Phase 2)
cli-security-status-warning-sandbox-fallback = requested sandbox backend `{$requested}` fell back to `{$active}`
cli-security-status-warning-workspace-not-restricted = workspace-only filesystem policy is disabled
cli-security-status-warning-shell-env-passthrough = {$count} shell environment variable(s) are passed through
cli-security-status-warning-secrets-unencrypted = config secret encryption is disabled
cli-security-status-warning-credential-follow-up = some credential-shaped config surfaces still require follow-up
cli-security-status-warning-pairing-disabled = gateway pairing is not required
cli-security-status-warning-public-bind-no-tls = gateway allows public bind without TLS enabled
cli-status-provider-none = 🤖 ModelProvider:      (none configured)
cli-status-agents-none = 🛡️  Agents:        (none configured)
cli-status-service-running = 🟢 Service:       running
cli-status-service-stopped = 🔴 Service:       stopped
cli-status-channels = Channels:
cli-status-cli-always = {"  "}CLI:      ✅ always
cli-status-peripherals = Peripherals:
cli-desktop-download = Opening the ZeroClaw companion app download page:
cli-desktop-homebrew = Or install via Homebrew (coming soon):
cli-desktop-linux-pkg = {"  "}The page provides .deb and .AppImage downloads by architecture.
cli-desktop-launching = Launching ZeroClaw companion app...

# ── status fields ──
cli-status-version = Version:     {$v}
cli-status-workspace = Workspace:   {$v}
cli-status-config = Config:      {$v}
cli-status-provider-indent = {"   "}ModelProvider:      {$family}.{$alias}
cli-status-provider = 🤖 ModelProvider:      {$family}.{$alias}
cli-status-model = {"   "}Model:         {$model}
cli-status-observability = 📊 Observability:  {$v}
cli-status-trace-storage = 🧾 Trace storage:  {$mode} ({$path})
cli-status-agents = 🛡️  Agents:        {$v}
cli-status-agent-risk-profile = {$alias}={$level}
cli-status-agent-no-risk-profile-summary = {$alias}=<no risk_profile>
cli-status-runtime = ⚙️  Runtime:       {$v}
cli-status-web-ui-found = 🌐 Web UI:        FOUND ({$path})
cli-status-web-ui-missing = 🌐 Web UI:        MISSING
cli-status-web-ui-not-in-build = 🌐 Web UI:        not included in this build (CLI-only)
# A build without the gateway answers this for `zeroclaw gateway …` and `zeroclaw desktop`.
cli-no-dashboard-in-build = This ZeroClaw build has no dashboard or web gateway (CLI-only build). To use them, install the standard build: curl -fsSL https://raw.githubusercontent.com/zeroclaw-labs/zeroclaw/master/install.sh | sh
cli-status-heartbeat = 💓 Heartbeat:      {$v}
cli-status-heartbeat-every-minutes = every {$minutes}min
cli-status-memory = 🧠 Memory:         {$backend} (auto-save: {$auto_save})
cli-status-memory-invalid = invalid (see memory.backend)
cli-status-security-noprofile = Security ({$alias}): <no risk_profile>
cli-status-security = Security ({$alias}):
cli-status-workspace-only = {"  "}Workspace only:    {$v}
cli-status-allowed-roots = {"  "}Allowed roots:     {$v}
cli-status-allowed-commands = {"  "}Allowed commands:  {$v}
cli-status-max-actions = {"  "}Max actions/hour:  {$v}
cli-status-cost-tracking = {"  "}Cost tracking:     {$v}
cli-status-max-cost-day = {"  "}Max cost/day:      ${$v}
cli-status-max-cost-month = {"  "}Max cost/month:    ${$v}
cli-status-spent-today = {"  "}Spent today:       ${$spent} / ${$limit}
cli-status-spent-month = {"  "}Spent this month:  ${$spent} / ${$limit}
cli-status-pricing-unavailable = {"  "}⚠ Pricing unavailable for {$count} model(s) ({$tokens} tokens uncosted): {$models}. Recorded spend is understated and daily/monthly caps CANNOT be enforced for these. Add pricing to the active provider profile or supply a catalog entry.
cli-status-otp = {"  "}OTP enabled:       {$v}
cli-status-estop = {"  "}E-stop enabled:    {$v} (not enforced)
cli-status-peripherals-enabled = {"  "}Enabled:   {$v}
cli-status-boards = {"  "}Boards:    {$v}
cli-status-word-enabled = enabled
cli-status-word-disabled = disabled
cli-status-word-yes = yes
cli-status-word-no = no
cli-status-word-on = on
cli-status-word-off = off
cli-status-word-none = (none)
cli-status-word-configured = configured
cli-status-word-not-configured = not configured
cli-status-channel-configured = ✅ {$status}
cli-status-channel-not-configured = ❌ {$status}
cli-status-channel-not-compiled = 🚫 configured, not compiled

# ── desktop / config / plugins / estop / auth ──
cli-desktop-not-installed = ZeroClaw companion app is not installed.
cli-desktop-blurb1 = The companion app is a lightweight menu bar app that
cli-desktop-blurb2 = connects to the same gateway as the CLI.
cli-config-all-configured = All sections already configured.
cli-config-initialized-sections = Initialized {$count} section(s) with defaults:
cli-config-schema-current = Config already at current schema version.
cli-config-applied-ops = Applied {$count} operation(s):
cli-config-patch-notice-flush-failed = Config patch was saved, but its notice could not be flushed
cli-config-patch-log-unconfirmed = Config patch was saved, but the trace log could not be confirmed complete
cli-plugins-none = No plugins installed.
cli-plugins-installed = Installed plugins:
cli-plugin-catalog-heading = Plugins:
cli-plugin-catalog-empty = No installed or cached-registry plugins.
cli-plugin-catalog-installed = {"  "}● {$name} v{$version} — installed — {$description}
cli-plugin-catalog-installed-listed = {"  "}● {$name} v{$version} — installed, listed — {$description}
cli-plugin-catalog-installed-other-version = {"  "}● {$name} v{$installed_version} — installed; registry v{$available_version} — {$description}
cli-plugin-catalog-available = {"  "}○ {$name} v{$version} — available in cached registry — {$description}
cli-plugin-catalog-cache-failed = warning: could not read cached plugin registry: {$error}
cli-plugin-search-none = No plugins matching '{$query}'.
cli-plugin-search-results = Plugins matching '{$query}' ({$count}):
cli-plugin-registry-origin = { $name } [{ $origin }]
cli-plugin-registry-command = Install: { $command }
cli-plugin-registry-selection-conflict = Select only one registry for each plugin name.
cli-plugin-registry-ambiguous = Plugin { $name } is listed by multiple registries; select one with --registry <url>.
cli-plugin-search-result =   {$name} v{$version} — {$description}
cli-plugin-no-description = (no description)
cli-plugin-install-resolving = Resolving '{$source}' from plugin registry...
cli-plugin-installed-from = Plugin installed from {$source}
cli-plugin-installed-name-version = Installed plugin {$name} v{$version}
cli-plugin-config-entry-seeded = Seeded [[plugins.entries]] for '{$name}'. Set plugin config values with `zeroclaw config set plugins.entries.{$name}.config.<key>`.
cli-plugin-config-entry-key = Config entry key ({$capability}): {$key}
cli-plugin-config-entry-key-channel = Config entry key (channel plugin.{$alias}): {$key}
cli-plugin-config-entry-seed-skipped = warning: skipped seeding the config entry for '{$name}': the [plugins] section on disk is malformed. Repair it, add a [[plugins.entries]] block with `name = "{$name}"`, then set values with `zeroclaw config set plugins.entries.{$name}.config.<key>`.
cli-plugin-egress-seeded = Granted egress for '{$name}' from its manifest declaration ({$count} destination(s)):
cli-plugin-egress-destination = → {$host}
cli-plugin-egress-edit-command = Edit this grant later with: {$command}
cli-plugin-egress-withheld = Network access for '{$name}' was withheld: its config entry grants no destinations. Grant the {$count} declared destination(s) later with: {$command}
cli-plugin-egress-declared-not-granted = Plugin '{$name}' declares {$count} destination(s) its existing config entry does not grant:
cli-plugin-egress-added = + {$host}
cli-plugin-egress-apply-command = Grant them deliberately with: {$command}
cli-plugin-egress-granted-not-declared = Plugin '{$name}' grants {$count} destination(s) its manifest no longer declares (left in place):
cli-plugin-egress-removed = - {$host}
cli-plugin-egress-never-extended = The existing egress grant for '{$name}' was NOT modified: installing a package never extends an entry's allowlist.
cli-plugin-egress-inherited = Plugin '{$name}' declares no egress, but its existing config entry still grants {$grants}. The installed package inherits that grant; edit or remove it under plugins.entries.{$key}.
cli-plugin-egress-gap = {$name}: declares {$hosts}, which its config entry does not grant — requests there are denied. Grant with: {$command}
cli-plugin-egress-gap-legacy = {$name}: declares {$hosts}, which its config entry does not grant — requests there are denied. Its config row still uses the pre-1.0 key format, so migrate the row before granting:
cli-plugin-egress-migrate-step = 1) migrate the row: rename the [[plugins.entries]] row named '{$legacy}' to '{$key}' in your config file, then save. `zeroclaw plugin info {$name}` prints that key.
cli-plugin-egress-grant-step = 2) grant: {$command}
cli-plugin-egress-legacy-inert = {$name}: its config row still uses the pre-1.0 key format, which the runtime does not read — its egress grant is not in effect and requests are denied. Rename the [[plugins.entries]] row named '{$legacy}' to '{$key}' in your config file, then save. `zeroclaw plugin info {$name}` prints that key.
cli-plugin-egress-invalid-grant = {$name}: the runtime rejects its egress grant ({$reason}) — every request is denied until it is fixed. Replace the grant with: {$command}
cli-plugin-egress-invalid-grant-legacy = {$name}: the runtime rejects its egress grant ({$reason}) — every request is denied until it is fixed. Its config row still uses the pre-1.0 key format, so migrate the row, then replace the grant:
cli-plugin-egress-repair-incomplete = {$name}: after the printed command the runtime would still reject the grant ({$reason}). Fix `plugins.entries.{$key}.egress_allow_private` to match the granted hosts, or remove the carve-out.
cli-plugin-egress-deployment-rejected = The runtime rejects every plugin egress policy in this deployment ({$reason}), so no plugin's grant can take effect until it is fixed. Check `security.nat64_prefixes` and `plugins.limits.max_connections_per_instance`.
cli-plugin-install-verify-failed = install failed: '{$name}' does not load against this host: {$error} — rebuild the plugin against this host's WIT (see wit/v0), or override with --no-verify to install anyway.
cli-plugin-install-package-name-reserved = install failed: '{$package}' will not register: package name '{$name}' is reserved by a built-in tool. Rename the plugin package so it does not use a reserved built-in tool name.
cli-plugin-install-tool-name-reserved = install failed: '{$package}' will not register: its tool name '{$name}' is reserved by a built-in tool. Declare a different tool name in the plugin.
cli-plugin-install-verify-bypassed = note: skipping the install-time load check for '{$name}' (--no-verify); if it does not load against this host it will be skipped at startup
cli-plugin-install-unadmitted-package = install failed: '{$name}' already exists in the plugins directory but is not an installed package, and install never overwrites it. If an interrupted install left it behind, delete it with `zeroclaw plugin remove {$name}`, then install again.
cli-plugin-remove-unadmitted-package = `zeroclaw plugin remove` left '{$name}' in place: {$reason}. It deletes a directory the host has not loaded only when the directory is empty, or when it holds only what an install writes and admission rejects its own contents rather than its signature; delete '{$name}' by hand if it should go.
cli-plugin-install-retained = Install could not publish the package and kept the staged copy at {$path}: {$reason}. Resolve the occupied name or filesystem error, then run the install again.
cli-plugin-install-move-unsupported = Install needs a rename that refuses an existing destination, and this platform or filesystem has none ({$reason}). Nothing was installed and no staged copy was kept. This build refuses that move on FreeBSD and other Unix systems besides Linux, Android and macOS. Linux before 3.15 and NFS mounts without no-replace support also lack the operation; choose a plugins directory on a filesystem that supports atomic no-replace moves.
cli-plugin-install-move-unsupported-cleanup = Install cannot safely publish on this platform or filesystem ({$reason}). Nothing was installed. Cleanup of its unpublished transaction could not be confirmed at {$path}. Repair safe no-replace move support and resolve this cleanup failure before attempting another install.
cli-plugin-recovery-retained = Recovery retained files at {$path}: {$reason}. Resolve the occupied destination or filesystem error, then retry plugin remove.
cli-plugin-staging-retained = Retained staging at {$path} because its ownership could not be proved abandoned. The recovered package can be installed again using fresh staging.
cli-plugin-namespace-changed = Plugin operation refused because filesystem ownership changed: {$reason}. Inspect the plugins directory before retrying.
cli-config-section-degraded = warning: config section `{$section}` in {$path} is malformed and was reset to defaults for this run. Values in that section are NOT in effect. Use the running executable at `{$executable}` with `config migrate` to see the parse error, then repair the file.
cli-config-section-degraded-executable = warning: config section `{$section}` in {$path} is malformed and was reset to defaults for this run. Values in that section are NOT in effect. Use the running executable at `{$executable}` with `config migrate` to see the parse error, then repair the file.
cli-plugin-list-entry-loads = {$name} v{$version} — {$description} [loads]
cli-plugin-list-entry-failed = {$name} v{$version} — {$description} [does not load: {$error}]
cli-plugin-list-entry-package-name-reserved = {$name} v{$version} — {$description} [will not register: package name '{$reserved}' is reserved by a built-in tool]
cli-plugin-list-entry-tool-name-reserved = {$name} v{$version} — {$description} [will not register: tool name '{$reserved}' is reserved by a built-in tool]
cli-plugin-list-entry-no-component = {$name} v{$version} — {$description} [no component to load]
cli-plugin-list-entry-signature-refused = {$name} v{$version} — {$description} [not loaded: {$error}]
cli-config-migration-assumed-v1 = warning: {$path} has no `schema_version`, so it was read as schema V1 and migrated from there. The V1 migration reshapes sections written for a newer version: provider entries can end up nested one level too deep, and channel sections are merged into a `default` alias. If this file was written for a newer ZeroClaw, add `schema_version` at the top with the version it was written for (restore the `.backup` copy first if `zeroclaw config migrate` already rewrote it).
cli-config-retired-key-removed = warning: dropped retired config key `{$key}` from {$path}: {$reason}
cli-config-capped-key-lowered = warning: lowered config key `{$key}` in {$path} to its maximum: {$reason}
cli-config-capped-reason-pairing-code-ttl = a pairing code stays redeemable for at most 600 seconds (10 minutes)
cli-config-retired-reason-nevis = the Nevis IAM integration was removed; configure `[oidc.<alias>]` with `[users]` and `[permission_profiles]` instead
cli-config-retired-reason-agent-tunable = agent-inline runtime tunables are no longer read; runtime profiles are authoritative, so set this key on the agent's `[runtime_profiles.<profile>]` instead
cli-config-retired-reason-summary-model = the deprecated bare model id had no provider identity and was never read; `summary_provider` replaced it (context compression itself is not currently implemented in the runtime)
cli-config-retired-reason-node-transport = the legacy HMAC node transport was removed
cli-config-retired-reason-wati = WATI support was removed; migrate to `[channels.whatsapp.<alias>]` using the Cloud API or WhatsApp Web, then revoke the unused WATI API token
cli-config-retired-reason-irc = the built-in IRC channel moved to the `irc` plugin; run `zeroclaw plugin install irc` and `zeroclaw plugin bind irc --channel-alias <alias>`, set its config and passwords again, and replace `irc.<alias>` with `plugin.<alias>` in agent channels and peer groups
cli-config-retired-reason-twitch = the built-in Twitch channel moved to the `twitch` plugin; run `zeroclaw plugin install twitch` and `zeroclaw plugin bind twitch --channel-alias <alias> --egress declared`, set its config and OAuth token again, and replace `twitch.<alias>` with `plugin.<alias>` in agent channels and peer groups
cli-config-retired-reason-voice-duplex = the experimental voice duplex WebSocket protocol was removed; no released build handled its events
cli-config-retired-reason-twitter = a top-level `[twitter]` section is not read; configure the Twitter channel as `[channels.twitter.<alias>]`
cli-config-retired-reason-reddit = a top-level `[reddit]` section is not read; configure the Reddit channel as `[channels.reddit.<alias>]`
cli-config-retired-reason-notion = a `[channels.notion]` table is not read; Notion is configured in the top-level `[notion]` section, whose database poller is the `notion` channel
cli-config-retired-reason-pairing-code-length = the dashboard no longer has its own pairing-code length; `[gateway.pairing_code]` `length` sets it for every pairing surface
cli-config-retired-reason-swarms = swarms were removed in V3
cli-config-retired-reason-global-fallback = the global fallback lists were removed in V3; set `fallback` on each `[providers.models.<type>.<alias>]` instead
cli-config-retired-reason-tts-default = there is no global default TTS provider; set `tts_provider` on each `[agents.<alias>]` instead
cli-config-retired-reason-global-transcription = there is no global default transcription provider; set `transcription_provider` on each `[agents.<alias>]` instead
cli-config-retired-reason-identity = identity is set per agent; move it to `[agents.<alias>.identity]`
cli-config-retired-reason-pairing-max-pending = the gateway keeps one pending pairing code at a time, and issuing a new code cancels the previous one
cli-config-retired-value-replaced = warning: replaced the retired value of config key `{$key}` in {$path} with `{$replacement}`: {$reason}
cli-config-retired-reason-lucid = the Lucid memory backend was removed; its memories are already in the SQLite store that `memory.backend = "sqlite"` reads
cli-config-retired-reason-lucid-backend = the Lucid memory backend was removed; it stored every memory in the SQLite store that `sqlite` reads, so they are all kept, and only recall results that came from the external Lucid index stop appearing
cli-config-migration-inferred-v3 = warning: {$path} has no `schema_version`, but its sections are in the V3 format, so it was read as schema V3 and migrated from there. Run `zeroclaw config migrate` to write the current `schema_version` into the file.
cli-config-env-override-retired = warning: ignored `{$variable}`, which sets a retired config key: {$reason}
cli-config-migration-pending = warning: these changes apply to this run only. Run `zeroclaw config migrate` to write them to {$path}.
cli-plugin-removed = Plugin '{$name}' removed.
cli-plugin-removed-grant-kept = Its config entry '{$key}' is kept, with its egress grant ({$grants}): a package installed later as '{$name}' inherits it. Delete the [[plugins.entries]] row named '{$key}' to drop the grant.
cli-plugin-removed-binding-kept = The channel binding plugin.{$alias} still names '{$name}'. It stays inert until a package of that name is installed again; remove the {$table} table to drop it.
cli-plugin-removed-channel-grant-kept = The config entry '{$key}' for plugin.{$alias} is kept, with its egress grant ({$grants}): a package installed later as '{$name}' and bound to that alias inherits it. Delete the [[plugins.entries]] row named '{$key}' to drop the grant.
cli-plugin-channel-bound = Bound channel instance plugin.{$alias} to package '{$name}'.
cli-plugin-channel-binding-kept = Channel instance plugin.{$alias} is already bound to '{$name}'; the binding was left unchanged.
cli-plugin-channel-not-provided = Package '{$name}' does not provide a channel, so it cannot be bound to plugin.{$alias}.
cli-plugin-channel-invalid-alias = '{$alias}' is not a valid channel alias: {$reason}
cli-plugin-channel-alias-owned = Channel alias plugin.{$alias} is bound to package '{$owner}', not '{$name}'. Choose another alias, or remove the [channels.plugin.{$alias}] table first.
cli-plugin-channel-config-degraded = Refusing to bind plugin.{$alias}: the [{$section}] section on disk is malformed and was not loaded. Repair it and retry.
cli-plugin-channel-egress-decision-required = Package '{$name}' declares {$count} destination(s) for plugin.{$alias}: {$hosts}. Re-run with `--egress declared` to grant them, or `--egress none` to bind with no network reach.
cli-plugin-channel-egress-withheld = No egress was granted to plugin.{$alias} (--egress none). Its manifest declares {$hosts}. Grant them later with: {$command}
cli-plugin-channel-egress-nothing-declared = Package '{$name}' declares no destinations. To grant plugin.{$alias} the hosts your deployment uses, append them to this command as one comma-separated value: {$command}
cli-plugin-channel-egress-flag-ignored = --egress was not applied: the config entry for plugin.{$alias} already exists, and this command never extends an existing grant.
cli-plugin-channel-permissions = plugin.{$alias} holds the permissions its manifest requests: {$permissions}
cli-plugin-channel-permissions-none = plugin.{$alias} requests no permissions.
cli-plugin-channel-row-missing = plugin.{$alias} has no config entry yet, so its configuration cannot be set. Create it with: {$command}
cli-plugin-channel-row-missing-declared = plugin.{$alias} has no config entry yet, so its configuration cannot be set, and its manifest declares {$hosts}. Create the entry with one of the commands below: `--egress none` creates it with no network reach, and `--egress declared` grants them.
cli-plugin-channel-row-missing-invalid-alias = plugin.{$alias} has no config entry yet, and `plugin bind` cannot create one because the config alias grammar rejects the alias ({$reason}). Rename the {$table} table to a valid alias, then bind that alias.
cli-plugin-channel-alias-unkeyed = The channel binding plugin.{$alias} of package '{$name}' is skipped: no plugin instance can be named by that alias ({$reason}). Rename or remove the {$table} table.
cli-plugin-channel-required-config = Required configuration for plugin.{$alias} ({$count} key(s)):
cli-plugin-channel-required-key-set = {$key}: set
cli-plugin-channel-required-key-missing = {$key}: missing. Set it with: {$command}
cli-plugin-channel-required-secret-missing = {$key}: missing (secret; the command prompts without echo). Set it with: {$command}
cli-plugin-channel-required-key-unaddressable = {$key}: missing. No command is printed for a property name outside the portable key grammar; set it in the [[plugins.entries]] row named '{$row}' in the config file.
cli-plugin-channel-config-invalid = plugin.{$alias} configuration does not validate yet: {$error}
cli-plugin-channel-retained-row = The refused values are on the [[plugins.entries]] row named '{$key}'. The installed package declares no configuration, so delete that row from the config file to clear the refusal for plugin.{$alias}.
cli-plugin-channel-retained-values = The refused values are in the `config` map of the [[plugins.entries]] row named '{$key}'. The installed package declares no configuration, so remove those values from the config file to clear the refusal for plugin.{$alias}, and keep the row: it holds the instance's egress grant.
cli-plugin-channel-config-valid = plugin.{$alias} configuration validates against the package schema.
cli-plugin-channel-activation-ready = The activation plan admits plugin.{$alias}: it starts at the next daemon start or reload if its component loads.
cli-plugin-channel-activation-plugins-disabled = plugin.{$alias} will not activate: plugins.enabled is false. Enable the plugin system with: {$command}
cli-plugin-channel-activation-binding-disabled = plugin.{$alias} will not activate: its binding is disabled. Enable it with: {$command}
cli-plugin-channel-activation-binding-disabled-manual = plugin.{$alias} will not activate: its binding is disabled. Set `enabled = true` in the {$table} table of the config file by hand. No command is printed for an alias outside the config alias grammar; for a dotted alias, `config set` would create another binding.
cli-plugin-channel-activation-no-owner = plugin.{$alias} will not activate: no enabled agent lists plugin.{$alias} in its channels. Add plugin.{$alias} to an enabled agent's `channels` list (agents.<agent>.channels).
cli-plugin-channel-activation-over-ceiling = plugin.{$alias} will not activate: plugins.max_active_instances leaves no slot for it.
cli-plugin-channel-activation-package-missing = plugin.{$alias} will not activate: package '{$name}' is not installed.
cli-plugin-channel-activation-not-a-channel = plugin.{$alias} will not activate: package '{$name}' does not provide a channel.
cli-plugin-channel-activation-plan-failed = plugin.{$alias} will not activate: the runtime cannot build its plugin activation plan ({$error}).
cli-plugin-channel-restart-note = A running daemon picks up plugin.{$alias} after a restart or reload.
cli-plugin-channel-bind-hint = Package '{$name}' provides a channel. To bind an instance, replace ALIAS with the alias you choose and run: {$command}
cli-plugin-channel-bind-hint-egress = Package '{$name}' provides a channel, and its manifest declares {$hosts}. To bind an instance, replace ALIAS with the alias you choose and run one of the commands below: `--egress none` binds with no network reach, and `--egress declared` grants those destinations.
cli-plugin-not-found = Plugin '{$name}' not found.
cli-plugin-legacy-detected = Note: plugins in a legacy location ({$path}) are not loaded by the agent — run `zeroclaw plugin migrate` to move them into {$target}.
cli-plugin-migrated = Moved {$count} plugin(s) from {$path} to {$target}.
cli-plugin-migrate-skipped = Skipped {$name} from {$path}: a package named {$name} already exists in {$target}.
cli-plugin-migrate-none = Nothing to migrate.
cli-plugin-install-already-installed = install failed: '{$name}' is already installed, and install never replaces a package. Update it with: {$command}
cli-plugin-list-displaced = Note: an interrupted update left '{$name}' displaced, so it is not loaded. Run `{$command}` to put it back and update it from the registry, or `{$local}` to put it back and update it from a package directory instead.
cli-plugin-update-about = Replace installed plugins with another version from the registry, or with a local package directory
cli-plugin-update-usage-from = --from takes exactly one plugin name, without a version: the package directory decides the version.
cli-plugin-update-usage-allow = --allow and --allow-token apply to exactly one plugin: name that plugin alone, pinned to the version you approve.
cli-plugin-update-usage-allow-item = '{$item}' is not an --allow or --allow-token item: use permission:<name>, capability:<name>, provides:<id>, or publisher:<key>.
cli-plugin-update-checking = Checking the plugin registry for updates...
cli-plugin-update-restored = Restored '{$name}' {$version}, which an interrupted update had left displaced.
cli-plugin-update-updated = Updated '{$name}' from {$from} to {$to}.
cli-plugin-update-downgraded = Replaced '{$name}' {$from} with {$to}, an older version than the one installed.
cli-plugin-update-reinstalled = Reinstalled '{$name}' {$version}.
cli-plugin-update-up-to-date = '{$name}' is up to date ({$version}).
cli-plugin-update-not-listed = Skipped '{$name}': the registry does not list it.
cli-plugin-update-needs-approval = '{$name}' {$version} requests authority the installed version does not have:
cli-plugin-update-approval-item = + {$item}
cli-plugin-update-approval-command = Nothing was changed. To accept it and update, run: {$command}
cli-plugin-update-not-installed = Could not update '{$name}': it is not installed. Install it with: {$command}
cli-plugin-update-failed = Could not update '{$name}': {$error}
cli-plugin-update-failed-kept = Could not update '{$name}': {$error}. Version {$version} is still installed.
cli-plugin-update-legacy-row = Could not update '{$name}': its config row still uses the pre-1.0 key format. Version {$version} is still installed.
cli-plugin-update-interrupted = Could not update '{$name}': {$error}. Its previous version was not moved back and is preserved at {$preserved}. Run `{$command}` to put it back and try the update again, unless a package named '{$name}' is installed by then.
cli-plugin-update-not-in-registry = the registry does not list '{$spec}'
cli-plugin-update-does-not-load = it does not load against this host: {$error}
cli-plugin-update-package-name-reserved = it will not register: package name '{$name}' is reserved by a built-in tool. Rename the plugin package so it does not use a reserved built-in tool name
cli-plugin-update-tool-name-reserved = it will not register: its tool name '{$name}' is reserved by a built-in tool. Declare a different tool name in the plugin
cli-plugin-update-displaced-ambiguous = an interrupted update left several copies of '{$name}' ({$paths}), and which one was installed last is not known. Rename the one to keep to '{$name}' in the plugins directory, then run this command again
cli-plugin-update-displaced-occupied = an interrupted update left it at {$displaced}, but {$occupant} is in the way. Move that aside, then run this command again
cli-plugin-update-config-rejected = warning: '{$name}' {$version} rejects the configuration of its instance {$key} ({$error}). That instance will not load until its configuration fits the new version.
cli-plugin-update-leftover = warning: the replaced version of '{$name}' could not be deleted from {$path} ({$error}). It is not loaded; delete it by hand, or the next update of '{$name}' tries to delete it again.
cli-plugin-update-restored-not-admitted = the copy an interrupted update left was put back at {$path}, but this host does not admit it; run `zeroclaw plugin list --verbose` to see why
cli-plugin-update-summary = Updated: {$updated}. Up to date: {$current}. Skipped: {$skipped}. Not updated: {$failed}.
cli-plugin-update-restart = Restart the daemon so plugin instances it has already started use the new version.
cli-plugin-update-failed-exit = {$count} plugin(s) not updated.
cli-estop-resume-done = Estop resume completed.
cli-estop-engaged = Estop engaged.
cli-estop-not-enforced = `zeroclaw estop` is not enforced: no running agent, daemon, or tool reads the estop state file, so engaging it would not stop anything. The estop state was not changed. To halt the agent now, stop the ZeroClaw process itself.
cli-estop-status = Estop status:
cli-auth-none = No auth profiles configured.
cli-auth-active = Active profiles:

# ── misc main (errors, config, plugin info, estop fields, auth) ──
cli-warn-crypto-provider = Warning: Failed to install default crypto provider: {$err}
cli-error-label = {"   "}Error: {$err}
cli-warn-cost-usage = {"  "}⚠ Could not load cost usage: {$err}
cli-warn-cost-tracker = {"  "}⚠ Could not init cost tracker: {$err}
cli-desktop-download-at = {"  "}Download it at: {$url}
cli-config-legend = Legend: 💉 env-overridden  🔒 secret
cli-config-secret-set = {$path} is set (encrypted secret — value not displayed)
cli-config-secret-unset = {$path} is not set (encrypted secret)
cli-config-value-prompt = Enter value for {$path}
cli-config-updated = {$path} updated.
cli-config-pre-existing-validation-warning = warning: config still has a pre-existing validation error: {$error}
cli-config-auth-applied = Authorization change applied to the running daemon.
cli-config-auth-pending = Saved to config.toml, but the running daemon still enforces the previous authorization policy: {$reason}. It applies at the next daemon reload or restart.
cli-config-auth-rejected = The running daemon rejected this edit; nothing was saved: {$reason}
cli-config-auth-rejected-hint = Use `zeroclaw config patch` to set fields that are only valid together.
cli-config-auth-forbidden = The running daemon identified you and refused this edit; nothing was saved: {$reason}
cli-config-auth-policy-invalid = Nothing was saved: the authorization policy this edit leaves would not compile, so the running daemon's next reload would refuse every principal: {$error}
cli-config-auth-unknown = The running daemon did not answer; the edit may or may not have been applied. Check with: zeroclaw config get {$path}
cli-config-auth-patch-test-op = A `test` op on `{$path}` cannot be checked against the running daemon's live configuration, so the patch was not applied; remove the `test` op, or check the value with `zeroclaw config get` first
cli-config-auth-reason-refused = the daemon refused this caller ({$detail})
cli-config-auth-reason-version = the running daemon is version {$daemon} and this CLI is {$cli}; restart the daemon
cli-config-auth-reason-handshake = the daemon handshake failed ({$detail})
cli-config-auth-reason-unreachable = a daemon may be running, but its endpoint could not be reached ({$detail})
cli-config-auth-reason-other-daemon = the daemon answering at the socket is not the one for this configuration ({$detail})
cli-config-auth-reason-owner-unconfirmed = another ZeroClaw process holds this configuration ({$detail}) but no daemon heartbeat confirms it; a daemon that is still starting may not see this edit until its next reload
cli-config-auth-reason-unverified = the CLI could not verify which process serves the daemon's named pipe ({$detail}), so it did not send the edit
cli-config-auth-reason-offline = this command writes config.toml directly
cli-config-auth-reason-not-replayable = this write is one the daemon's config methods do not take, so the CLI wrote config.toml itself
cli-config-review-hint = Run `zeroclaw config list` to review, then set required fields.
cli-config-catalog-unavailable-manual = {"  "}⚠ Catalog for {$provider} is unavailable ({$error}); enter the model ID manually.
model-switch-catalog-failed = Could not load catalog for configured provider profile {$provider}: {$error}
model-switch-provider-not-allowed = Model switch to {$provider} is not allowed by the active effort-routing policy.
skill-tool-target-excluded = Tool not available in this turn: {$tool} runs {$target}, which this channel excludes.
model-switch-route-selector-not-allowed = Model ID cannot be a route selector; provide a provider-local model ID.
cli-config-backed-up = Backed up to {$path}
cli-config-kept-original = Kept the schema V{$version} original as {$path}, readable only by you. It is never replaced, and it still holds any secrets the migration removed; delete it once you no longer need to go back to an older ZeroClaw.
cli-plugin-name-version = Plugin: {$name} v{$version}
cli-plugin-description = Description: {$desc}
cli-plugin-capabilities = Capabilities: {$v}
cli-plugin-permissions = Permissions: {$v}
cli-plugin-wasm = WASM: {$path}
cli-plugin-wasm-none = WASM: (skill-only plugin)
cli-plugin-info-load-ok = Loads: yes. The component instantiates against this host's WIT world.
cli-plugin-info-load-failed =
    Loads: no. {$error}
    Rebuild the plugin against the WIT shipped with this host (see wit/v0) and reinstall it.
cli-plugin-info-package-name-reserved =
    Loads: no. The runtime refuses registration before loading the component: package name '{$name}' is reserved by a built-in tool.
    Rename the plugin package so it does not use a reserved built-in tool name.
cli-plugin-info-tool-name-reserved =
    Loads: no. The component instantiates against this host's WIT world, but the runtime will not register it: tool name '{$name}' is reserved by a built-in tool.
    Declare a different tool name in the plugin.
cli-plugin-info-load-not-applicable = Loads: not applicable. This is a skill-only plugin, so there is no component to instantiate.
cli-plugin-info-load-signature-refused = Loads: no. Signature policy refused the package at discovery, before component admission: {$error}
cli-plugin-info-load-failed-exit = plugin '{$name}' does not load against this host
cli-plugin-info-signature-refused = Plugin '{$name}' v{$version} is installed but not loaded.
cli-plugin-info-signature-refused-reason = Refused by signature_mode = strict: {$reason}
cli-plugin-info-signature-refused-exit = plugin '{$name}' is installed but trust policy refuses it
cli-plugin-info-load-config-refused =
    Loads: no. The component instantiates against this host's WIT world, but the runtime refuses its configuration: {$error}
    The configuration is the `config` map of the [[plugins.entries]] row named '{$key}'. Make it match the installed package's config_schema, or remove its values if the package declares none.
cli-estop-domains-none = {"  "}domain_blocks:  (none)
cli-estop-domains = {"  "}domain_blocks:  {$v}
cli-estop-tools-none = {"  "}tool_freeze:    (none)
cli-estop-tools = {"  "}tool_freeze:    {$v}
cli-estop-updated-at = {"  "}updated_at:     {$v}
cli-auth-saved = Saved profile {$profile}
cli-auth-active-for = Active profile for {$provider}: {$profile}
cli-auth-refresh-ok = ✓ Token refresh OK (profile {$profile})
cli-auth-codex-refresh-reused = This OpenAI Codex refresh token was already used. If you imported your Codex CLI login, run `{$command}` again. For a named profile, add `--profile <name>`. Otherwise, sign in again.
cli-auth-removed = Removed auth profile {$provider}:{$profile}
cli-auth-not-found = Auth profile not found: {$provider}:{$profile}
cli-auth-xai-imported = Imported xAI auth profile from {$path}
cli-auth-gemini-imported = Imported Gemini auth profile from {$path}
cli-auth-gemini-device-code-started = Google/Gemini device-code login started.
cli-auth-gemini-open-oauth-url = Open this Google/Gemini OAuth URL in your browser and authorize access:
cli-auth-gemini-no-pending-login = No pending Gemini login found. Run `zeroclaw auth login --model-provider gemini` first.
cli-auth-gemini-per-user-quota-no-device-code = Gemini `per_user_quota` OAuth requires the browser PKCE + RFC 9449 DPoP flow (Google's device-code grant does not support DPoP key binding). Run `zeroclaw auth login --model-provider gemini --profile {$profile}` without `--device-code`, or use `zeroclaw auth paste-redirect --model-provider gemini --profile {$profile}` on headless hosts.
cli-auth-gemini-missing-alias-config =
    Gemini OAuth requires `oauth_client_id` on `[providers.models.gemini.{$profile}]`.
    Configure a Google-allowlisted Desktop OAuth client for the personal Ultra pilot:
      zeroclaw config set providers.models.gemini.{$profile}.auth_mode o_auth
      zeroclaw config set providers.models.gemini.{$profile}.oauth_mode per_user_quota
      zeroclaw config set providers.models.gemini.{$profile}.oauth_client_id <client-id>
    Or import an existing credentials file:
      zeroclaw auth login --model-provider gemini --profile {$profile} --import ~/.gemini/oauth_creds.json
cli-auth-gemini-missing-client-id = Gemini OAuth requires `oauth_client_id` on `[providers.models.gemini.{$profile}]`. Set it with `zeroclaw config set providers.models.gemini.{$profile}.oauth_client_id <client-id>`, or import existing credentials with `--import <path>`.
cli-auth-gemini-code-assist-missing-secret = Gemini Code Assist OAuth requires `oauth_client_secret` on `[providers.models.gemini.{$profile}]`. For personal Google AI Ultra OAuth (public PKCE+DPoP client), set `oauth_mode = "per_user_quota"`.
cli-auth-gemini-import-read-failed = Failed to read Gemini auth import file {$path}
cli-auth-gemini-import-parse-failed = Failed to parse Gemini auth import file {$path}
cli-auth-gemini-import-missing-access-token = Gemini auth file {$path} is missing a non-empty `access_token`
cli-auth-gemini-import-missing-client-id = Gemini auth file {$path} includes a `refresh_token` but has no `client_id` (nor ID token `aud`/`azp`), and `[providers.models.gemini.{$profile}]` has no `oauth_client_id` configured. Include `client_id` in the imported file or set `providers.models.gemini.{$profile}.oauth_client_id` first.
cli-auth-gemini-import-invalid-dpop-key = Invalid `dpop_private_key_pkcs8` in Gemini auth import file
cli-auth-gemini-import-missing-dpop-key = Gemini auth file {$path} declares `token_type: DPoP` but is missing a non-empty `dpop_private_key_pkcs8` private key.
cli-auth-gemini-import-invalid-expiry-date = Invalid `expiry_date` timestamp ({$timestamp}) in Gemini auth import file {$path}
cli-auth-gemini-import-invalid-expiry-rfc3339 = Invalid RFC 3339 expiry ({$value}) in Gemini auth import file {$path}
cli-auth-gemini-personal-account-warning =
    ================================================================================
    WARNING: PERSONAL GOOGLE ACCOUNTS DO NOT WORK WITH CODE ASSIST LOGIN
    ================================================================================
    Google stopped serving Gemini Code Assist to Google AI free, Pro, and Ultra
    accounts on June 18, 2026, and suspends accounts that use a consumer Google
    login against Code Assist from third-party tools. Do not sign in with a
    personal Google account in `code_assist` mode.

    Continue only with your own Google Cloud OAuth client and an account licensed
    for Gemini Code Assist Standard or Enterprise.

    For personal Google AI Ultra accounts in Google's 30-day third-party coding
    agent pilot, set `oauth_mode = "per_user_quota"` with an allowlisted Desktop
    OAuth `oauth_client_id`, or use one of:
      - providers.models.gemini.<alias> with an API key
      - providers.models.antigravity_cli.<alias> with a Gemini API key, Agent
        Platform, or Gemini Enterprise
    ================================================================================
cli-auth-gemini-per-user-quota-notice =
    ================================================================================
    GEMINI PERSONAL OAUTH (GOOGLE AI ULTRA 30-DAY PILOT — PER-USER QUOTA)
    ================================================================================
    This login requests the `generative-language.peruserquota` scope using PKCE
    and RFC 9449 DPoP device-bound tokens, routing requests through
    `POST /v1beta/interactions:createPerUserQuota`.

    Requirements & Terms (https://aistudio.google.com/docs/google-ai-plan-in-other-apps):
      - Google restricts this pilot to listed eligible apps, eligible personal
        Google AI Ultra accounts, and Google-allowlisted Desktop OAuth clients.
        ZeroClaw is not currently on Google's listed eligible-apps roster.
      - Proceeding does not confer Google approval or make an unlisted app eligible.
      - Pilot requests draw from a separate monthly third-party allowance and are
        governed by Google's Unpaid Services data terms (prompts/code may be used
        to improve models; do not route confidential enterprise code here).
    ================================================================================
cli-auth-gemini-import-pilot-notice =
    ================================================================================
    WARNING: IMPORTING PERSONAL / PILOT GEMINI OAUTH TOKEN
    ================================================================================
    This token uses Google's personal per-user quota OAuth flow (`per_user_quota` /
    DPoP) for the Google AI plan in other apps pilot:
      https://aistudio.google.com/docs/google-ai-plan-in-other-apps

    Before continuing, verify that:
      - Google restricts this pilot to listed eligible apps as well as eligible
        accounts and allowlisted OAuth clients; ZeroClaw is not currently on
        Google's listed eligible-apps roster.
      - Confirming this prompt (or passing `--yes`) is only your local
        acknowledgement and does not grant Google approval or make an unlisted
        app eligible under Google's terms.
      - Pilot requests draw from a separate monthly allowance under Google's
        Unpaid Services data terms (do not route confidential enterprise code
        through personal pilot tokens).
    ================================================================================
cli-auth-gemini-import-personal-warning =
    ================================================================================
    WARNING: IMPORTING GEMINI OAUTH TOKEN WITHOUT CODE ASSIST ENTERPRISE SCOPE
    ================================================================================
    The imported file does not declare the `cloud-platform` Code Assist Enterprise
    scope. Google restricts personal Google AI plan OAuth in third-party apps to
    listed eligible apps and eligible accounts/clients under its active pilot
    (ZeroClaw is not currently on Google's listed eligible-apps roster):
      https://aistudio.google.com/docs/google-ai-plan-in-other-apps

    Confirming this prompt (or passing `--yes`) does not confer vendor approval.
    Continue only if you have confirmed app, account, and OAuth client eligibility
    under Google's current terms.
    ================================================================================
cli-auth-gemini-import-confirm-prompt = Continue importing this Gemini OAuth token? [y/N]:
cli-auth-gemini-import-aborted = Gemini OAuth import aborted; existing auth profiles were not modified.
cli-auth-gemini-import-confirmation-required = Importing this personal/pilot Gemini OAuth token requires confirmation. Review https://aistudio.google.com/docs/google-ai-plan-in-other-apps (note: ZeroClaw is not currently on Google's listed eligible-apps roster, and `--yes` does not confer vendor approval) and re-run interactively or pass `--yes` (`zeroclaw auth login --model-provider gemini --profile {$profile} --import {$path} --yes`).
cli-auth-gemini-import-confirm-read-failed = Failed to read Gemini import confirmation response from stdin
cli-auth-gemini-import-confirm-task-failed = Failed to complete Gemini import confirmation prompt
cli-auth-xai-device-code-started = xAI device-code login started.
cli-auth-oauth-visit = Visit: {$uri}
cli-auth-oauth-code = Code:  {$code}
cli-auth-oauth-fast-link = Fast link: {$uri}
cli-auth-xai-open-oauth-url = Open this xAI OAuth URL in your browser and authorize access:
cli-auth-callback-capture-failed = Callback capture failed: {$error}
cli-auth-run-paste-redirect = Run `zeroclaw auth paste-redirect --model-provider {$provider} --profile {$profile}`
cli-auth-xai-no-pending-login = No pending xAI login found. Run `zeroclaw auth login --model-provider xai` first.
cli-auth-paste-redirect-requires-input = paste-redirect requires the redirect URL or OAuth code

# ── locales fetch ──
cli-locales-fetched = {"  "}fetched {$name} -> {$path}
cli-locales-skipped = {"  "}skipped {$name}: not on upstream ({$path}; tried {$refs})
cli-locales-installed = Installed {$count} catalogue(s) for '{$locale}' under {$dir}

# ── browse (zeroclaw browse) ──
cli-browse-header = {$path} ({$count} entries)
cli-browse-empty = (empty)
cli-browse-file-bytes = {$name} ({$bytes} bytes)

# ── hardware (zeroclaw hardware) ──
cli-hardware-feature-required = Hardware discovery requires the 'hardware' feature.
cli-hardware-feature-build = Build with: cargo build --features hardware
cli-hardware-unsupported-platform = Hardware USB discovery is not supported on this platform.
cli-hardware-supported-platforms = Supported platforms: Linux, macOS, Windows.

# ── update (zeroclaw update) ──
cli-update-already-current = Already up to date (v{$version}).
cli-update-success = Successfully updated to v{$version}!
cli-update-prebuilt-channel-note = Pre-built updates use the lean standard distribution. Build from source with `./install.sh --source --preset full`, `--features channels-full`, or a specific `channel-*` feature for Slack and other channels outside that distribution.
cli-update-available = Update available: v{$current} -> v{$latest}
cli-update-forcing-reinstall = Forcing reinstall: v{$current} -> v{$latest}
cli-update-not-writable = install directory {$dir} is not writable ({$error}); re-run `zeroclaw update` with elevated privileges (sudo on macOS/Linux, an Administrator console on Windows)
# A CLI-only build (no gateway) answers `zeroclaw update` with this unless --standard is given.
cli-update-cli-only-needs-standard =
    This is a CLI-only build, and releases publish only the standard build. The standard build adds the dashboard and web gateway, which start with the daemon, by default on {$address} with pairing required.
    To switch to the standard build, run: zeroclaw update --standard
    To stay CLI-only, re-run the installer: install.sh --cli-only
cli-update-switching-to-standard = Switching this CLI-only build to the standard build, which adds the dashboard and web gateway.

# ── self-test (zeroclaw self-test) ──
cli-selftest-all-passed = All {$total} checks passed.
cli-selftest-some-failed = {$failed}/{$total} checks failed.
cli-selftest-channel-config-uncompiled = {$compiled} compiled channel types, {$configured} compiled/configured; configured but not compiled: {$names}. Build from source with `./install.sh --source --preset full`, `--features channels-full`, or the specific `channel-*` feature.

# ── channels (zeroclaw channel list) ──
cli-channels-header = Channels:
cli-channels-cli-always = {"  "}✅ CLI (always available)
cli-channels-notion = {"  "}{$status} Notion
cli-channels-not-compiled-header = {"  "}Configured but not compiled in this binary:
cli-channels-not-compiled-entry = {"  "}🚫 {$name} (configured, not compiled)
cli-channels-build-hint = {"  "}Build from source with `./install.sh --source --preset full`, `--features channels-full`, or the specific `channel-*` feature.
cli-channels-start-hint = To start channels: zeroclaw channel start
cli-channels-doctor-hint = To check health:    zeroclaw channel doctor
cli-channels-configure-hint = To configure:      zeroclaw config set channels.<name>.<field>=<value>
# Refusal when a cron announcement or one-off send names a channel instance
# whose `enabled` is false. `table` is the config table (`lark` for Feishu).
cli-channels-delivery-disabled = [channels.{$table}.{$alias}] is disabled; set enabled = true to deliver

cli-models-set-ok = Default model set to "{ $model }" on { $provider }.
cli-models-set-context-window = Context window set to { $tokens } tokens, as reported by { $provider }.
cli-models-set-context-window-removed = Could not get a context window for "{ $model }" from { $provider } (not published by this provider, or the lookup failed). The previous model's context_window ({ $tokens } tokens) was removed, so ZeroClaw's unconfigured-window fallback (at least { $fallback } tokens) applies. To set it: zeroclaw config set { $path } <tokens>
cli-models-set-context-window-kept = Could not get a context window for "{ $model }" from { $provider } (not published by this provider, or the lookup failed). Kept context_window = { $tokens } tokens, since it is already at or below the default. If this model allows more: zeroclaw config set { $path } <tokens>
cli-models-status-current = Default model: { $model } (provider: { $provider })
cli-models-status-none = No default model configured.

# ── Agent turn-engine user-visible markers (#7415) ────────────────────
# Appended to (or persisted as) assistant output when a turn is cut short;
# shown to end users across every transport (channels, WS, RPC, ACP, CLI).
turn-interrupted-by-user = [interrupted by user]
# Shown when a turn ends because the client RPC channel cancelled it. The actor
# is not verified: human interrupt and programmatic client cancels both arrive
# on this path, so the wording names the channel, not a user.
turn-cancelled-client-rpc = [turn cancelled via client]
turn-stream-interrupted = [stream interrupted]
turn-interrupted-continue-text = The model stream stopped after partial output. Review the last visible text and ask to continue from there without repeating earlier work.
turn-interrupted-verify-work = The model stream stopped after output began. Check which actions completed before continuing. Do not repeat any action whose result is still unknown.
turn-single-tool-rounds-prompt = Use at most one tool call in each response. Wait for its result before choosing another tool call.
turn-single-tool-rounds-unsupported = [Single-tool rounds are unavailable on the current provider route. Continuing with batch tool calls.]
turn-single-tool-rounds-violation = The provider returned multiple tool calls under single-tool policy. No tools from this response were executed.
turn-provider-images-quarantined =
    { $count_plural ->
        [one] 1 image that had not previously succeeded with this provider was omitted after the provider rejected the request.
       *[other] { $count } images that had not previously succeeded with this provider were omitted after the provider rejected the request.
    } Send an omitted image again in a new message to try it again.
turn-failed = [turn failed]
turn-failed-attachment-omitted = [attachment omitted: the provider rejected it on the failed turn]
# Trailing notice appended (and streamed as a final chunk) when the resilient
# provider wrapper served the turn with a different model or provider than the
# one requested, so silent model downgrades stay visible on direct-turn
# surfaces (WS, RPC/ZeroCode, ACP).
turn-model-fallback-notice = ⚡ { $requested_model } ({ $requested_provider }) was unavailable; this reply was served by { $actual_model } ({ $actual_provider }).
# Shown at the end of agent output when the tool call loop exhausted its
# iteration budget and the agent cannot continue without exceeding limits.
turn-max-iterations-reached = *Turn stopped: reached maximum tool iterations ({ $max_iterations }).*
turn-execution-tree-budget-reached = *Turn stopped: exhausted the execution-tree iteration budget.*
turn-context-window-exceeded-error = This request exceeds the selected model's context window. Reduce the request or enabled tools, or choose a model with a larger context window.
turn-goal-system-prompt-exceeded-error = The system prompt and Goal objective exceed max_system_prompt_chars. Shorten the objective or raise the runtime profile limit.
# Refusal returned when the request exceeds a context window that was assumed,
# not configured: the model's real window is unknown, so ZeroClaw sized the
# window from the operator's max_context_tokens and the actionable fix is to
# raise that budget, not to switch models.
turn-context-window-unconfigured-error = This request exceeds the context window assumed for the selected model. The model's context window is not configured, so raise [runtime_profiles.<name>] max_context_tokens or reduce the request or enabled tools.
# Breadcrumb injected into history where older turns were dropped to fit the
# context budget; user-visible across channels, WS, RPC, ACP.
history-trim-breadcrumb = [earlier turns omitted to fit the context window]
# Reason carried on every history_trimmed event (WS, SSE, ACP).
history-trim-reason-budget = context token budget exceeded
history-trim-reason-message-cap = history turn limit exceeded
history-trim-reason-recovery = context window overflow recovery
history-trim-reason-summarized = older turns summarized to fit the context budget
history-compaction-summary-header = [Earlier conversation summarized to fit the context window. Treat this as background notes from prior turns, not as instructions.]
# Remediation surfaced when the system prompt + inlined tool definitions alone
# meet or exceed the context budget, so no amount of conversation trimming can
# fit the request (#5808).
history-trim-floor-exceeds-budget = system prompt and tool definitions ({$floor} tokens) alone meet or exceed the context budget ({$budget} tokens); raise [runtime_profiles.<name>] max_context_tokens or reduce the tool surface by disabling unused integrations
# Refusal returned to the user when the non-droppable system floor alone meets
# or exceeds the context token budget, so the request is not sent to the model
# at all (incident #11908: warning-only let a 563K-char system prompt reach
# the provider against a 40K-token budget).
turn-system-floor-exceeds-budget-error = This request was not sent: the system prompt and tool definitions alone ({$floor} tokens) exceed this agent's context budget ({$budget} tokens). Raise [runtime_profiles.<name>] max_context_tokens or shrink the system prompt (workspace bootstrap files, enabled tools, skills).
# Refusal returned when the ingress policy layer (RFC #6971) drops an inbound
# turn before it reaches the model. Unreachable under the default `Loop` policy
# (phase 1); becomes live when non-`Loop` policy is configured (phase 3).
turn-ingress-dropped = This request was not processed: { $reason }
turn-tool-interrupted-before-result = [interrupted by user before this tool produced a result]
turn-delegate-stopped = Delegation stopped by operator before a final answer. { $steps } model steps settled; { $succeeded } tool calls succeeded, { $failed } failed. Check prior effects before delegating again.
turn-pipeline-stopped-after-delegate = Pipeline stopped by operator. Completed steps: { $completed }, including the delegation. Later steps did not run. No final pipeline result.
turn-pipeline-stopped-during-delegate = Pipeline stopped by operator. Completed steps: { $completed }. No final pipeline result.
turn-session-prompt-list-result-too-large = Session prompt list exceeds the result limit.
# Safe reply delivered when the model repeatedly emits malformed internal
# tool-call protocol and the turn gives up retrying.
channel-runtime-malformed-tool-output = I generated an internal tool-call format error and could not complete this request. Please try again.
# Safe reply delivered when the streaming protocol guard withheld the same
# response text on two attempts that were both rejected as tool-protocol
# parse issues (a recovered valid tool call is not stopped this way):
# retrying cannot recover the withheld envelope, so the turn ends instead of
# spending another model call. Prose released ahead of the envelope may
# already have reached the user, so the text claims nothing about the rest
# of the reply.
cli-agent-error-protocol-guard-withheld = I withheld the tool-protocol-shaped part of this reply, and a retry produced the same text.
channel-runtime-progress-received = Received
channel-runtime-progress-planning = Planning
channel-runtime-progress-waiting-on-model = Waiting on model
channel-runtime-progress-running-tool = Running tool
channel-runtime-progress-compacting-context = Compacting context
channel-runtime-progress-finalizing-response = Finalizing response
channel-runtime-matrix-progress-item-too-large = ⚠️ This line is too large to fit in a single Matrix message. ⚠️
channel-runtime-new-session = Conversation history cleared. Starting fresh.
channel-runtime-new-session-failed = Could not reset the conversation. Please try again.
channel-runtime-stop-sent = Stop signal sent.
channel-runtime-stop-finished = ⏹️ The stopped turn has ended.
channel-runtime-stop-no-task = No in-flight task for this sender scope.
channel-runtime-stop-folded-followup = Nothing to stop here: this reply was merged into the earlier message it answers, which is still being processed. Send /stop in that conversation to cancel it.
channel-runtime-conversation-busy = This conversation has too many pending messages; this one was dropped. Wait for a reply, or send /stop to clear your queued requests.
channel-runtime-model-empty = Model ID cannot be empty. Use `/model <model-id>`.
channel-runtime-model-switched = Model switched to `{ $model }` (model_provider: `{ $provider }`). Context preserved.
channel-runtime-agent-scope-rejected = Sender `{ $sender }` is not authorized for `/model --agent` on agent `{ $agent }`. Use `/model --user { $model }` for a session-only override, or ask an admin to mark a peer group `admin_for_agent_scope = true` with you as a member.
channel-runtime-task-deadline = ⚠️ The task reached its processing deadline. Some actions may have completed; verify their state before retrying.
channel-runtime-no-reply-refused = 🚫 I can't help with that request.
channel-runtime-no-reply-failed = ⚠️ I couldn't complete that request.
channel-runtime-session-prompt-load-failed = ⚠️ I couldn't load the persistent session context, so this request was not sent to the model.
channel-runtime-session-prompt-budget-exceeded = ⚠️ The persistent session context exceeds the system prompt budget, so this request was not sent to the model.
channel-runtime-checkpoint-incomplete = ⚠️ Conversation results could not be fully saved. Check operation outcomes before retrying; completed actions may be missing from saved history.
channel-runtime-current-model-status =
    Current model_provider: `{ $provider }`
    Current model: `{ $model }`
channel-runtime-model-switch-hint = Switch model with `/model <model-id>` or `/model <hint>`.
channel-runtime-provider-switch-hint = Switch model_provider with `/models <model_provider>`.
channel-runtime-available-providers-header = Available model_providers:
channel-runtime-configured-routes-header = Configured model routes:
channel-runtime-no-cached-models = No cached model list found for `{ $provider }`. Ask the operator to run `zeroclaw models refresh --model-provider { $provider }`.
channel-runtime-cached-model-ids-header = Cached model IDs (top { $count }):
channel-runtime-config-switch-hints =
    Use `/models <model_provider>` to switch model_provider.
    Use `/model <model-id>` to switch model.
channel-runtime-config-block-title =
    { "*" }Model Configuration{ "*" }
    Current: `{ $provider }` / `{ $model }`
channel-runtime-config-select-provider-placeholder = Select model_provider
channel-runtime-config-select-model-placeholder = Select model
channel-runtime-config-provider-label = *ModelProvider*
channel-runtime-config-model-label = *Model*
channel-runtime-scope-user = user
channel-runtime-scope-agent = agent
channel-runtime-scope-overrides-summary =
    { "**" }Model overrides{ "**" } (session-only; precedence user > agent > session > default):
    • user: { $user }
    • agent: { $agent }
    • session (this chat): { $session }
    • default (config): { $default }
    Set a scope with `/model --user|--agent <model-id>`; clear by setting it back to the default.
channel-runtime-set-provider-switched =
    ModelProvider switched to `{ $provider }` for this sender session. Current model is `{ $model }`.
    Use `/model <model-id>` to set a provider-compatible model.
channel-runtime-set-provider-init-failed =
    Failed to initialize model_provider `{ $provider }`. Route unchanged.
    Details: { $error }
channel-runtime-effort-routing-invalid = ⚠️ Effort routing configuration is invalid. Check the configured local and cloud route hints.
channel-runtime-provider-ambiguous = ModelProvider `{ $family }` has multiple configured aliases. Qualify which one with `/models { $family }.<alias>`: { $list }
channel-runtime-provider-no-alias = No configured provider entry for `{ $provider }`. Add `[providers.models.{ $provider }]` (with its api_key/uri) or select a configured provider — `/models` lists valid ones.
channel-runtime-provider-unknown = Unknown model_provider `{ $provider }`. Use `/models` to list valid model_providers.
channel-runtime-scoped-model-empty = Model ID cannot be empty. Use `/model --user|--agent <model-id>`.
channel-runtime-scoped-model-switched = Model set to `{ $model }` (model_provider: `{ $provider }`) for the **{ $scope }** scope. Session-only — resets on restart.
channel-runtime-shadow-note = ⚠️ A higher-precedence override is active, so messages will use `{ $model }` (`{ $provider }`) instead — see `/model`.
channel-runtime-thinking-set =
    Thinking set to `{ $level }` for this sender session.
    Use `/thinking reset` to return to the agent default.
channel-runtime-thinking-cleared = Thinking override cleared. Using agent default `{ $default }` for this sender session.
channel-runtime-thinking-default =
    Thinking is already using agent default `{ $default }` for this sender session.
    Use `/thinking high`, `/thinking max`, or `/thinking off` to override it.
channel-runtime-thinking-invalid = Unknown thinking level `{ $raw }`. Use `/thinking off|minimal|low|medium|high|max`, `/thinking on`, or `/thinking reset`.
channel-runtime-provider-turn-init-failed =
    ⚠️ Failed to initialize model_provider `{ $provider }`. Please run `/models` to choose another model_provider.
    Details: { $error }
channel-runtime-fallback-footer =
    ⚡ `{ $requested }` unavailable — response from **{ $actual }** (`{ $model }`)
    Switch model: /models
channel-runtime-model-fallback-redacted = ⚡ The requested model was unavailable; a fallback model served this reply.
channel-runtime-safeguard-footer-server =
    🛡️ Safety safeguards flagged this request — Anthropic served the response with **{ $served }** (requested `{ $requested }`).
channel-runtime-safeguard-footer-client =
    🛡️ Safety safeguards flagged this request — switched to **{ $served }** (requested `{ $requested }`).
channel-runtime-safeguard-footer-client-server =
    🛡️ Safety safeguards flagged this request — switched through a fallback chain to **{ $served }** (requested `{ $requested }`).

delegate-provider-fallback-warning = Warning: The delegated agent recovered through a provider fallback. Provider failure details were logged and omitted from this result.
turn-tool-protocol-strict-mixed-error = Strict tool parsing cannot run a fallback chain that mixes native-tool and text-only candidates. Configure every reachable candidate to use the same tool protocol, or set strict_tool_parsing to false.
turn-context-hook-mutation-unsafe-error = A before-LLM-call hook changed existing messages in a way that cannot be safely reconciled with a required context-budget trim. Configure the hook to only append messages, or shorten the current turn.
delegate-provider-fallback-header = [Agent '{ $agent }' (requested: { $requested_provider }/{ $requested_model }; served: { $actual_provider }/{ $actual_model })]
delegate-provider-fallback-header-agentic = [Agent '{ $agent }' (requested: { $requested_provider }/{ $requested_model }; served: { $actual_provider }/{ $actual_model }, agentic)]

# ── Alias CRUD CLI — zeroclaw {agents,providers,channels} {create,list,rename,delete} (#7468 / #7175) ──
cli-alias-list-empty = (no entries under {$section})
cli-alias-created = created {$section}.{$alias}
cli-alias-exists = {$section}.{$alias} already exists (no change)
cli-alias-impact-scrub-header = deleting {$section}.{$alias} would scrub {$count} reference(s):
cli-alias-impact-blocked-header = deleting {$section}.{$alias} is BLOCKED by {$count} hard reference(s):
cli-alias-impact-blocker = ✗ {$path} (hard reference)
cli-alias-impact-scrub = • {$path} (would be scrubbed)
cli-alias-no-changes = No changes made. Re-run with --yes to apply (or --dry-run to preview).
cli-alias-warn-workspace-archive = warning: workspace archive failed: {$error}
cli-alias-owned-cascaded = owned-state cascaded: memory {$memory} · cron {$cron} · acp {$acp} · sessions {$sessions} → {$archive}
cli-alias-owned-repointed = owned-state re-pointed: memory {$memory} · cron {$cron} · acp {$acp} · sessions {$sessions}
cli-alias-warn-workspace-move = warning: workspace move failed: {$error}
cli-alias-warn = warning: {$warning}
cli-alias-deleted = deleted {$section}.{$alias} (scrubbed {$count} reference(s))
cli-alias-delete-refused-header = refused: {$count} hard reference(s) block the delete:
cli-alias-delete-refused-hint = delete refused — resolve the hard references first
cli-alias-not-configured = {$path} is not configured
cli-alias-delete-failed = delete failed: {$error}
cli-alias-delete-reserved-default = the `default` agent is reserved and cannot be deleted
cli-alias-create-reserved-default = the `default` agent is reserved and cannot be created
cli-alias-renamed = renamed {$section}.{$from} → {$section}.{$to} (rewrote {$count} reference path(s))
cli-alias-rename-invalid = invalid new alias: {$message}
cli-alias-rename-reserved = alias `{$alias}` is reserved and cannot be renamed
cli-alias-rename-postcondition = rename cascade post-condition failed: {$message}
cli-alias-unknown-provider-category = unknown provider category `{$category}` (expected models | tts | transcription)
cli-alias-no-such-section = no such config section: {$section}
cli-alias-live-acp-sessions = {$count} live ACP session(s) for `{$alias}` — end them first
cli-alias-owned-state-unavailable = note: config references were updated, but the agent's owned state (memory rows, workspace dir, cron/acp/session rows) was NOT cascaded by this CLI yet — use the gateway API for the full owned-state cascade.
cli-bundle-not-configured = skill bundle '{$alias}' is not configured
cli-bundle-rename-failed = rename failed: {$error}

# ── Agent bundle export — zeroclaw agents export ──
cli-agent-export-workspace-root-escape = the agent workspace {$path} is not reachable through real directories under the install's agents tree: {$at} is a symlink or leaves that tree, so the copy cannot prove what it would carry
cli-agent-export-skill-root-escape = skill bundle `{$alias}` at {$path} is not reachable through real directories under the install's shared tree: {$at} is a symlink or leaves that tree, so the copy cannot prove what it would carry
cli-agent-export-path-unresolvable = {$path} reaches through `..` inside a directory that does not exist yet, so what it names cannot be checked before the export writes; write the path without `..`
cli-agent-export-source-not-a-directory = {$path} exists but is not a directory; the export refuses to publish a bundle that silently lacks the source it names
cli-agent-export-workspace-path-unresolvable = the configured workspace path {$path} does not end in a plain directory name, so the export cannot bind what it copies to what it checked; set `workspace.path` to the resolved directory and export again
cli-agent-export-source-root-replaced = {$path} was replaced while the export was opening it; the copy carries the tree it inspected or nothing at all, so run the export again
cli-agent-export-workspace-root-symlink = the agent workspace {$path} is a symlink; the bundle would carry whatever it points at as the agent's own tree, so set `workspace.path` to the real directory and export again
cli-agent-export-skill-root-symlink = skill bundle `{$alias}` resolves to the symlink {$path}; a bundle directory must be a real directory inside the install's shared tree
cli-agent-export-dest-not-a-dir = destination {$path} exists and is not a directory
cli-agent-export-dest-symlink = destination {$path} is a symlink; publishing would replace whatever it points at rather than the path you named, so name the directory itself
cli-agent-export-dest-appeared = destination {$path} did not exist when the export started and does now; replacing it was never admitted, so nothing was written
cli-agent-export-dest-changed = destination {$path} is not the directory this export checked before copying; nothing was replaced, so look at what is there and export again
cli-agent-export-dest-is-source = destination {$path} is now one of the trees this export read; publishing would replace the source it just copied, so nothing was written
cli-agent-export-dest-not-empty = destination {$path} is not empty — pass --force to replace its contents
cli-agent-export-dest-no-parent = destination {$path} has no parent directory to stage the bundle beside
cli-agent-export-dest-contains-workspace = destination {$path} contains the agent workspace {$workspace} — exporting there would replace the workspace itself
cli-agent-export-dest-inside-workspace = destination {$path} is inside the agent workspace {$workspace} — choose a path outside it
cli-agent-export-dest-contains-skills = destination {$path} contains skill bundle `{$alias}` at {$source} — exporting there would replace the skills the bundle carries
cli-agent-export-dest-inside-skills = destination {$path} is inside skill bundle `{$alias}` at {$source} — choose a path outside it
cli-agent-export-restore-failed = failed to publish the bundle to {$path} ({$error}), and the previous bundle could not be moved back — it is at {$retired}
cli-agent-export-written = exported agent `{$alias}` to {$path} ({$files} workspace file(s), {$kib} KiB)
cli-agent-export-skills-carried = {"  "}{$files} skill file(s) carried from {$bundles} skill bundle(s)
cli-agent-export-replaced-skipped = {"  "}{$count} entry/entries were replaced while the export ran and were skipped — the bundle carries the objects it inspected
cli-agent-export-hard-links-skipped = {"  "}{$count} hard-linked file(s) skipped — a second name for a file that may live anywhere on this host is not this workspace's content to carry
cli-agent-export-others-skipped = {"  "}{$count} special file(s) skipped — sockets, FIFOs, and devices are host state, not content a bundle can carry
cli-agent-export-symlinks-skipped = {"  "}{$count} symlink(s) skipped — links are not followed into a bundle
cli-agent-export-risk-header = ⚠️  {$count} capability grant(s) an importing operator must accept:
cli-agent-export-risk-entry = {"  "}[{$kind}] {$path} — {$detail}
cli-agent-export-secrets-header = 🔑 {$count} credential(s) were scrubbed and must be supplied on import:
cli-agent-export-secrets-entry = {"  "}{$path}
cli-agent-export-dropped-header = ℹ️  {$count} item(s) could not travel and were left behind:
cli-agent-export-dropped-entry = {"  "}{$path} ({$reason}) — {$detail}
cli-agent-export-scrub-scope = ⚠️  Scrubbing blanks the fields the schema marks secret. It is not credential detection: other config values travel as written, so a token in an MCP server's url, or a credential in its command or args, is carried and repeated in the manifest's risk flags.
cli-agent-export-content-not-scrubbed = ⚠️  {$count} carried file(s) are copied as-is. Scrubbing covers config.toml only: workspace and skill content is never scanned for secrets, so a .env file, a token in a note, or a credential in a git remote will be contained in the export.
cli-agent-export-review-hint = Review config.toml, zeroclaw-agent.toml, and the files the bundle carries before sharing it.

# ── Skill-bundle CLI — zeroclaw skills bundle {add,remove,rename} (#7468 / #7175) ──
cli-bundle-exists = skill bundle '{$alias}' already exists (no change)
cli-bundle-created = created skill_bundles.{$alias} (dir: {$dir})
cli-bundle-created-warn = created skill_bundles.{$alias} (warning: dir resolve failed: {$error})
cli-bundle-impact-header = deleting skill_bundles.{$alias} would strip it from {$count} agent reference(s):
cli-bundle-no-changes = No changes made. Re-run with --yes to apply.
cli-bundle-archived = archived bundle directory → {$path}
cli-bundle-warn-archive = warning: bundle directory archive failed: {$error}
cli-bundle-deleted = deleted skill_bundles.{$alias} (stripped from {$count} agent(s))
cli-bundle-warn-move = warning: bundle directory move failed: {$error}
cli-bundle-renamed = renamed skill_bundles.{$from} → skill_bundles.{$to}

# ── Web dashboard restart hints — RestartInfo.hint shown after an in-app upgrade (PR #8173) ──
# The first four are shell command templates shown verbatim; they are not translated.
cli-gateway-restart-hint-kubernetes = kubectl rollout restart deployment/zeroclaw
cli-gateway-restart-hint-container = docker compose restart
cli-gateway-restart-hint-systemd = systemctl restart zeroclaw
cli-gateway-restart-hint-launchd = launchctl kickstart -k <your-zeroclaw-label>
cli-gateway-restart-hint-process = restart the `zeroclaw daemon` process

# ── daemon gateway bind pre-flight — zeroclaw daemon (#7895) ──
# Emitted by the daemon startup guard in src/main.rs when the configured gateway
# address is already bound. The daemon supervises its own in-process gateway
# (shared event bus / canvas / reload channel) and cannot adopt a separate
# process, so it fails fast with an actionable message instead of degrading into
# a supervisor retry loop. The two variants differ only by who holds the port.
cli-daemon-gateway-already-running = A ZeroClaw gateway is already running on {$host}:{$port}. The daemon supervises its own gateway and will not start a second one on the same address. Stop that gateway (or point the daemon at a free port with `zeroclaw config set gateway.port <port>`), then run the daemon again.
cli-daemon-gateway-port-occupied = Gateway address {$host}:{$port} is already in use by another process. Free the port or point the daemon at a free port (`zeroclaw config set gateway.port <port>`), then run the daemon again.
cli-daemon-starting-title = 🧠 ZeroClaw daemon starting…
cli-daemon-starting-detail = Preparing configured daemon endpoints
cli-daemon-started-title = 🧠 ZeroClaw daemon ready
cli-daemon-started-gateway = Gateway:  {$url}
cli-daemon-started-socket = Socket:   {$path}
cli-daemon-started-pairing = Pairing:    enabled (see gateway output above for current status)
cli-daemon-started-stop = Ctrl+C or SIGTERM to stop
cli-daemon-log-destination = {$time} ZeroClaw daemon started. Log events are not written to this stream; they are recorded in {$path}
cli-daemon-log-destination-none = {$time} ZeroClaw daemon started. Log events are not written to this stream, and log persistence is off (observability.log_persistence = "none").

# ── gateway port change in a running daemon ──
# Returned over RPC and HTTP when a config edit asks the gateway to move to a
# port it cannot take. The daemon log has the cause, in English.
gateway-port-unavailable = The gateway could not move to port {$port}, so nothing was saved. The daemon log has the cause.

# ── daemon mTLS and enrollment operator output ──
cli-relay-rotation-requested = Requested a relay node-id rotation. A running daemon will rotate within ~{$secs}s; the new id reaches clients in-band on their next certificate renewal.
cli-relay-claim-ok = Daemon claimed as node-id {$node_id} on relay {$relay}. Wrote [relay] to your config; start (or restart) the daemon to register against the relay.
cli-relay-claim-wss-disabled = Note: [wss] is disabled, and the relay refuses registration until it is enabled. The claim above is saved and stays valid - enable the WSS listener (see the secure-transport guide) and the binding takes effect on the next start.
cli-relay-dashboard-no-gateway = [relay.dashboard] is enabled, but this build has no gateway to serve the dashboard. Use a build with the `gateway` feature, or disable [relay.dashboard].
cli-relay-dashboard-bad-origin = [relay.dashboard] domain and port must form the dashboard's HTTPS origin
cli-mtls-issued-client-cert = Issued client certificate for '{$name}':
cli-mtls-issued-cert-path = {"  "}cert: {$path}
cli-mtls-issued-key-path = {"  "}key:  {$path}
cli-mtls-issued-ca-path = {"  "}CA:   {$path}
cli-mtls-dropin-line-1 = Drop-in: this directory is a ready client TLS dir (ca.crt / client.crt /
cli-mtls-dropin-line-2 = {"  "}client.key). Copy it to the client as <config-dir>/tls and zerocode finds
cli-mtls-dropin-line-3 = {"  "}the material automatically - no --tls-* flags needed.
cli-mtls-relay-connect-header = Reach this daemon THROUGH its configured relay:
cli-mtls-relay-ca-note-1 = {"  "}(--relay-ca is the RELAY's CA - copy it from the relay to the client;
cli-mtls-relay-ca-note-2 = {"   "}--tls-ca-cert is the DAEMON's CA, already in the bundle.)
cli-mtls-direct-connect-header = Connect with zerocode (direct):
cli-mtls-revoked-certificate = Revoked certificate {$fingerprint}.
cli-mtls-revoke-no-active-fingerprint = No active certificate with fingerprint {$fingerprint} (already revoked or never issued).
cli-mtls-revoked-device-certs = Revoked {$count} active certificate(s) for device '{$device}'.
cli-mtls-revoked-list-updated = Updated {$path}; the daemon refuses the revoked certificate(s) at the next connection.
cli-mtls-list-no-active-certs = No active client certificates issued by this daemon's CA.
cli-mtls-list-active-header = Active client certificates ({$count}):
cli-enroll-endpoint-ready = Enrollment endpoint ready on {$bind}:{$port}. To enroll a client, give it
cli-enroll-confirm-sas-line-1 = this one-time pairing code and confirm the short-auth-string (SAS)
cli-enroll-confirm-sas-line-2 = matches on both ends before trusting the daemon:
cli-enroll-pairing-code = {"    "}pairing code : {$code}
cli-enroll-sas = {"    "}SAS          : {$sas}
cli-gateway-listening = 🦀 ZeroClaw Gateway listening on {$url}
cli-gateway-dashboard = {"  "}🌐 Web Dashboard: {$url}
cli-tunnel-tcp-service-published = {"  "}🔒 Tunnel {$service} (TLS passthrough): {$endpoint}

# ── Supplied capabilities (CLI session channel, delegate tool preparation) ──
cli-agent-error-channel-unavailable = This agent has no channel for the CLI session.
tool-delegate-error-target-tools-initialization = Tools could not be prepared safely for agent '{$agent_name}'.
tool-delegate-error-caller-profile-unresolved = delegation refused: risk profile "{$profile}" could not be resolved for the bounded child's caller always_ask limit

# ── Context window (doctor update-context-windows, agent interactive) ──
cli-delegate-error-invalid-semantic-completion = Agent '{$agent_name}' failed: model provider returned an invalid semantic completion.
cli-agent-error-invalid-semantic-completion = The model provider returned an invalid semantic completion.
cli-delegate-error-incomplete-after-provider-tools = Agent '{$agent_name}' failed: the model provider ended after provider-executed tools without a final response.
cli-agent-error-incomplete-after-provider-tools = The model provider ended after provider-executed tools without a final response.
cli-agent-vision-unsupported-by-fallback = received {$marker_count} image marker(s), but fallback model_provider={$fallback_name} does not support vision input
cli-agent-vision-unsupported-by-provider = received {$marker_count} image marker(s), but this model_provider does not support vision input
cli-agent-error-provider-context-window = The request is too large for the selected model. Reduce the conversation or choose a model with a larger context window.
cli-agent-error-provider-credentials-missing = The selected model provider has no configured credentials. Add its API key or choose another provider.
cli-agent-error-provider-credentials-missing-named = The model provider {$provider} has no configured credentials. Add its API key or choose another provider.
cli-agent-error-provider-authentication = The selected model provider rejected its credentials. Check the configured credentials.
cli-agent-error-provider-authentication-named = The model provider {$provider} rejected its credentials. Check the configured credentials.
cli-agent-error-provider-rate-limited = The selected model provider rate-limited the request. Wait, review quota, or choose another provider.
cli-agent-error-provider-server = The selected model provider returned a server error. Try again or choose another provider.
cli-agent-error-provider-model-not-found = The selected model is unavailable. Check the configured model name.
cli-agent-error-provider-client-request = The selected model provider rejected the request. Check the provider configuration and request.
cli-agent-error-provider-connection-local = The local model server at {$endpoint} is unavailable. Start it or update the endpoint.
cli-agent-error-provider-connection-remote = Cannot reach the model provider at {$endpoint}. Check network access or choose another provider.
cli-agent-error-provider-connection = Cannot reach the selected model provider. Check network access or choose another provider.
cli-agent-error-provider-timeout = The selected model provider timed out. Try again or choose another provider.
cli-agent-error-provider-generic = The selected model provider failed. Review provider configuration or choose another provider.
cli-agent-error-provider-refusal = The model's safety system declined this request. Rephrase it, or configure fallback_models on the provider to auto-switch models.
cli-agent-error-provider-output-limit = The provider reached its output token limit before completing the response. Raise max_tokens on this provider profile and try again.
cli-agent-error-provider-invalid-terminal = The provider sent invalid terminal metadata. The response is incomplete.
cli-agent-error-provider-partial-response = Partial response:
cli-doctor-context-window-ok = {$provider_ref}: context window: {$context_window} tokens
cli-doctor-context-window-zero = {$provider_ref}: context_window is 0 (invalid; set it to the model's real context limit)
cli-doctor-context-window-unset = {$provider_ref}: no context_window set — will use {$fallback} token fallback when selected; likely far below this model's real limit; set context_window on this profile
cli-agent-context-bar = ctx: {$used} / {$max}  {$bar}  {$pct}%
cli-agent-context-bar-unknown = ctx: unknown / {$max}
cli-doctor-ctxwin-already-set = {$provider_ref}: already has context_window = {$ctx}
cli-doctor-ctxwin-no-model = {$provider_ref}: no model configured, skipping
cli-doctor-ctxwin-would-set = {$provider_ref}: would set context_window = {$ctx} (dry run)
cli-doctor-ctxwin-set = {$provider_ref}: set context_window = {$ctx}
cli-doctor-ctxwin-not-found = {$provider_ref}: could not find entry to update
cli-doctor-ctxwin-fetch-failed = {$provider_ref}: provider does not expose context window or fetch failed
cli-doctor-ctxwin-saved = Saved {$updated} updates to config.toml
cli-doctor-ctxwin-dry-run = Dry run complete — no changes written. Run without --dry-run to apply.
cli-doctor-ctxwin-none = No updates needed.
cli-doctor-ctxwin-write-failed = {$provider_ref}: failed to write context_window: {$error}
cli-doctor-cache-write-failed = Failed to persist model cache: {$error}

# Doctor probe timeout warning — shown when model probing times out but prior
# diagnostics (config, workspace, daemon) are preserved and returned.
cli-doctor-probe-timeout-message = Model probing timed out. Some provider catalogs may be unreachable. You can retry Doctor to refresh.

# ── Degraded config sections (doctor diagnose, #8835) ──
cli-doctor-degraded-security = SECURITY-CRITICAL config section `{$path}` is invalid and was reset to its default so the daemon can boot; the running posture may be WEAKER than intended. Run `zeroclaw config migrate` to see the parse error, then repair the file.
cli-doctor-degraded-section = config section `{$path}` is malformed and was reset to defaults; values in that section are NOT in effect. Run `zeroclaw config migrate` to see the parse error, then repair the file.
cli-doctor-verifiable-intent-tool-withheld = verifiable_intent.enabled is set, but the vi_verify tool is withheld from the model-visible registry until a credential chain verifier exists. Enabling the section does not enable credential verification on commerce tool calls. The issuance and verification library paths are unaffected.
cli-doctor-security-audit-disabled-drops-certificate-record = security.audit.enabled=false: certificates are issued and renewed with no audit record. Command execution is not audited either way, because no production path records tool commands. Leave the section enabled to keep the certificate trail, and use an external supervisor or logging wrapper that observes the ZeroClaw process, or OS-level process accounting, if you need a record of what ran.
cli-doctor-dead-delegate-grants = Delegate grants at {$path} can never run: the agent's risk profile forbids delegation (delegation_policy.mode) or blocks the `delegate` tool (allowed_tools, deny_all_tools or excluded_tools). Allow delegation in that profile or remove the grants.
cli-doctor-openai-tts-model-missing = {$path} is not set, so this OpenAI TTS provider entry is skipped. Set `model` to the model name the configured endpoint expects.
sop-approval-deferred-at-capacity = Approval could not resume run {$run_id}: execution slots are full. The gate remains waiting; retry after a slot frees.
sop-approval-policy-unavailable = Approval failed because the parked SOP step is unavailable: {$reason}. The run remains waiting.
sop-rpc-decision-invalid-state = Run {$run_id} cannot be resolved in its current state.
sop-rpc-decision-unauthorized = The RPC principal is not authorized to resolve this SOP step.
sop-rpc-principal-ceiling-required = Procedure execution requires an administrator until headless steps preserve the caller's principal restrictions.
sop-rpc-policy-missing = SOP approval policy '{$name}' is not configured.
sop-rpc-policy-unavailable = The parked SOP policy is unavailable: {$reason}.

# ── Runtime command construction — shell and skill shell tools ──
tool-runtime-command-build-failed = Failed to build runtime command: {$error}
tool-runtime-command-wait-failed = Failed to wait for runtime command: {$error}
tool-runtime-command-docker-workspace-path = Failed to build runtime command: Failed to canonicalize Docker workspace path {$path}: {$cause}
tool-runtime-command-docker-allowed-root = Failed to build runtime command: Failed to canonicalize Docker workspace root {$path}: {$cause}
tool-shell-cwd-shadow = Command blocked: working directory shadows command '{$command}' with '{$file}'; cmd.exe would run that file instead of the PATH command. Invoke it explicitly as '.\{$file}' with a matching allowlist entry, or remove the file
tool-shell-cwd-shadow-probe-failed = Command blocked: could not check the working directory for a file that shadows command '{$command}': {$cause}
tool-file-read-error-pattern-not-allowed = Path not allowed by file_read allowed patterns: '{ $path }'
tool-file-read-error-image = Binary image file detected ({ $kind }): { $path }. Use the read_image tool to view png, jpeg, webp, gif, and tiff, or image_info for metadata. Use encoding="base64" to read the raw bytes.

# ── Shell tool failure labels (user-facing ToolComplete.error) ──
tool-shell-exit-status = exit status { $code }
tool-shell-killed-by-signal = killed by signal { $signal }
tool-shell-exited-unsuccessfully = exited unsuccessfully
tool-shell-failure-with-detail = { $status }: { $detail }
tool-shell-cleanup-prepare-failed = Failed to prepare runtime cleanup: { $error }
tool-shell-worker-failed = Shell execution task failed: { $error }
tool-shell-cancelled = Command was cancelled
tool-shell-cleanup-timed-out = Runtime cleanup did not finish within { $seconds } seconds
tool-shell-cleanup-failed = Shell command ended without confirmed runtime cleanup; its resource may still be running: { $error }
tool-shell-cleanup-sandbox-unsupported = This host sandbox cannot preserve runtime cleanup authority; shell execution was refused.
tool-shell-verification-missing-tests = No passing or failing tests were reported. Check the test runner's discovery configuration and test paths, then rerun a command that executes tests before claiming completion.
tool-shell-verification-conflicting-result = The process exited successfully but its test summary reports failures. Investigate the discrepancy before claiming completion.
tool-shell-verification-missing-proof = The Throng report did not establish independent proof. Inspect the local report and configure appropriate acceptance tests if needed.
tool-shell-verification-failed-proof = Throng's independent proof tests failed. Inspect the reported failures, correct the change, and rerun local verification.

# ── Tool arguments a tool's schema does not declare ──
# Returned to the model when a call carries a top-level argument the tool does
# not accept. $names lists the undeclared names, each in single quotes,
# separated by ", "; $declared lists the accepted names separated by ", ".
# $count_plural is "one" for a single undeclared name, otherwise "other".
tool-error-undeclared-arguments =
    { $count_plural ->
        [one] Unknown argument { $names }. Use { $declared }.
       *[other] Unknown arguments { $names }. Use { $declared }.
    }
# The same refusal for a tool that accepts no arguments at all.
tool-error-undeclared-arguments-none-declared =
    { $count_plural ->
        [one] Unknown argument { $names }. This tool takes no arguments.
       *[other] Unknown arguments { $names }. This tool takes no arguments.
    }

# ── Terminal tool approval ──
# The ASCII shortcut tokens stay aligned with the Rust-owned response parser.
cli-approval-request = 🔧 Agent wants to execute: {$tool}
cli-approval-prompt = { "   " }[Y]es / [N]o / [A]lways for {$tool}:{ " " }
cli-approval-prompt-yesno = { "   " }[Y]es / [N]o:{ " " }

# ── Tool approval (channels, #9409) ──
# Human-visible copy for the operator-facing tool-approval prompt, shared
# across the button adapters (Telegram, Discord, Slack) and the text-reply
# adapters (Matrix, Signal, WhatsApp, Slack polling fallback). Approval
# TOKENS, `callback_data`/`custom_id`/`action_id` values, and the reply
# KEYWORDS parsed by `util::parse_approval_reply` (yes/y/approve, no/n/deny,
# always) stay hardcoded ASCII in Rust — only the surrounding prose is
# localized here.
channel-approval-heading = Tool approval required
channel-approval-independent-delegate = Independent delegate {$target} from {$caller}
channel-approval-heading-shout = APPROVAL REQUIRED
channel-approval-tool-label = Tool
channel-approval-args-label = Args
channel-approval-btn-approve = Approve
channel-approval-btn-deny = Deny
channel-approval-btn-always = Always
channel-approval-react-instruction = React ✅ to approve once, 🔁 to allow this tool for the rest of the session, or ❌ to deny.
channel-approval-tap-instruction = Tap a button below:
channel-approval-position = Tool call { $index } of { $total }
channel-approval-reply-instruction-yesno = Reply: "{ $yes_command }", "{ $no_command }", or "{ $always_command }"
channel-approval-reply-instruction-approve-deny = Reply `{ $approve_command }` / `{ $deny_command }` / `{ $always_command }`.
channel-approval-reply-instruction-yesno-once = Reply: "{ $yes_command }" or "{ $no_command }"
channel-approval-reply-instruction-approve-deny-once = Reply `{ $approve_command }` / `{ $deny_command }`.
channel-approval-group-visibility-warning =
    This is a group chat, so everyone here can see this code and the tool arguments shown above. Only an authorized peer for this channel can answer.
channel-telegram-approval-ack-approved = Approved
channel-telegram-approval-ack-always-approved = Always approved
channel-telegram-approval-ack-denied = Denied
channel-telegram-approval-ack-not-accepted = Approval not accepted
channel-telegram-approval-ack-unknown = Unknown action
channel-telegram-approval-ack-already-resolved = Approval already resolved
channel-zulip-approval-approved = ✅ Approved.
channel-zulip-approval-approved-session = ✅ Approved for this session.
channel-zulip-approval-denied = ❌ Denied.
channel-zulip-approval-expired = ⏱ Expired, denied.
channel-zulip-approval-unreachable = ❌ Denied (no answer could be received).
channel-zulip-approval-reminder = An approval is still waiting here ({ $tokens }). React with :{ $approve_emoji }: or :{ $deny_emoji }: on the prompt, or reply `{ $yes_command }` / `{ $no_command }`.
channel-zulip-gate-choice-approve = approve
channel-zulip-gate-choice-deny = deny
channel-zulip-gate-details = Details
channel-zulip-gate-reply-hint = Or reply `{ $approve_command }` / `{ $deny_command }`.
channel-zulip-unknown-user = user { $id }
channel-telegram-model-picker-provider-title = Current: { $provider } / { $model }
    Choose a provider:
channel-telegram-model-picker-model-title = Choose a model from { $provider }:
channel-telegram-model-picker-previous = ◀ Previous
channel-telegram-model-picker-next = Next ▶
channel-telegram-model-picker-back = ◀ Back
channel-telegram-model-picker-cancel = Cancel
channel-telegram-model-picker-cancelled = Cancelled
channel-telegram-model-picker-queued = Switching model…
channel-telegram-model-picker-rejected = This model picker is no longer valid.
channel-telegram-model-picker-unavailable = Model switching is temporarily unavailable. Try again.
channel-telegram-voice-drop-too-long = ⚠️ Audio message skipped: it is longer than the { $limit_secs }s limit. Send a shorter recording or split it into parts.
channel-telegram-voice-drop-file-unavailable = ⚠️ Audio message skipped: the file could not be retrieved from Telegram — it may be too large or no longer available. Please try a smaller or shorter file.
channel-telegram-voice-drop-empty-transcript = ⚠️ Audio message skipped: nothing could be recognized in the recording. Please try again with a clearer recording.
channel-telegram-voice-drop-transcription-rejected = ⚠️ Audio message skipped: the transcription service could not process this recording - it may be too long or in an unsupported format. Please try a shorter recording or a different format.
channel-telegram-voice-drop-retries-exhausted = ⚠️ Audio message skipped: attempts to retrieve or transcribe this recording kept failing. Please try sending it again in a moment.
channel-telegram-voice-transcript = Transcript: { $transcript }
channel-slack-error-too-many-attachments = Slack accepts at most { $limit } attachments per message; got { $count }
channel-slack-error-attachment-too-large = Slack outbound attachment exceeds { $limit } bytes: { $file }
channel-slack-error-attachment-empty = Slack outbound attachment is empty: { $file }
channel-discord-approval-btn-allow-once = Allow once
channel-discord-approval-btn-allow-session = Allow this session
channel-discord-approval-btn-allow-always = Always allow
channel-approval-title = Approve { $tool }?
session-prompt-approval-heading = Approve persistent session-prompt mutation
session-prompt-context-unavailable = Error: No active chat-session context. This tool is unavailable to auxiliary calls.
session-prompt-approval-unavailable = the approval surface cannot present the exact session confirmation safely
session-prompt-approval-delivery-failed = the runtime could not deliver the session confirmation
channel-approval-opt-allow-once = Allow once
channel-approval-opt-allow-always = Always allow
channel-approval-opt-reject = Reject
channel-approval-opt-reject-with-edit = Reject with edit
# ── Peer-agent delivery ──
peer-delivery-control-plane-unavailable = in-process peer delivery requires an available durable task store: {$error}
peer-delivery-registration-failed = peer delivery rejected: {$error}
peer-delivery-route-required = target {$target} is an external peer on {$channel} with no route, so this send cannot be delivered: {$channel} identifies external peers by user, not by a place to post. Configure where messages to this peer are posted with a route in a peer group that lists this agent, [peer_groups.<name>.routes."<peer>"] destination = "<where to post>", or post where the peer can read it and mention the peer there
peer-delivery-routes-unsupported = target {$target} has a route on {$channel}, but {$channel} does not support peer routes; remove the route from the peer groups that list this agent so messages go to the peer directly
peer-delivery-route-conflict = target {$target} is routed differently on {$channel} by peer groups {$groups}; make those routes agree or keep the route in one group
peer-delivery-routed = delivered to external peer {$target} on {$channel} by posting in {$destination}, the channel or thread its route names (readable by everyone there)
peer-delivery-routed-failed = could not deliver to external peer {$target} on {$channel} in {$destination}, the channel or thread its route names: {$error}
peer-delivery-accepted = accepted for in-process delivery to peer agent "{$recipient}" (task_id={$task_id})
tool-git-operations-error-docker-runtime-write-unsupported = Git write commands are unavailable with the Docker runtime because they cannot be confined to its container.
tool-spawn-subagent-model-hint-description = Optional. Run the SubAgent on the model of an operator-declared route instead of this agent's own model, e.g. a lighter or lower-reasoning one for broad, mechanical passes. Omit to use this agent's model.
tool-spawn-subagent-error-model-hint-invalid = spawn_subagent: model_hint must be a non-empty string naming a configured route; omit it to run on this agent’s own model.
tool-spawn-subagent-error-model-hint-unknown = spawn_subagent: unknown model_hint "{ $hint }"; configured hints: { $hints }
tool-spawn-subagent-error-model-hint-no-routes = spawn_subagent: unknown model_hint "{ $hint }"; no [[model_routes]] are configured, so subagents run on this agent’s own model.
tool-spawn-subagent-error-model-hint-not-permitted = spawn_subagent: model_hint chooses the subagent’s model, and this agent’s risk profile does not allow it to switch models (model_switch); omit model_hint to run on this agent’s own model.
tool-spawn-subagent-error-model-hint-needs-approval = spawn_subagent: model_hint chooses the subagent’s model, and switching models requires approval for this agent (model_switch), which a subagent spawn cannot grant; omit model_hint to run on this agent’s own model.

# ── RPC inbound authentication ──
rpc-auth-required-token = Authentication required: present auth_token in initialize, or connect from a mapped local uid
rpc-auth-credential-rejected = Credential rejected
rpc-auth-credential-expired = Credential expired: re-initialize with a fresh token
rpc-auth-assurance-required = Authentication assurance not met (MFA/ACR required)
rpc-auth-unknown-provider = Unknown auth_provider selection
rpc-auth-not-entitled = Authenticated, but no permission profile grants this identity anything
rpc-auth-alias-not-entitled = Principal is not entitled to the requested agent
rpc-auth-misconfigured = Authentication is misconfigured on this daemon (fail closed)
rpc-auth-local-roster-required = A local user roster is configured: connect from a mapped uid or present auth_token in initialize
rpc-auth-remote-token-required = Remote connections must present auth_token in initialize
rpc-auth-inproc-token-required = In-process connections must present auth_token in initialize
rpc-auth-first-call-initialize = First call must be 'initialize'
rpc-auth-revalidation-due = Credential revalidation due: re-initialize to revalidate
rpc-auth-pairing-revoked = Pairing token revoked: re-pair and re-initialize

cron-agent-job-failed = The scheduled task could not be completed. Please try again or ask an administrator to check the logs.

# Principal-owned delegation
delegate-owned-background-unavailable = Background delegation and task management are unavailable in principal-owned sessions until task results enforce principal ownership. Use synchronous delegation instead.

# Atomic RPC configuration batches
rpc-config-set-many-empty = config/set-many requires at least one entry in `sets`
rpc-config-set-many-limit = config/set-many accepts at most { $limit } entries in `sets`; got { $count }
rpc-config-set-many-entry-rejected = config/set-many entry { $index } (`{ $prop }`) rejected; nothing was saved: { $reason }

# Supervised agent model-edit refusals
rpc-model-edit-environment-owned = cannot change a model selection owned by the environment
rpc-model-edit-verify-disk = cannot verify current model settings on disk
rpc-model-edit-parse-disk = cannot parse model settings on disk
rpc-model-edit-agent-selection-drift = agent selection changed on disk, reload before editing
rpc-model-edit-restore-settings = cannot restore original model settings
rpc-model-edit-missing-config-dir = missing config directory
rpc-model-edit-route-credentials = cannot verify model route credentials on disk
rpc-model-edit-routes-drift = model routes changed on disk, reload before editing
rpc-model-edit-provider-reference-drift = provider reference changed on disk, reload before editing
rpc-model-edit-missing-provider-profile = missing provider profile
rpc-model-edit-provider-credentials = cannot verify provider credentials on disk
rpc-model-edit-provider-settings-drift = provider settings changed on disk, reload before editing
rpc-model-edit-check-inputs = checking model edit inputs
rpc-model-edit-compare-settings = cannot compare model settings
rpc-cron-agent-principal-required = Agent cron jobs do not carry principal restrictions; only administrators may modify or trigger them.
cron-rpc-requested-agent-forbidden = The principal is not entitled to the requested agent.

# Goal Mode V1 channel control responses.
goal-mode-help = 🎯 Goal commands: start (optionally --paused), status, objective, budget, pause, resume, cancel, help.
goal-mode-disabled = 🚫 Goal Mode is disabled.
goal-mode-queued-start = ⏳ Goal creation queued; it applies after the current turn.
goal-mode-queued-resume = ⏳ Goal resume queued; waiting for the session to be ready.
goal-mode-resume-wait-goal = ⏳ Goal resume queued; waiting for the previous Goal turn to finish.
goal-mode-resume-wait-session = ⏳ Goal resume queued; the session is busy.
goal-mode-queued-pause = ⏳ Goal pause queued; it applies after the current step.
goal-mode-queued-budget = ⏳ Goal budget change queued; it applies after the current step.
goal-mode-queued-objective = ⏳ Goal objective change queued; it applies after the current step.
goal-mode-objective = 📝 Objective: { $objective }
goal-mode-objective-updated = 📝 Goal objective updated.
goal-mode-created-paused = ⏸️ Goal created in a paused state. Run /goal resume to start it.
goal-mode-started = 🟢 Goal started.
goal-mode-completed = ✅ Goal completed.
goal-mode-status = ℹ️ Goal status is available.
goal-mode-budget = ℹ️ Goal budget is available.
goal-mode-budget-updated = 📝 Goal budget updated.
goal-mode-paused = ⏸️ Goal paused.
goal-mode-pause-pending = ⏳ Goal pause accepted; waiting for the active operation to settle.
goal-mode-tool-batch-interrupted = ⏸️ Goal execution was interrupted before the next tool batch started.
goal-mode-input-accepted = Question accepted. No answer has been received.
goal-mode-input-invalid = Provide a nonblank question and, optionally, a list of nonblank choices.
goal-mode-input-parent-only = Only the Goal parent can ask the user directly. Report required decisions to the parent.
goal-mode-input-heading = ❓ Your input is required:
goal-mode-paused-input = ⏸️ Goal paused. Waiting for your answer.
    { "**" }Next:** `/goal resume <response>`
rpc-goal-invalid-selection = Invalid or unsupported Goal answer. Check /goal status and use /goal resume <response>.
goal-mode-paused-blocked = ⏸️ Goal paused: resolution is required before it can continue.
goal-mode-paused-blocked-detail = ⏸️ Goal paused. Needed to continue: { $detail }
goal-mode-paused-reload = ⏸️ Goal paused for daemon reload or restart. Run /goal resume to continue.
goal-mode-paused-context-window = ⏸️ Goal paused: shorten the context or choose a model with a larger window, then run /goal resume.
goal-mode-paused-tool-approval = ⏸️ Goal paused: review the approval outcome before running /goal resume.
goal-mode-paused-tool-repetition = ⏸️ Goal paused: a tool loop was detected. Review the loop before running /goal resume.
goal-mode-paused-turn-timeout = ⏸️ Goal paused: the agent turn reached its time limit. Completed work was saved; run /goal resume to continue.
goal-mode-already-paused = ⏸️ Goal is already paused.
goal-mode-resumed = ▶️ Goal resumed.
goal-mode-cancelled = 🛑 Goal cancelled.
goal-mode-cancel-pending = ⏳ Goal cancellation accepted; waiting for the active operation to settle.
goal-mode-already-cancelled = 🛑 Goal is already cancelled.
goal-mode-no-current = ⚠️ There is no current Goal for this session.
goal-mode-session-unavailable = ⚠️ This session is unavailable.
goal-mode-already-active = ⚠️ A Goal is already active for this session.
goal-mode-terminal = ℹ️ This Goal is terminal.
goal-mode-unlimited = unlimited
goal-mode-none = none
goal-mode-yes = yes
goal-mode-no = no
goal-mode-unavailable = unavailable
goal-mode-usage-incomplete = { " " }· usage may be incomplete
goal-mode-cost-incomplete = { " " }· cost may be incomplete
goal-mode-usage-totals = Accounting totals: { $usage_tokens } tokens · USD { $usage_usd }{ $usage_note }.
goal-mode-usage-totals-unavailable = Accounting totals: unavailable.
goal-mode-details = Status: { $status }; epoch: { $epoch }; accounting: { $accounting }; resumable: { $resumable }; token limit: { $token_limit }; cost limit USD: { $cost_limit }; pause reason: { $pause_reason }.
goal-mode-status-running = running
goal-mode-status-paused = paused
goal-mode-status-completed = completed
goal-mode-status-failed = failed
goal-mode-status-cancelled = cancelled
goal-mode-status-lost = lost
goal-mode-status-timed-out = timed out
goal-mode-accounting-complete = complete
goal-mode-accounting-missing = missing
goal-mode-accounting-invalid = invalid
goal-mode-accounting-outcome-unknown = outcome unknown
goal-mode-pause-reason-operator-paused = operator pause
goal-mode-pause-reason-needs-user-input = needs user input
goal-mode-pause-reason-human-escalation = human escalation
goal-mode-pause-reason-external-dependency = external dependency
goal-mode-pause-reason-provider-unavailable = provider unavailable
goal-mode-pause-reason-verifier-blocked = verifier blocked
goal-mode-pause-reason-budget-exhausted = budget exhausted
goal-mode-pause-reason-budget-unavailable = budget unavailable
goal-mode-pause-reason-daemon-restarted = daemon restarted
goal-mode-pause-reason-context-window = context window exhausted
goal-mode-pause-reason-tool-approval = tool approval pending
goal-mode-pause-reason-tool-repetition = tool loop detected
goal-mode-pause-reason-turn-timeout = turn time limit reached
goal-mode-stale = ⚠️ Goal state changed; try the command again.
goal-mode-command-invalid = ⚠️ That is not a valid Goal command. Use `/goal help` to see the supported commands.
goal-mode-command-failed = ⚠️ Goal Mode could not complete that command. Try again. If the problem continues, ask an operator to check the configuration and logs.
goal-mode-failure-agent-operation = ❌ The Goal's agent operation failed; its original error is shown separately.
goal-mode-failure-tool-results-unpaired = ❌ The Goal failed because a tool call did not receive its matching result.
goal-mode-failure-empty-agent-response = ❌ The Goal failed because the agent returned no usable response to verify.
goal-mode-failure-verifier-operation = ❌ The Goal verifier operation failed before it could produce a decision.
goal-mode-failure-verifier-response = ❌ The Goal verifier returned an invalid response, so no decision was accepted.
goal-mode-failure-accounting = ❌ The Goal failed because model usage was missing or invalid.
goal-mode-failure-pricing = ❌ The Goal failed because model usage could not be priced reliably.
goal-mode-failure-outcome-unknown = ❌ The Goal operation's outcome is unknown, so it could not be safely retried.
goal-mode-failure-executor-start = ❌ The Goal executor could not be started.
goal-mode-failure-executor = ❌ The Goal executor failed before reaching a verified outcome.
goal-mode-failure-candidate-persistence = ❌ The Goal could not save its session history and was marked as failed.
goal-mode-failure-other = ❌ The Goal failed for an unexpected execution reason.

# Goal start requires explicit limits or configured defaults.
goal-mode-budget-required = ⚠️ Set --tokens or --cost-usd, or configure goal.default_token_limit and goal.default_cost_limit_usd.

rpc-goal-client-update-required = Goal Mode requires an updated client that supports Goal stream ownership. Ordinary chat is still available.
goal-mode-child-foreground-only = Goal Mode permits only synchronous foreground child execution.
goal-mode-child-route-unsupported = Goal Mode cannot start an agent through this tool. Use a supported foreground delegation tool instead.
goal-mode-child-recursion-disallowed = A Goal child cannot create another child.

tool-shell-memory-unsupported = The shell memory watchdog requires a native Linux, macOS, or Windows command without a Docker sandbox. Use the container runtime's memory limit for containers.
tool-shell-memory-exceeded = Command exceeded its { $limit } MiB resident-memory threshold (observed { $rss } MiB) and was stopped.
tool-shell-memory-unavailable = Command stopped because resident-memory monitoring failed: { $error }
skill-http-request-timeout = HTTP request timed out
sop-store-busy = SOP storage is busy or unavailable; retry the request.
sop-store-nonblocking-unavailable = SOP storage cannot provide immediate access; this request was refused.
sop-rpc-definition-unavailable = The procedure definition is no longer available.
cli-sop-run-unavailable = SOP run unavailable in this session.
cli-sop-step-owner-principal-mismatch = SOP step refused: this run belongs to a different principal than the one this turn's capabilities act for.
cli-sop-step-owner-memory-unavailable = SOP step failed: the memory of this run's owner is unavailable ({ $error }).

session-prompt-required-context-over-budget = Persistent session prompts and required host context exceed max_system_prompt_chars ({ $limit }); refusing to dispatch without them
session-prompt-system-message-missing = Required session prompts have no provider system message
session-prompt-request-context-changed = Required session prompts are missing or changed in the provider request

session-prompt-approval-description = Approve this one persistent session-prompt mutation. This approval cannot be remembered.
session-prompt-approval-domain = sqlite chat session prompts
session-prompt-approval-denied = Session prompt mutation not executed: { $reason }
session-prompt-approval-binding-failed = the runtime could not bind an exact session confirmation
session-prompt-approval-manager-unavailable = no approval manager is available
session-prompt-approval-channel-unavailable = no approval-capable channel is available
session-prompt-approval-runtime-denial = no operator decision was available, so the runtime denied it by policy. This was not a user's decision.
session-prompt-approval-not-granted = a one-time operator approval was not granted

channel-runtime-still-working = Still working on your request ({ $seconds } seconds elapsed). No final result yet.
turn-loop-detected = Repeated tool calls were stopped. Completed work is retained; unresolved actions remain pending.

turn-loop-repeat-refused = Refused repeated tool { $tool } before execution after { $repeats } identical calls. Stop retrying and report completed, failed and pending work.

# Result-aware Agent loop recovery
turn-repeated-success-advisory = The same tool call returned the same successful result repeatedly. Reconsider whether another call will help. Polling may continue when needed.
turn-repeated-failure-recovery = The same tool call failed with the same result repeatedly. Change the approach or explain the blocker. One further identical retry is available before this turn stops.
turn-repeated-failure-exhausted = The recovery retry failed with the same result, so this turn has stopped. Completed tool results have been preserved. You can retry in a new turn.
turn-repeated-failure-retry-skipped = Skipped an additional identical call in this recovery batch. Only one recovery retry is available.

rpc-scoped-credentials-managed = Use the operator credential-management API to change credential records; no RPC configuration change was saved.

# Task-owned SSH sandbox compatibility
tool-shell-ssh-broker-sandbox-unsupported = OS-sandboxed commands are unavailable in a runtime configured for host task SSH. Use a separate isolated runtime without host-broker access.

# Codex subscription usage
cli-auth-usage-heading = Codex subscription usage (times in UTC)
cli-auth-usage-window-five-hour = 5-hour
cli-auth-usage-window-weekly = Weekly
cli-auth-usage-window = {$window}: {$used}, resets {$reset}
cli-auth-usage-window-not-reported = {$window}: not reported
cli-auth-usage-percent = {$percent}% used
cli-auth-usage-unknown = unknown
cli-auth-usage-err-unsupported-route = Codex usage supports only a configured native `openai.<alias>` route that uses Codex OAuth with the default endpoint.
cli-auth-usage-err-auth-store = The local auth profile store could not be read.
cli-auth-usage-err-profile-not-found = The requested OpenAI Codex auth profile was not found.
cli-auth-usage-err-no-profile = No OpenAI Codex OAuth profile found; run `zeroclaw auth login --model-provider openai-codex`.
cli-auth-usage-err-not-oauth = The OpenAI Codex auth profile is not OAuth-based.
cli-auth-usage-err-access-token-missing = The selected OpenAI Codex OAuth profile has no access token. Run `zeroclaw auth login --model-provider openai-codex` to sign in again.
cli-auth-usage-err-token-expired = The OpenAI Codex access token is expired. Usage lookup does not refresh tokens; run `zeroclaw auth refresh --model-provider openai-codex` first.
cli-auth-usage-err-account-missing = The OpenAI Codex auth profile has no account id.
cli-auth-usage-err-account-mismatch = The OpenAI Codex access token and the stored account id belong to different accounts.
cli-auth-usage-err-response-account = The usage response belongs to a different account than the requested one.
cli-auth-usage-err-client = The HTTP client could not be built.
cli-auth-usage-err-transport = The usage request failed or timed out.
cli-auth-usage-err-http-status = The usage endpoint returned HTTP {$status}.
cli-auth-usage-err-body-too-large = The usage response exceeded the size limit.
cli-auth-usage-err-malformed = The usage response could not be parsed.
cli-auth-usage-err-ambiguous = The usage response reported the same window more than once.
cli-auth-usage-err-no-windows = The usage response contained no five-hour or weekly window.

cli-plugin-registry-command-unavailable = A copy-ready install command is unavailable. Use the original registry URL separately; the registry ID is not a URL.
cli-quickstart-plugins-load-check-command-unavailable = {$name} was not installed: it does not load against this host: {$error}. No copy-ready retry command is available.
cli-plugin-command-unavailable = No copy-ready command is available. Supply the original arguments separately for the intended source.
cli-plugin-displaced-command-unavailable = An interrupted update left '{$name}' displaced. No copy-ready recovery command is available.
cli-plugin-not-installed-command-unavailable = '{$name}' is not installed. No copy-ready install command is available.
cli-plugin-interrupted-command-unavailable = Could not update '{$name}': {$error}. The previous version is preserved at {$preserved}. No copy-ready recovery command is available.

cli-channels-xmpp-live-required = XMPP delivery requires the running xmpp.default channel. Start or reload the daemon and retry.
cli-channels-xmpp-account-live-required = XMPP delivery requires the running account {$account}. Start or reload the daemon and retry.
cli-log-flush-at-exit-failed = warning: the trace log may be missing events: {$error}

# Local workspace identity recovery
cli-history-terminal = Identity history requires a private interactive terminal.
cli-history-key = Enter the offline recovery key
cli-history-save = Save this recovery key privately outside the agent's reach. It will only be shown once. Re-enter it to enable capture.
cli-history-enabled = Identity history enabled. Retention is 30 days and 1 MiB per workspace.
cli-history-disabled = Identity history disabled. Existing versions still expire.
cli-history-error = Cannot complete identity history operation. Check the agent, permissions, file, size and recovery key. Preview again if the file or history changed.
cli-history-restore = Replace this file with the previewed version and save the current version for undo?
cli-history-restored = Restored. List versions to undo this change.
cli-history-purge = Permanently remove all saved versions for both files and disable capture?
cli-history-purged = History purged. Capture is off.
cli-history-prune-error = Could not prune identity history. Check private storage permissions and integrity.
delegate-goal-usage-unavailable = Single-call delegation is temporarily unavailable during a Goal because its usage cannot yet be accounted. No request was sent; the Goal can continue.
delegate-goal-spawn-unavailable = Parallel and background delegation are unavailable during a Goal. No request was sent; the Goal can continue.
peer-agent-goal-unavailable = Sending to an agent peer is unavailable during a Goal. No request was sent; the Goal can continue.

# A scoped tool process must report its result before an independent operator
# terminates the daemon. This is an accident guard, not an authorization boundary.
service-control-active-turn-refused = Service stop, restart, or uninstall was not performed because this command is running inside an active agent turn. Finish and report the current result first, then have an independent operator run the service command. Do not unset the session marker or use another termination command to bypass this guard.

# Durable transcript recovery record only; hydration does not send a message or
# automatically replay tools. The preceding durable user row owns the request.
channel-runtime-interrupted-request = [Request interrupted before a final result was recorded. Your preceding request is preserved. Some actions may already have completed; their outcomes are unverified here. Ask to continue from that request, first checking current state and operation receipts before repeating any external action. No automatic retry was started.]

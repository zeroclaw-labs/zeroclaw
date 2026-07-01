# Rusty CLI Reference

Complete command reference for the `rusty` binary.

## Table of Contents

1. [Agent](#agent)
2. [Onboarding](#onboarding)
3. [Status & Diagnostics](#status--diagnostics)
4. [Memory](#memory)
5. [Cron](#cron)
6. [Providers & Models](#providers--models)
7. [Gateway & Daemon](#gateway--daemon)
8. [Service Management](#service-management)
9. [Channels](#channels)
10. [Security & Emergency Stop](#security--emergency-stop)
11. [Hardware Peripherals](#hardware-peripherals)
12. [Skills](#skills)
13. [Shell Completions](#shell-completions)

---

## Agent

Interactive chat or single-message mode.

```bash
rusty agent -a assistant                                          # Interactive REPL
rusty agent -a assistant -m "Summarize today's logs"              # Single message
rusty agent -a assistant -p anthropic --model claude-sonnet-4-6   # Override provider/model
rusty agent -a assistant -t 0.3                                   # Set temperature
rusty agent -a assistant --peripheral nucleo-f401re:/dev/ttyACM0  # Attach hardware
```

`-a <alias>` is required and must match a configured `[agents.<alias>]` entry — there is no default agent.

**Key flags:**
- `-m <message>` — single message mode (no REPL)
- `-p <provider>` — override provider (openrouter, anthropic, openai, ollama)
- `--model <model>` — override model
- `-t <float>` — temperature (0.0–2.0)
- `--peripheral <name>:<port>` — attach hardware peripheral

The agent has access to 30+ tools gated by security policy: shell, file_read, file_write, file_edit, glob_search, content_search, memory_store, memory_recall, memory_forget, browser, http_request, web_fetch, web_search, cron, delegate, git, and more. Max tool iterations defaults to 10.

---

## Quickstart

First-time setup. Picks a model provider, writes a working `~/.rusty/config.toml`, and binds one agent to that provider in a single shot.

```bash
rusty quickstart                                                           # Interactive prompts
rusty quickstart --model-provider ollama --model qwen2.5:7b                # Non-interactive (local)
rusty quickstart --model-provider openrouter --model openrouter/auto \
                    --api-key sk-or-... --agent or                            # Non-interactive (hosted)
```

**Flags:**
- `--model-provider <name>` — anthropic, openai, openrouter, ollama, gemini, glm, telnyx, …
- `--model <id>` — model id to write for the new provider entry
- `--api-key <key>` — API key (omit for local providers like ollama)
- `--agent <alias>` — agent alias (defaults to a sanitized provider name)

Creates `~/.rusty/config.toml` with `0600` permissions. Quickstart is idempotent — re-running it on a configured install leaves the existing config alone. To change one field afterward, use `rusty config set <key>=<value>`; to reconfigure channels, use `rusty config set channels.<name>.<field>=<value>` (per-channel guides live under [Channels → Overview](../../docs/book/src/channels/overview.md)).

---

## Status & Diagnostics

```bash
rusty status                    # System overview
rusty doctor                    # Run all diagnostic checks
rusty doctor models             # Probe model connectivity
rusty doctor traces             # Query execution traces
```

---

## Memory

```bash
rusty memory list                              # List all entries
rusty memory list --category core --limit 10   # Filtered list
rusty memory get "some-key"                    # Get specific entry
rusty memory stats                             # Usage statistics
rusty memory clear --key "prefix" --yes        # Delete entries (requires --yes)
```

**Key flags:**
- `--category <name>` — filter by category (core, daily, conversation, custom)
- `--limit <n>` — limit results
- `--key <prefix>` — key prefix for clear operations
- `--yes` — skip confirmation (required for clear)

---

## Cron

```bash
rusty cron list                                                      # List all jobs
rusty cron add '0 9 * * 1-5' 'Good morning' --tz America/New_York   # Recurring (cron expr)
rusty cron add-at '2026-03-11T10:00:00Z' 'Remind me about meeting'  # One-time at specific time
rusty cron add-every 3600000 'Check server health'                   # Interval in milliseconds
rusty cron once 30m 'Follow up on that task'                         # Delay from now
rusty cron pause <id>                                                # Pause job
rusty cron resume <id>                                               # Resume job
rusty cron remove <id>                                               # Delete job
```

**Subcommands:**
- `add <cron-expr> <command>` — standard cron expression (5-field)
- `add-at <iso-datetime> <command>` — fire once at exact time
- `add-every <ms> <command>` — repeating interval
- `once <duration> <command>` — delay from now (e.g., `30m`, `2h`, `1d`)

---

## Providers & Models

```bash
rusty providers                                # List all 40+ supported providers
rusty models list                              # Show cached model catalog
rusty models refresh --all                     # Refresh catalogs from all providers
rusty models set anthropic/claude-sonnet-4-6   # Set default model
rusty models status                            # Current model info
```

Model routing in config.toml:

```toml
[[model_routes]]
hint = "reasoning"
model_provider = "openrouter"
model = "anthropic/claude-sonnet-4-6"
```

---

## Gateway & Daemon

```bash
rusty gateway                                 # Start HTTP gateway (foreground)
rusty gateway -p 8080 --host 127.0.0.1        # Custom port/host

rusty daemon                                  # Gateway + channels + scheduler + heartbeat
rusty daemon -p 8080 --host 0.0.0.0           # Custom bind
```

**Gateway defaults:**
- Port: 42617
- Host: 127.0.0.1
- Pairing required: true
- Public bind allowed: false

---

## Service Management

OS service lifecycle (systemd on Linux, launchd on macOS).

```bash
rusty service install     # Install as system service
rusty service start       # Start the service
rusty service status      # Check service status
rusty service stop        # Stop the service
rusty service restart     # Restart the service
rusty service uninstall   # Remove the service
```

**Logs:**
- macOS: `~/.rusty/logs/daemon.stdout.log`
- Linux: `journalctl -u rusty`

---

## Channels

Channels are configured in `config.toml` under `[channels]` and `[channels_config.*]`.

```bash
rusty channels list       # List configured channels
rusty channels doctor     # Check channel health
```

Supported channels (21 total): Telegram, Discord, Slack, WhatsApp (Meta), WATI, Linq (iMessage/RCS/SMS), Email (IMAP/SMTP), IRC, Matrix, Nostr, Signal, Nextcloud Talk, and more.

Channel config example (Telegram):
```toml
[channels]
telegram = true

[channels_config.telegram]
bot_token = "..."
allowed_users = [123456789]
```

---

## Security & Emergency Stop

```bash
rusty estop --level kill-all                              # Stop everything
rusty estop --level network-kill                          # Block all network access
rusty estop --level domain-block --domain "*.example.com" # Block specific domains
rusty estop --level tool-freeze --tool shell              # Freeze specific tool
rusty estop status                                        # Check estop state
rusty estop resume --network                              # Resume (may require OTP)
```

**Estop levels:**
- `kill-all` — nuclear option, stops all agent activity
- `network-kill` — blocks all outbound network
- `domain-block` — blocks specific domain patterns
- `tool-freeze` — freezes individual tools

Autonomy lives on a risk profile and a runtime profile, both alias-keyed; the agent points at them via `[agents.<alias>] risk_profile = "..."` and `runtime_profile = "..."`:

```toml
[risk_profiles.assistant]
level = "supervised"                           # readonly | supervised | full
workspace_only = true
allowed_commands = ["git", "cargo", "python"]
forbidden_paths = ["/etc", "/root", "~/.ssh"]

[runtime_profiles.assistant]
max_actions_per_hour = 20
max_cost_per_day_cents = 500
```

---

## Hardware Peripherals

```bash
rusty hardware discover                              # Find USB devices
rusty hardware introspect /dev/ttyACM0               # Probe device capabilities
rusty peripheral list                                # List configured peripherals
rusty peripheral add nucleo-f401re /dev/ttyACM0      # Add peripheral
rusty peripheral flash-nucleo                        # Flash STM32 firmware
rusty peripheral flash --port /dev/cu.usbmodem101    # Flash Arduino firmware
```

**Supported boards:** STM32 Nucleo-F401RE, Arduino Uno R4, Raspberry Pi GPIO, ESP32.

Attach to agent session: `rusty agent -a assistant --peripheral nucleo-f401re:/dev/ttyACM0`

---

## Skills

```bash
rusty skills list         # List installed skills
rusty skills install <path-or-url>  # Install a skill
rusty skills audit        # Audit installed skills
rusty skills remove <name>  # Remove a skill
```

---

## Shell Completions

```bash
rusty completions zsh     # Generate Zsh completions
rusty completions bash    # Generate Bash completions
rusty completions fish    # Generate Fish completions
```

---

## Config File

Default location: `~/.rusty/config.toml`

Config resolution order (first match wins):
1. `RUSTY_CONFIG_DIR` environment variable
2. `RUSTY_WORKSPACE` environment variable
3. `~/.rusty/active_workspace.toml` marker file
4. `~/.rusty/config.toml` (default)

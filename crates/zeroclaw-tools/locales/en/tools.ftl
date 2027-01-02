# GENERATED from crates/zeroclaw-i18n/locales/en/tools.ftl by
# `cargo generate installers` - do not edit by hand. Edit the runtime catalogue
# instead, then regenerate. CI fails on drift via `cargo generate installers --check`.

# English tool descriptions (default locale, embedded at compile time)
#
# Keys follow the pattern: tool-{name-with-hyphens}
# e.g. "file_read" → "tool-file-read", "web_search_tool" → "tool-web-search-tool"
#
# Literal { and } in values must be escaped as {"{"}  and  {"}"} respectively.

# Keep the DISMISSED status marker literal when translating the surrounding text.
tool-ask-user-result-dismissed = DISMISSED: the question was closed without a choice.
tool-ask-user-timeout-secs-argument = 'timeout_secs' must be a non-negative whole number of seconds
# Keep the DISMISSED status marker literal when translating the surrounding text.
tool-escalate-result-dismissed = DISMISSED: the escalation was closed without a reply.

tool-backup = Create, list, verify, and restore shared data directory backups

tool-browser = Web/browser automation with pluggable backends (agent-browser, rust-native, computer_use). Supports DOM actions plus optional OS-level actions (mouse_move, mouse_click, mouse_drag, key_type, key_press, screen_capture) through a computer-use sidecar. Use 'snapshot' to map interactive elements to refs (@e1, @e2). Enforces browser.allowed_domains for open actions.
tool-browser-error-zero-timeout = browser.timeout_secs must be > 0
tool-browser-error-action-timeout = agent-browser '{ $action }' timed out after { $seconds }s (browser.timeout_secs); the subprocess was killed
tool-browser-error-probe-timeout = browser.backend='{ $backend }': agent-browser did not answer '--version' within { $seconds }s, so it was treated as unavailable. Check that `agent-browser --version` returns promptly on this host.
tool-browser-error-auto-probe-timeout = browser.backend='auto' found no usable backend: agent-browser did not answer '--version' within { $seconds }s, and neither rust-native nor computer-use is available. Check that `agent-browser --version` returns promptly on this host.
tool-browser-error-auto-probe-timeout-computer-use = browser.backend='auto' found no usable backend: agent-browser did not answer '--version' within { $seconds }s, rust-native is unavailable and computer-use is invalid ({ $error }). Check that `agent-browser --version` returns promptly on this host.

tool-browser-delegate = Delegate browser-based tasks to a browser-capable CLI for interacting with web applications like Teams, Outlook, Jira, Confluence

tool-browser-open = Open an approved HTTPS URL in the system browser. Security constraints: allowlist-only domains, no local/private hosts, no scraping.

tool-canvas-rendered = Rendered { $content_type } content to canvas '{ $canvas_id }' (frame: { $frame_id })
tool-canvas-cleared = Canvas '{ $canvas_id }' cleared
tool-canvas-already-empty = Canvas '{ $canvas_id }' was already empty
tool-canvas-eval-sent = Eval request sent to canvas '{ $canvas_id }' (frame: { $frame_id }). Result will be available to connected viewers.
tool-canvas-snapshot-empty = Canvas '{ $canvas_id }' has no content: it was never rendered or has been cleared, so nothing is displayed. Render it again to show something.
tool-canvas-render-not-saved = Canvas '{ $canvas_id }' shows content that could not be saved, so after a restart it may be empty or show older content.
tool-canvas-clear-not-saved = Canvas '{ $canvas_id }' is empty now, but its saved copy could not be removed, so the old content may come back after a restart.
tool-capability-status = Report whether a named capability can satisfy an intent now. V1 accepts only capability=browser. Read-only point-in-time guidance: it does not enable backends, change policy, or grant browser access. Destination and action policy still apply to each request. computer_use stays unknown until the desktop-control contract is implemented.
tool-capability-status-param-capability = Capability to query. V1 supports only browser.
tool-capability-status-guidance-disabled = Browser automation is disabled. Set browser.automation_enabled to true for an agent that needs it. This query does not enable the backend.
tool-capability-status-guidance-unsupported-build = The selected rust-native browser backend is not present in this build. Rebuild with the browser-native feature, or choose a compiled backend.
tool-capability-status-guidance-missing-configuration = Required non-secret browser configuration is absent or invalid. Check browser.backend and browser.timeout_secs. This query does not change configuration.
tool-capability-status-guidance-dependency-unavailable = The selected browser backend could not be reached by a bounded probe. Install or start the local agent-browser CLI or WebDriver. This query does not install software or start a sidecar.
tool-capability-status-guidance-policy-blocked = This agent's effective tool or security policy excludes browser automation. Ask the operator to adjust policy. This query cannot grant access.
tool-capability-status-guidance-available = A browser-specific backend is currently usable. Destination and action policy still apply to each request, and execution revalidates readiness.
tool-capability-status-guidance-unknown-computer-use = computer_use is not ordinary browser readiness. Desktop observation and input stay unresolved until the desktop-control contract is implemented. A reachable sidecar does not make browser automation available.
tool-capability-status-guidance-rebuild-required = Browser settings have changed. Rebuild this agent's tool registry before checking the new backend.
tool-capability-status-guidance-unknown-probe = Browser readiness could not be established safely because a bounded probe did not complete. Retry later. This query does not start a backend.
tool-capability-status-guidance-unsupported-capability = V1 capability_status accepts only capability=browser.
tool-capability-status-error-unsupported-capability = capability_status V1 supports only capability=browser.

tool-calculator-error-non-finite = Result is not a finite number ({ $value }); the inputs overflow or are outside the function's domain

tool-channel-room = Create rooms and invite users through an active channel. Provide a channel key such as 'matrix.default', action 'create_room' or 'invite_user', and the action-specific room fields.
tool-channel-room-param-action = Room-management action to perform.
tool-channel-room-param-channel = Active channel key such as 'matrix.default'.
tool-channel-room-param-name = Optional room name for create_room.
tool-channel-room-param-topic = Optional room topic for create_room.
tool-channel-room-param-invites = Optional user IDs to invite while creating the room.
tool-channel-room-param-visibility = Optional room visibility for create_room.
tool-channel-room-param-encryption = Whether to request room encryption during create_room.
tool-channel-room-param-room-id = Existing room ID for invite_user.
tool-channel-room-param-user-id = User ID to invite for invite_user.
tool-channel-room-error-security = Action blocked: { $err }
tool-channel-room-error-invalid-action = Invalid action '{ $action }': must be 'create_room' or 'invite_user'.
tool-channel-room-error-not-initialized = No channels available yet (channels not initialized).
tool-channel-room-error-channel-not-found = Channel '{ $channel }' not found. Available channels: { $available }
tool-channel-room-error-create-failed = Failed to create room: { $err }
tool-channel-room-error-invite-failed = Failed to invite user: { $err }
tool-channel-room-error-invites-array = 'invites' must be an array of strings.
tool-channel-room-error-invites-item = 'invites' must be an array of non-empty strings.
tool-channel-room-error-invalid-visibility = Invalid room visibility: { $err }
tool-channel-room-error-missing-param = Missing '{ $param }' parameter.
tool-channel-room-error-string-param = '{ $param }' must be a string.
tool-channel-room-error-bool-param = '{ $param }' must be a boolean.

tool-cloud-ops = Cloud transformation advisory tool. Analyzes IaC plans, assesses migration paths, reviews costs, and checks architecture against Well-Architected Framework pillars. Read-only: does not create or modify cloud resources.

tool-cloud-patterns = Cloud pattern library. Given a workload description, suggests applicable cloud-native architectural patterns (containerization, serverless, database modernization, etc.).

tool-composio = Execute actions on 1000+ apps via Composio (Gmail, Notion, GitHub, Slack, etc.). Use action='list' to see available actions (includes parameter names). action='execute' with action_name/tool_slug and params to run an action. If you are unsure of the exact params, pass 'text' instead with a natural-language description of what you want (Composio will resolve the correct parameters via NLP). action='list_accounts' or action='connected_accounts' to list OAuth-connected accounts. action='connect' with app/auth_config_id to get OAuth URL. connected_account_id is auto-resolved when omitted.
tool-composio-params-argument = 'params' must be a JSON object keyed by the action's parameter names

tool-content-search = Search file contents by regex pattern within the workspace. Supports ripgrep (rg) with grep or internal fallback. Output modes: 'content' (matching lines with context), 'files_with_matches' (file paths only), 'count' (match counts per file). Example: pattern='fn main', include='*.rs', output_mode='content'.
tool-content-search-bool-argument = '{ $param }' must be a boolean (true or false)
tool-content-search-integer-argument = '{ $param }' must be a non-negative whole number

tool-cron-add = Create a scheduled cron job (shell or agent) with cron/at/after/every schedules. Use job_type='agent' with a prompt to run the AI agent on schedule. For relative one-shot reminders such as 'in 10 minutes' or 'after 2 hours', use schedule={"{"}"kind":"after","after_seconds":...{"}"}; the runtime resolves it with the live clock when the tool executes. To deliver output to a configured channel, set delivery={"{"}"mode":"announce","channel":"discord","to":"<channel_id_or_chat_id>"{"}"}. For webhook deliveries that must thread through the originating conversation, also set delivery.thread_id="<reply_target>". Omitted delivery defaults to the current conversation only in supported channel turns with a reply target; otherwise it keeps mode 'none'. When delivery.mode is 'none', output is recorded in run history and no channel delivery is attempted. Do not say a reminder has a delivery destination unless the created job output has delivery_configured=true. This is the preferred tool for sending scheduled/delayed messages to users via channels.
tool-cron-add-param-delivery = Optional delivery config to send job output to a channel after each run. When created from a supported channel turn with a reply target, omitted fields default to announcing back to that conversation. Otherwise omitted delivery keeps mode 'none': output is recorded in run history but no channel delivery is attempted.

tool-cron-list = List the scheduled cron jobs owned by this agent, including delivery configuration. delivery_configured=false means job output is recorded but no delivery channel destination is configured.

tool-cron-remove = Remove a cron job by id

tool-cron-run = Force-run a cron job immediately and record run history. The output field is execution output, not proof of delivery; do not treat reminder text there as evidence that the user received or will receive a message. Use delivery, output_delivered, and delivery_configured to describe delivery accurately.

tool-cron-runs = List recent run history for a cron job

tool-cron-update = Patch an existing cron job (schedule, command, prompt, enabled, delivery, model, etc.)

tool-data-management = Shared data directory retention preview and storage statistics

tool-delegate = Delegate a subtask to a specialized agent. Use when: a task benefits from a different model (e.g. fast summarization, deep reasoning, code generation). The sub-agent runs a single prompt by default; a target whose runtime profile is agentic can iterate with a filtered tool-call loop.

tool-escalate-to-human = Escalate a situation to a human operator. Send a structured message to the active channel. High and critical urgency also notify the channels in `[escalation] alert_channels`, which can serve as a fallback if the active channel cannot deliver. The active channel never receives a duplicate alert. When alerts are requested without waiting, `alerted_to` lists the channels that accepted the alert. An empty list means only the active channel received it. Set `wait_for_response` to wait for a human reply. A successful wait returns only the reply. If only alternate channels accepted the escalation, the result lists them and no reply can be collected this turn. Do not resend the escalation in that case.
tool-escalate-to-human-error-send-failed = Failed to send escalation to channel '{ $channel }': { $error }.
tool-escalate-to-human-error-send-failed-alerts-failed = Failed to send escalation to channel '{ $channel }': { $error }. The configured `[escalation] alert_channels` could not deliver it either.
tool-escalate-to-human-error-no-reply-origin-failed = Channel '{ $channel }' could not take the escalation ({ $error }), so it was sent to `[escalation] alert_channels` instead, and { $alerted } accepted it. Those channels cannot return a reply to this turn, so `wait_for_response` cannot be honored. The escalation has been delivered; do not send it again.
tool-escalate-to-human-error-no-reply-undeliverable-origin = Channel '{ $channel }' cannot deliver an escalation message, so it was sent to `[escalation] alert_channels` instead, and { $delivered } accepted it. Those channels cannot return a reply to this turn, so `wait_for_response` cannot be honored. The escalation has been delivered; do not send it again.
tool-escalate-to-human-note-delivered-via-alerts = Channel '{ $channel }' could not take the escalation; it was delivered to the configured alert channels instead.
tool-escalate-to-human-timeout-secs-argument = 'timeout_secs' must be a non-negative whole number of seconds
tool-escalate-to-human-note-no-alert-accepted = No configured `[escalation] alert_channels` accepted this alert; only the origin channel received it.

tool-file-edit = Edit a file by replacing an exact string match with new content

tool-file-download = Download a file from the configured remote endpoint and write it to the agent's workspace. Supply the identifier of the document to fetch and a workspace-relative destination path; the endpoint URL is fixed by host config and is never model-controlled. Bytes are streamed straight to disk and are not loaded into model context. Returns the HTTP status, the number of bytes written, and the destination path.
tool-file-download-param-document-id = Identifier of the document to fetch from the configured endpoint.
tool-file-download-param-dest-path = Workspace-relative path to write the file to. The parent directory must already exist.
tool-file-download-error-disabled = file_download is disabled: [file_download].url is not configured
tool-file-download-error-read-only = Action blocked: autonomy is read-only
tool-file-download-error-rate-limited-hour = Rate limit exceeded: too many actions in the last hour
tool-file-download-error-rate-limited-budget = Rate limit exceeded: action budget exhausted
tool-file-download-error-missing-document-id = Missing 'document_id' parameter
tool-file-download-error-missing-dest-path = Missing 'dest_path' parameter
tool-file-download-error-invalid-file-name = Invalid dest_path '{ $dest_path }': must end in a concrete file name
tool-file-download-error-no-parent = Invalid dest_path '{ $dest_path }': has no parent directory
tool-file-download-error-resolve-dir = Cannot resolve destination directory for '{ $dest_path }': { $err }
tool-file-download-error-bad-scheme = file_download endpoint URL scheme '{ $scheme }' is not supported; only http:// and https:// are allowed
tool-file-download-error-invalid-url = file_download endpoint URL is invalid: { $err }
tool-file-download-error-private-host = file_download endpoint host '{ $host }' is loopback / private / link-local. To allow this host, add it (or "*") to { $config_key } in config.toml
tool-file-download-error-metadata-endpoint = file_download endpoint host '{ $host }' resolved to cloud metadata or credential-delivery address { $ip }, which cannot be enabled by file_download.allowed_private_hosts
tool-file-download-error-invalid-nat64-prefix = file_download config '{ $config_key }' contains malformed entry '{ $prefix }': fix or remove it, then retry (a network-specific NAT64 prefix must be an IPv6 CIDR with length 32, 40, 48, 56, 64, or 96)
tool-file-download-error-client-build = Failed to build download client: { $err }
tool-file-download-error-request = Download request failed: { $err }
tool-file-download-error-status = Download endpoint returned status { $status }
tool-file-download-error-too-large-reported = Download too large: endpoint reports { $len } bytes (limit: { $limit } bytes)
tool-file-download-error-too-large-stream = Download too large: exceeded limit of { $limit } bytes
tool-file-download-error-temp-create = Failed to create temporary download file: { $err }
tool-file-download-error-read-body = Failed while reading response body: { $err }
tool-file-download-error-write-body = Failed while writing downloaded bytes: { $err }
tool-file-download-error-flush = Failed to flush downloaded file: { $err }
tool-file-download-error-move = Failed to move downloaded file into place: { $err }
tool-file-download-success = Downloaded { $written } bytes to { $dest_path } ({ $status })

tool-file-read = Read file contents with line numbers. Supports partial reading via offset and limit. Binary and image files are rejected (use the read_image tool to view png, jpeg, webp, gif, and tiff, or image_info for metadata). Set encoding="base64" to return raw bytes base64-encoded (for binary files such as .pdf/.xlsx/.docx); offset/limit are ignored in that mode.

tool-file-write = Write contents to a file in the workspace
tool-file-write-result-existing = Written { $bytes } bytes to { $path }. Before write: existing file, { $previous_bytes } bytes. Previous contents are omitted from this result.
tool-file-write-result-absent = Written { $bytes } bytes to { $path }. Before write: file absent. Previous contents are omitted from this result.
tool-file-write-error-path-blocked = Path blocked by security policy: '{ $path }'
tool-file-write-error-missing-parent = Invalid path: missing parent directory
tool-file-write-error-no-existing-parent = Failed to resolve an existing parent directory
tool-file-write-error-parent-binding = Failed to resolve the file-write parent path: '{ $path }'
tool-file-write-error-missing-name = Invalid path: missing file name
tool-file-write-error-runtime-config = Runtime configuration files cannot be changed with file_write: '{ $path }'
tool-file-write-error-capability-binding = Failed to bind the file-write parent to an authorized directory
tool-identity-history-unavailable = Cannot preserve identity history. The file was not replaced.
tool-file-write-error-symlink = Refusing to write through a symlink: '{ $path }'
tool-filesystem-boundary-error-symlink = Refusing to follow a symlink at '{ $path }'
tool-filesystem-boundary-error-contained = Path must be relative and contained: '{ $path }'
tool-filesystem-boundary-error-not-directory = Path component is not a directory: '{ $path }'
tool-filesystem-boundary-error-not-regular = Refusing to open a non-regular file: '{ $path }'
tool-data-management-error-purge-disabled = Confirmed purge is unavailable; use dry_run to preview eligible files
tool-data-management-error-read-blocked = Shared data path is not readable under the security policy: '{ $path }'
tool-backup-error-max-keep = Backup retention max_keep must be at least 1
tool-backup-error-action-blocked = Backup mutation is blocked by the security policy
tool-backup-error-source-overlap = Backup source cannot contain the backup output directory: '{ $path }'
tool-backup-error-rotation-platform = Backup rotation is unavailable on this platform because recursive deletion cannot preserve the verified directory-handle boundary
tool-backup-error-not-found = Backup not found: '{ $name }'
tool-backup-error-integrity = Integrity check failed
tool-backup-error-non-utf8 = Backup contains a non-UTF-8 entry name
tool-backup-error-contained = Backup path must stay within the shared data directory: '{ $path }'
tool-backup-error-invalid-name = Invalid backup name: '{ $name }'
tool-backup-error-symlink = Refusing to traverse a symlink in backup data: '{ $path }'
tool-backup-error-not-directory = Backup path is not a directory: '{ $path }'
tool-backup-error-is-directory = Backup file destination is a directory: '{ $path }'
tool-backup-error-special-file = Refusing to traverse a special file in backup data: '{ $path }'
tool-backup-error-read-blocked = Shared data path is not readable under the security policy: '{ $path }'
tool-backup-error-write-blocked = Backup destination is not writable under the security policy: '{ $path }'

tool-git-operations = Perform structured Git operations (status, diff, log, branch, commit, add, checkout, stash, worktree). Provides parsed JSON output and integrates with security policy for autonomy controls.
tool-git-operations-error-not-in-repo = Not in a Git repository at '{ $path }'. Choose a path inside a Git worktree, pass 'path' for a repository subdirectory, or initialize a repository before running git_operations.
tool-git-operations-error-repository-outside-authorized-roots = No Git repository is reachable within the authorized roots for '{ $path }'. Choose a path inside a repository covered by the applicable allowed root, or initialize a repository before running git_operations.
tool-git-operations-error-repository-not-authorized = Git repository metadata at '{ $path }' is not authorized for this operation. Choose a repository covered by the applicable allowed root.
tool-git-operations-error-path-not-authorized = Git path '{ $path }' is not authorized for this operation. Choose a path covered by the applicable allowed root.
tool-git-operations-error-preflight-read-denied = { $operation } blocked: '{ $path }' is denied by the current read policy
tool-git-operations-error-preflight-write-denied = { $operation } blocked: '{ $path }' is denied by the current write policy
tool-git-operations-error-pathset-unlisted = { $operation } blocked: cannot determine which files it would affect: { $error }
tool-git-operations-error-pathset-trailing-bytes = { $operation } blocked: preflight could not prove the affected pathset (NUL-delimited git output ended with trailing non-NUL bytes)
tool-git-operations-error-pathset-empty-entry = { $operation } blocked: preflight could not prove the affected pathset (empty entry inside NUL-delimited git output)
tool-git-operations-error-pathset-non-utf8 = { $operation } blocked: preflight could not prove the affected pathset (repository path is not valid UTF-8: { $path }); refusing to authorize a pathname that cannot be matched exactly against the policy
tool-git-operations-error-worktree-remove-unlisted = Worktree remove blocked: cannot enumerate '{ $path }': { $error }
tool-git-operations-error-worktree-remove-uninspectable = Worktree remove blocked: cannot inspect '{ $path }': { $error }
tool-git-operations-error-branch-moved = branch '{ $branch }' moved or vanished between resolution and execution; HEAD can no longer be attached to the pinned commit '{ $pinned }' — the working tree stays detached at the authorized commit
tool-git-operations-error-branch-occupied = branch '{ $branch }' is already checked out in worktree at '{ $holder }'; refusing to attach HEAD — the working tree stays detached at the pinned commit '{ $pinned }'
tool-git-operations-error-remote-ref-moved = { $operation } failed: remote-tracking ref '{ $refname }' moved between resolution and execution ('{ $tip }' is not the pinned commit '{ $pinned }'); refusing to create '{ $branch }' anywhere but at the pinned commit
tool-git-operations-error-stash-empty = No stash entries found.
tool-git-operations-error-stash-base-changed = Stash pop blocked because tracked paths were removed or changed type since the stash was created. Git may restore files to unchecked destinations. The stash is unchanged.
tool-git-operations-note-stash-kept = Restored stash entry '{ $commit }'. It stays in the stash list: Git can drop a stash entry only by position, which another Git process can change, so removing it is left to you (the stash drop action, or git stash drop).

tool-git-forge-error-requires-field = { $resource }.{ $action } requires '{ $field }'.
tool-git-forge-error-requires-number = { $resource }.{ $action } requires 'number'.
tool-git-forge-error-issue-close-reason = issue.close 'reason' must be 'completed' or 'not_planned'.
tool-git-forge-error-pull-merge-method = pull.merge 'method' must be 'merge', 'squash', or 'rebase'.
tool-git-forge-error-review-verdict = review.create 'verdict' must be approve|request_changes|comment, got '{ $verdict }'.
tool-git-forge-error-unknown-cell = unknown or unsupported resource/action '{ $resource }.{ $action }'. Call action 'describe' for the supported grid, or use 'raw' for anything unlisted.
tool-git-forge-error-no-channels = No channels available yet (channels not initialized).
tool-git-forge-error-raw-requires-method = 'raw' requires 'method'.
tool-git-forge-error-raw-requires-path = 'raw' requires 'path'.
tool-git-forge-error-requires-resource = a typed call requires 'resource' (or use action 'raw'/'describe').
tool-git-forge-error-missing-repo = Missing 'repo' (expected 'owner/repo').

tool-glob-search = Search for files matching a glob pattern within the workspace, or under an allowed root with an absolute pattern. Returns a sorted list of matching file paths: relative to the workspace root, absolute for files outside it. Examples: '**/*.rs' (all Rust files), 'src/**/mod.rs' (all mod.rs in src).

tool-google-workspace = Interact with Google Workspace services (Drive, Gmail, Calendar, Sheets, Docs, etc.) via the gws CLI. Requires gws to be installed and authenticated.

tool-hardware-board-info = Return full board info (chip, architecture, memory map) for connected hardware. Use when: user asks for 'board info', 'what board do I have', 'connected hardware', 'chip info', 'what hardware', or 'memory map'.

tool-hardware-memory-map = Return the memory map (flash and RAM address ranges) for connected hardware. Use when: user asks for 'upper and lower memory addresses', 'memory map', 'address space', or 'readable addresses'. Returns flash/RAM ranges from datasheets.

tool-hardware-memory-read = Read actual memory/register values from Nucleo via USB. Use when: user asks to 'read register values', 'read memory at address', 'dump memory', 'lower memory 0-126', or 'give address and value'. Returns hex dump. Requires Nucleo connected via USB and probe feature. Params: address (hex, e.g. 0x20000000 for RAM start), length (bytes, default 128).

tool-http-request = Make HTTP requests to external APIs. Supports GET, POST, PUT, DELETE, PATCH, HEAD, OPTIONS methods. Security constraints: allowlist-only domains, no local/private hosts, configurable timeout and response size limits.

tool-image-info = Read image file metadata (format, dimensions, size) and optionally return base64-encoded data.

tool-jira = Interact with Jira: read tickets, search with JQL, add comments, list projects and per-issue transitions, transition an issue through its workflow, and create new issues.

tool-knowledge = Manage a knowledge graph of architecture decisions, solution patterns, lessons learned, experts, and relationship links.
tool-knowledge-desc-filters = Filter by node type, source project and all listed tags. Text search returns the 20 highest-ranked matches across the filtered nodes.
tool-knowledge-capture-tags-argument = 'tags' for capture must be an array of strings

tool-linkedin = Manage LinkedIn: create posts, list your posts, comment, react, delete posts, view engagement, get profile info, and read the configured content strategy. Requires LINKEDIN_* credentials in .env file.
tool-linkedin-scheduled-at-argument = 'scheduled_at' must be an RFC 3339 timestamp with a UTC offset, e.g. '2026-03-17T08:00:00Z'

tool-discord-search = Search Discord message history stored in discord.db. Use to find past messages, summarize channel activity, or look up what users said. Supports keyword search and optional filters: channel_id, since, until.

tool-memory-forget = Remove a memory by key. Use to delete outdated facts or sensitive data. Returns whether the memory was found and removed.

tool-memory-purge = Delete all memories in a namespace or session and report how many were deleted. If you supply both, the tool purges the namespace first. Those memories stay deleted even if the session purge fails. This operation cannot be undone.
tool-memory-purge-namespace = Purged { $count } memories from namespace '{ $namespace }'
tool-memory-purge-session = Purged { $count } memories from session '{ $session_id }'
tool-memory-purge-error-session = Failed to purge session: { $error }

tool-memory-recall = Search long-term memory for relevant facts, preferences, or context. Returns scored results ranked by relevance. Omit the query or pass bare * to return recent memories.
tool-memory-recall-search-mode = Override the configured strategy for this SQLite search. Choose bm25 (keywords), embedding (semantic), or hybrid (both). On shared SQLite memory, explicitly requesting embedding or hybrid can send the query text to the configured embedding provider, even when bm25 is the default. Private memory and other backends keep their native search.
tool-memory-recall-invalid-search-mode = Invalid search_mode. Use bm25, embedding, or hybrid.

tool-memory-store = Store a fact, preference, or note in long-term memory. Use category 'core' for permanent facts, 'daily' for session notes, 'conversation' for chat context, or a custom category name.

tool-microsoft365 = Microsoft 365 integration: manage Outlook mail, Teams messages, Calendar events, OneDrive files, and SharePoint search via Microsoft Graph API
tool-microsoft365-attendees-argument = attendees must be an array of email addresses

tool-model-routing-config = Manage default model settings, scenario-based provider/model routes, classification rules, and aliased agent profiles
tool-model-routing-config-invalid-scenario = Invalid upsert_scenario arguments. Supply nonempty strings for: { $required }. Fix missing, non-string, or blank fields: { $invalid }.
tool-model-routing-config-error-missing-risk-profile = agent `{$agent}` references missing risk profile `{$profile}`
tool-model-routing-config-error-shared-risk-profile = risk profile `{$profile}` is shared by another agent; refusing an agent-scoped mutation
tool-model-routing-config-error-risk-profile-collision = risk profile `{$profile}` already exists; refusing to overwrite it while isolating agent `{$agent}`
tool-model-routing-config-error-missing-runtime-profile = agent `{$agent}` references missing runtime profile `{$profile}`
tool-model-routing-config-error-shared-runtime-profile = runtime profile `{$profile}` is shared by another agent; refusing an agent-scoped mutation
tool-model-routing-config-error-runtime-profile-collision = runtime profile `{$profile}` already exists; refusing to overwrite it while isolating agent `{$agent}`

tool-notion = Interact with Notion: query databases, read/create/update pages, and search the workspace.
tool-notion-error-response-too-large = Notion { $operation } response exceeded the { $limit } byte limit


tool-project-intel = Project delivery intelligence: generate status reports, detect risks, draft client updates, summarize sprints, and estimate effort. Read-only analysis tool.

tool-proxy-config = Manage ZeroClaw proxy settings (scope: environment | zeroclaw | services), including runtime and process env application

tool-pushover = Send a Pushover notification to your device. Requires PUSHOVER_TOKEN and PUSHOVER_USER_KEY in .env file.

tool-read-image = Load a local image file into visual context so you can see it, the way file_read loads text and a user attachment submits a file. Accepts png, jpeg, webp, and gif directly, and tiff by transcoding it to png (first page only for a multi-page tiff). The name and bytes must agree. The image is declared as an attachment on this result and sent to vision-capable models on the next call of this turn; it is not written into the result text. Use image_info for metadata only, or file_read with encoding="base64" for raw bytes.
tool-read-image-entered = Entered image into context: { $path } ({ $format }, { $size } bytes). The image is attached for vision-capable models on this turn.
tool-read-image-entered-transcoded = Entered image into context: { $path } (source { $source_format }, attached as { $format }, { $size } bytes). The image is attached for vision-capable models on this turn.
tool-read-image-error-missing-path = Missing 'path' parameter
tool-read-image-error-not-found = File not found: { $path }
tool-read-image-error-resolve = Failed to resolve file path: { $error }
tool-read-image-error-not-readable = Resolved image path is outside the allowed readable roots.
tool-read-image-error-not-file = Path is not a file: { $path }
tool-read-image-error-metadata = Failed to read file metadata: { $error }
tool-read-image-error-too-large = Image too large: { $size } bytes (max { $max } bytes)
tool-read-image-error-read = Failed to read image file: { $error }
tool-read-image-error-not-loadable = { $path } is not a vision-loadable image. read_image accepts png, jpeg, webp, gif, and tiff whose name and bytes agree. Use image_info for metadata, or file_read with encoding="base64" for raw bytes.
tool-read-image-error-transcode = Could not transcode { $path } from { $format }: { $error }
tool-read-image-error-transcode-too-large = Transcoded image of { $path } is { $size } bytes, over the { $max } byte attachment limit.
tool-read-image-error-contents = { $path } is named as an image but its bytes are not png, jpeg, webp, or gif.
tool-read-image-error-mismatch = { $path } is named as { $declared } but the bytes are { $actual }. read_image will not attach an image the vision path would drop.
tool-read-image-error-unreadable = { $path } is a { $format } image but could not be decoded: { $error }. read_image will not declare an image it cannot read.

tool-read-skill = Read the full source file for an available skill by name. Use this when its prompt entry says the instructions load on demand.

tool-schedule = Manage scheduled shell-only tasks. Actions: create/add/once/list/get/cancel/remove/pause/resume. WARNING: This tool creates shell jobs whose output is only logged, NOT delivered to any channel. To send a scheduled message to Discord/Telegram/Slack/Matrix, use the cron_add tool with job_type='agent' and a delivery config like {"{"}"mode":"announce","channel":"discord","to":"<channel_id>"{"}"}.

tool-sessions-history-header = Session '{ $session_id }': showing { $shown }/{ $total } messages
tool-sessions-send = Deprecated legacy compatibility tool. Appends content to an existing Chat session's conversation history as an ordinary 'user' message. This does not notify or run the session and is not live message delivery. Use send_message_to_peer for agent-to-agent messaging.
tool-sessions-send-param-session-id = The existing Chat session ID whose legacy history should be appended (for example, telegram__user123). Gateway dashboard sessions may be addressed by their dashboard ID or by gw_<id>.
tool-sessions-send-param-message = Legacy content to append as an ordinary 'user' message; this does not notify or run the session.
tool-sessions-send-output-appended = Legacy content appended to session '{ $session_id }' as an ordinary 'user' message. No notification, live delivery, or agent execution occurred. Use send_message_to_peer for agent-to-agent messaging.
tool-sessions-send-output-appended-alias = Legacy content appended to session '{ $session_id }' (requested '{ $requested_id }') as an ordinary 'user' message. No notification, live delivery, or agent execution occurred. Use send_message_to_peer for agent-to-agent messaging.
tool-sessions-send-error-append = Failed to append content to session history: { $error }
tool-sessions-send-error-acp-unsupported = { $tool } does not support { $channel } sessions because durable transcript writes do not deliver messages to the live { $product } session.
tool-sessions-current-channel = Channel: { $channel }
tool-sessions-search = Search the calling agent's past session messages by keyword. Returns a JSON array of hits, newest first, with session key, message id, role, creation time, and a short content snippet.
tool-sessions-search-param-query = Search terms to match against message content
tool-sessions-search-param-limit = Max hits to return, from { $min } to { $max } (default: { $default })
tool-sessions-search-param-session-key = Restrict the search to one session key
tool-sessions-search-param-roles = Restrict hits to these message roles
tool-sessions-search-error-empty-query = query must not be empty
tool-sessions-search-error-search = Session search failed: { $err }

tool-screenshot = Capture a screenshot of the current screen. Returns the saved file path.
tool-browser-screenshot-error-path-not-allowed = Screenshot path '{ $path }' is not in the workspace allowlist
tool-browser-screenshot-error-parent-not-exist = Screenshot path '{ $path }' parent directory '{ $parent }' does not exist
tool-browser-screenshot-error-path-outside-workspace = Screenshot path '{ $path }' resolves to '{ $canonical }' which is outside the workspace
tool-browser-screenshot-error-missing-filename = Screenshot path '{ $path }' is missing a filename component
tool-browser-screenshot-error-runtime-config-target = Cannot write screenshot to runtime config path '{ $target }'
tool-browser-screenshot-error-symlink-target = Cannot write screenshot to symlink target '{ $target }'
tool-browser-screenshot-error-path-not-utf8 = Screenshot path '{ $path }' resolves to a non-UTF-8 pathname; refusing to write through a lossy conversion
tool-browser-screenshot-error-computeruse-non-string-path = Screenshot 'path' parameter must be a string, got { $path }
tool-browser-screenshot-error-non-string-path = Screenshot 'path' must be a string or absent
tool-browser-screenshot-error-args-not-object = Screenshot arguments must be a JSON object
tool-browser-screenshot-error-sidecar-no-png-data = computer-use sidecar did not return PNG data
tool-browser-screenshot-error-sidecar-empty-png = computer-use sidecar returned an empty screenshot payload
tool-browser-screenshot-error-sidecar-not-png = computer-use sidecar returned a non-PNG screenshot payload
tool-browser-screenshot-error-sidecar-non-json-success = computer-use sidecar returned a non-JSON success response for a path-bearing screenshot; the requested file was not written
tool-browser-screenshot-error-allocated-target-exists = Allocated screenshot target '{ $filename }' already exists; pass an explicit `path` instead of overwriting it

tool-security-ops = Security operations tool for managed cybersecurity services. Actions: triage_alert (classify/prioritize alerts), run_playbook (execute incident response steps), parse_vulnerability (parse scan results), generate_report (create security posture reports), list_playbooks (list available playbooks), alert_stats (summarize alert metrics).

tool-shell = Execute a shell command in the workspace directory

tool-sop-advance = Report the result of the current SOP step and advance to the next step. Provide the run_id, whether the step succeeded or failed, and a brief output summary.

tool-sop-approve = Approve a pending SOP step that is waiting for operator approval. Returns the step instruction to execute. Use sop_status to see which runs are waiting.

tool-sop-execute = Manually trigger a Standard Operating Procedure (SOP) by name. Returns the run ID and first step instruction. Use sop_list to see available SOPs.

tool-sop-list = List all loaded Standard Operating Procedures (SOPs) with their triggers, priority, step count, and active run count. Optionally filter by name or priority.

tool-sop-status = Query SOP execution status. Provide run_id for a specific run, or sop_name to list runs for that SOP. With no arguments, shows all active runs.

tool-tool-search = Fetch full schema definitions for deferred MCP tools so they can be called. Use "select:name1,name2" for exact match or keywords to search.

tool-web-fetch = Fetch a web page and return its content as clean plain text. HTML pages are automatically converted to readable text. JSON and plain text responses are returned as-is. Only GET requests; follows redirects. Security: allowlist-only domains, no local/private hosts.
tool-web-fetch-error-provenance = web_fetch refused: {$host} was not named by the user, this exact link did not appear earlier in the conversation (a message, a search result or a fetched page), and the host is not on the known-sites list. Search for the page and open a result link.
tool-web-fetch-error-provenance-url = web_fetch refused: the URL could not be parsed

tool-web-search-tool = Search the web for information. Returns search results, or a cited answer and source URLs with the Codex backend. Use this to find current information, news, or research topics.
tool-web-search-tool-error-http-summary = { $provider } search failed
tool-web-search-tool-error-codex-http = Codex search returned HTTP { $status }
tool-web-search-tool-error-codex-not-found = The configured Codex search profile was not found.
tool-web-search-tool-error-codex-unreadable = Codex search could not read the local account store.
tool-web-search-tool-error-codex-mismatch = The Codex search token and the stored account ID belong to different accounts.
tool-web-search-tool-error-codex-credentials = Codex search needs an OAuth profile with an access token and an account ID.
tool-web-search-tool-error-codex-query = Codex search requires a query of 1–8192 bytes.
tool-web-search-tool-error-codex-endpoint = Codex search requires the native Codex endpoint.
tool-web-search-tool-error-codex-client = Codex search could not initialize the HTTP client.
tool-web-search-tool-error-codex-request = Codex search could not prepare the request.
tool-web-search-tool-error-codex-transport = The Codex search request failed or timed out.
tool-web-search-tool-error-codex-interrupted = The Codex search response stream was interrupted.
tool-web-search-tool-error-codex-too-large = The Codex search response exceeded the size limit.
tool-web-search-tool-error-codex-invalid-response = Codex search returned an invalid response.
tool-web-search-tool-error-codex-incomplete = Codex search did not complete.
tool-web-search-tool-error-codex-uncited = Codex did not return a completed search with a cited answer.
tool-web-search-tool-error-codex-failed = Codex search failed.
tool-web-search-tool-error-codex-reload = The Codex billing profile changed. Reload before searching; no request was sent.
tool-web-search-tool-error-codex-external = Codex search cannot use a 1Password access-token reference. Select a profile with a locally stored OAuth access token.
tool-web-search-tool-error-codex-expired = The research token expired. Run `zeroclaw auth refresh --model-provider openai-codex --profile PROFILE` with the configured profile. If refresh does not renew it, sign in again with `zeroclaw auth login --model-provider openai-codex --profile NAME`. For login use the short name without the `openai-codex:` prefix. Login activates that profile; restore your chat profile with `zeroclaw auth use` if needed.
tool-web-search-tool-error-codex-reauth = The research access token expired before its stored expiry. Sign in again with `zeroclaw auth login --model-provider openai-codex --profile NAME`. Use the short name without the `openai-codex:` prefix. Login activates that profile; restore your chat profile with `zeroclaw auth use` if needed.
tool-web-search-tool-error-codex-changed = Codex search settings changed before dispatch; no request was sent.
tool-web-search-tool-error-codex-revoked = Codex search is no longer enabled
tool-web-search-tool-error-codex-model = Codex search requires [web_search] codex_model
tool-web-search-tool-error-codex-profile = Codex search requires [web_search] codex_auth_profile
tool-web-search-tool-error-codex-store = Codex search requires the configured auth store
tool-web-search-tool-error-codex-budget = Codex search requires an action budget
tool-web-search-tool-error-codex-rate-limited = Rate limit exceeded: too many actions in the last hour
tool-web-search-tool-error-duckduckgo-blocked = DuckDuckGo is rate-limiting this machine. Do not retry or rephrase the search; wait a few minutes, fetch known URLs directly with web_fetch, or configure SearXNG, Brave, or Tavily as the web_search provider.
tool-web-search-tool-error-rate-limited = The search provider is rate-limiting these searches. Do not retry or rephrase the search in this turn; answer from the results you already have, or fetch known URLs directly with web_fetch.
tool-web-search-tool-error-searxng-not-configured = SearXNG instance URL not configured. Set [web_search] searxng_instance_url in config.toml, or override it with the ZEROCLAW_web_search__searxng_instance_url environment variable.
tool-web-search-tool-error-deepseek-query-length = DeepSeek search queries can contain at most { $limit } Unicode characters. Shorten the query and try again.
tool-web-search-tool-error-deepseek-key-missing = Set [web_search] deepseek_api_key in config.toml or supply ZEROCLAW_web_search__deepseek_api_key.
tool-web-search-tool-error-deepseek-config-read = Could not read config.toml for the DeepSeek search API key.
tool-web-search-tool-error-deepseek-config-parse = Check the TOML syntax and field types in config.toml before retrying DeepSeek search.
tool-web-search-tool-error-deepseek-key-resolve = Could not resolve the DeepSeek search API key. Check [web_search] deepseek_api_key in config.toml.
tool-web-search-tool-note-truncated-results = (further results omitted)
tool-web-search-tool-error-anysearch-config-parse = Failed to parse config file { $path } for AnySearch API key ({ $error_code }{ $location })
tool-web-search-tool-error-anysearch-config-parse-line = , line { $line }
tool-web-search-tool-error-anysearch-config-read = Failed to read config file { $path } for AnySearch API key: { $error }
tool-web-search-tool-error-anysearch-response-too-large = AnySearch response exceeds the { $limit } byte size limit
tool-web-search-tool-error-parallel-invalid-response = Parallel returned invalid web search results.
tool-web-search-tool-error-parallel-timeout = Parallel web search timed out (search_status=unavailable, transport=timeout).
tool-web-search-tool-error-anysearch-invalid-response = Invalid AnySearch API response
tool-web-search-tool-error-anysearch-api = AnySearch returned error (code { $code }): { $message }
tool-web-search-tool-anysearch-no-title = No title
tool-web-search-tool-anysearch-no-error-details = no error details
tool-web-search-tool-error-firecrawl-api-key-not-configured = Firecrawl API key not configured. Set [web_search] firecrawl_api_key in config.toml (or ZEROCLAW_web_search__firecrawl_api_key). Obtain one at https://www.firecrawl.dev/app/api-keys?utm_source=zeroclaw&utm_medium=integration
tool-web-search-tool-error-firecrawl-api-key-decrypted-empty = Firecrawl API key not configured (decrypted value is empty)
tool-web-search-tool-error-firecrawl-config-read = Failed to read config file { $path } for Firecrawl API key: { $error }
tool-web-search-tool-error-firecrawl-config-parse = Failed to parse config file { $path } for Firecrawl API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-firecrawl-config-parse-line = , line={ $line }
tool-web-search-tool-error-firecrawl-invalid-response = Invalid Firecrawl API response
tool-web-search-tool-error-firecrawl-api = Firecrawl search returned an error: { $message }
tool-web-search-tool-firecrawl-no-title = No title
tool-web-search-tool-firecrawl-no-error-details = (no message)
tool-web-search-tool-error-specstream-api-key-not-configured = SpecStream API key not configured. Set [web_search] specstream_api_key in config.toml (or ZEROCLAW_web_search__specstream_api_key). Create one at https://specstream.ai
tool-web-search-tool-error-specstream-api-key-decrypted-empty = SpecStream API key not configured (decrypted value is empty)
tool-web-search-tool-error-specstream-config-read = Failed to read config file { $path } for SpecStream API key: { $error }
tool-web-search-tool-error-specstream-config-parse = Failed to parse config file { $path } for SpecStream API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-specstream-config-parse-line = , line={ $line }
tool-web-search-tool-error-specstream-invalid-response = Invalid SpecStream API response
tool-web-search-tool-error-exa-api-key-not-configured = Exa API key not configured. Set [web_search] exa_api_key in config.toml (or ZEROCLAW_web_search__exa_api_key). Create one at https://dashboard.exa.ai/api-keys
tool-web-search-tool-error-exa-api-key-decrypted-empty = Exa API key not configured (decrypted value is empty)
tool-web-search-tool-error-exa-config-read = Failed to read config file { $path } for Exa API key: { $error }
tool-web-search-tool-error-exa-config-parse = Failed to parse config file { $path } for Exa API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-exa-config-parse-line = , line={ $line }
tool-web-search-tool-error-exa-invalid-response = Invalid Exa API response
tool-web-search-tool-error-exa-invalid-search-type = Invalid [web_search] exa_search_type { $value }: expected "auto" or "lite"
tool-web-search-tool-error-autom-api-key-not-configured = Autom API key not configured. Set [web_search] autom_api_key in config.toml (or ZEROCLAW_web_search__autom_api_key). Obtain one at https://autom.dev
tool-web-search-tool-error-autom-api-key-decrypted-empty = Autom API key not configured (decrypted value is empty)
tool-web-search-tool-error-autom-config-read = Failed to read config file { $path } for Autom API key: { $error }
tool-web-search-tool-error-autom-config-parse = Failed to parse config file { $path } for Autom API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-autom-config-parse-line = , line={ $line }
tool-web-search-tool-error-autom-unknown-engine = Unknown Autom engine '{ $engine }' in [web_search] autom_engine. Use one of: { $engines }
tool-web-search-tool-error-autom-invalid-response = Invalid Autom API response
tool-web-search-tool-error-autom-api = Autom returned an error: { $message }
tool-web-search-tool-autom-no-title = No title
tool-web-search-tool-error-sofya-api-key-not-configured = Sofya API key not configured. Set [web_search] sofya_api_key in config.toml (or ZEROCLAW_web_search__sofya_api_key). Obtain one at https://sofya.co/dashboard
tool-web-search-tool-error-sofya-api-key-decrypted-empty = Sofya API key not configured (decrypted value is empty)
tool-web-search-tool-error-sofya-config-read = Failed to read config file { $path } for Sofya API key: { $error }
tool-web-search-tool-error-sofya-config-parse = Failed to parse config file { $path } for Sofya API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-sofya-config-parse-line = , line={ $line }
tool-web-search-tool-error-sofya-invalid-response = Invalid Sofya API response
tool-web-search-tool-sofya-no-title = No title
tool-web-search-tool-error-searchapi-api-key-not-configured = SearchApi API key not configured. Set [web_search] searchapi_api_key in config.toml (or ZEROCLAW_web_search__searchapi_api_key). Obtain one at https://www.searchapi.io
tool-web-search-tool-error-searchapi-api-key-decrypted-empty = SearchApi API key not configured (decrypted value is empty)
tool-web-search-tool-error-searchapi-config-read = Failed to read config file { $path } for SearchApi API key: { $error }
tool-web-search-tool-error-searchapi-config-parse = Failed to parse config file { $path } for SearchApi API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-searchapi-config-parse-line = , line={ $line }
tool-web-search-tool-error-searchapi-invalid-response = Invalid SearchApi API response
tool-web-search-tool-error-searchapi-api = SearchApi returned an error: { $message }
tool-web-search-tool-searchapi-no-title = No title
tool-web-search-tool-error-tinyfish-api-key-not-configured = TinyFish API key not configured. Set [web_search] tinyfish_api_key in config.toml (or ZEROCLAW_web_search__tinyfish_api_key). Obtain one at https://agent.tinyfish.ai/api-keys
tool-web-search-tool-error-tinyfish-api-key-decrypted-empty = TinyFish API key not configured (decrypted value is empty)
tool-web-search-tool-error-tinyfish-config-read = Failed to read config file { $path } for TinyFish API key: { $error }
tool-web-search-tool-error-tinyfish-config-parse = Failed to parse config file { $path } for TinyFish API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-tinyfish-config-parse-line = , line={ $line }
tool-web-search-tool-error-tinyfish-invalid-response = Invalid TinyFish API response
tool-web-search-tool-tinyfish-no-title = No title
tool-web-search-tool-error-perplexity-api-key-not-configured = Perplexity API key not configured. Set [web_search] perplexity_api_key in config.toml (or ZEROCLAW_web_search__perplexity_api_key). Obtain one at https://console.perplexity.ai
tool-web-search-tool-error-perplexity-api-key-decrypted-empty = Perplexity API key not configured (decrypted value is empty)
tool-web-search-tool-error-perplexity-config-read = Failed to read config file { $path } for Perplexity API key: { $error }
tool-web-search-tool-error-perplexity-config-parse = Failed to parse config file { $path } for Perplexity API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-perplexity-config-parse-line = , line={ $line }
tool-web-search-tool-error-perplexity-invalid-response = Invalid Perplexity API response
tool-web-search-tool-perplexity-no-title = No title
tool-web-search-tool-error-aimlapi-api-key-not-configured = AI/ML API key not configured. Set [web_search] aimlapi_api_key in config.toml (or ZEROCLAW_web_search__aimlapi_api_key). Obtain one at https://aimlapi.com/app/keys
tool-web-search-tool-error-aimlapi-api-key-decrypted-empty = AI/ML API key not configured (decrypted value is empty)
tool-web-search-tool-error-aimlapi-config-read = Failed to read config file { $path } for AI/ML API key: { $error }
tool-web-search-tool-error-aimlapi-config-parse = Failed to parse config file { $path } for AI/ML API key (error_code={ $error_code }{ $location }). Fix the TOML syntax; the parser message is withheld because it can quote the offending line.
tool-web-search-tool-error-aimlapi-config-parse-line = , line={ $line }
tool-web-search-tool-error-aimlapi-invalid-response = Invalid AI/ML API Toolbox response
tool-web-search-tool-error-aimlapi-api = AI/ML API web search returned an error: { $message }
tool-web-search-tool-aimlapi-no-title = No title
tool-web-search-tool-aimlapi-no-error-details = (no message)

tool-workspace = Manage multi-client workspaces. Subcommands: list, switch, create, info, export. Each workspace provides isolated memory, audit, secrets, and tool restrictions.

tool-weather = Get current weather conditions and forecast for any location worldwide. Supports city names (in any language or script), IATA airport codes (e.g. 'LAX'), GPS coordinates (e.g. '51.5,-0.1'), postal/zip codes, and domain-based geolocation. Returns temperature, feels-like, humidity, wind speed/direction, precipitation, visibility, pressure, UV index, and cloud cover. Optional 0-3 day forecast with hourly breakdown. Units default to metric (°C, km/h, mm) but can be set to imperial (°F, mph, inches) per request. No API key required.

tool-session-prompt-list = List persistent prompt attachments for the chat session currently running this agent.
tool-session-prompt-set = Create or replace one persistent prompt attachment for the current chat session.
tool-session-prompt-delete = Delete one persistent prompt attachment from the current chat session.
tool-session-prompt-param-id = Lowercase symbolic ID: [a-z][a-z0-9_.-]{"{"}0,63{"}"}.
tool-session-prompt-param-content = Prompt text, up to 2048 UTF-8 bytes.
tool-session-prompt-error-no-context = No active chat-session context. This tool is unavailable to auxiliary calls.
tool-session-prompt-error-no-backend = No active chat-session backend. This tool is unavailable to auxiliary calls.
tool-session-prompt-error-missing-id = Missing 'id' parameter.
tool-session-prompt-error-missing-content = Missing 'content' parameter.
tool-session-prompt-error-list = Failed to list session prompts: { $err }
tool-session-prompt-error-set = Failed to set session prompt: { $err }
tool-session-prompt-error-delete = Failed to delete session prompt: { $err }
tool-session-prompt-set-created = Session prompt '{ $id }' created; it applies on the next top-level turn.
tool-session-prompt-set-updated = Session prompt '{ $id }' updated; it applies on the next top-level turn.
tool-session-prompt-delete-success = Session prompt '{ $id }' deleted; the change applies on the next top-level turn.
tool-session-prompt-error-missing = Session prompt '{ $id }' does not exist.
tool-a2a-discover = List available remote A2A peer agents and their advertised capabilities. Call with no peer to list all configured peers, or a specific peer to fetch its Agent Card (name, description, skills). Use before a2a_send to find the right peer and agent for a task.
tool-a2a-discover-desc-peer = Peer name to fetch the Agent Card for. Omit to list all configured peers.
tool-a2a-discover-desc-filter-tags = Optional tags to filter peers by (e.g. ["production"]).
tool-a2a-send = Delegate a task to a remote A2A peer agent and wait for the result. Returns a Task with a task_id, state, and artifacts (the peer's reply, fenced as untrusted-external). If the state is non-terminal (working/input-required), poll with a2a_get_task or cancel with a2a_cancel. The message is sent as-is. This is an Act operation that requires approval by default (not in auto_approve) unless the operator explicitly opts in via risk_profiles.<name>.auto_approve.
tool-a2a-send-desc-peer = Configured peer name to send the task to.
tool-a2a-send-desc-agent = Target route identity on the peer: the agent alias ({"{"}alias{"}"} in /a2a/{"{"}alias{"}"}) or, when the card shares a URL across tenants, the tenant of the interface to reach.
tool-a2a-send-desc-message = The task prompt to send to the peer agent.
tool-a2a-send-desc-return-immediately = Default false (block for a terminal state). Set true to return immediately with a non-terminal (working/input-required) task for polling.
tool-a2a-send-desc-context-id = Optional context ID for multi-turn continuation (from a prior send's response).
tool-a2a-send-desc-task-id = Optional task ID for continuing an existing task (e.g. after INPUT_REQUIRED).
tool-a2a-send-return-immediately-argument = 'return_immediately' must be a boolean (true or false)
tool-llm-task-temperature-argument = 'temperature' must be a number
tool-a2a-get-task = Retrieve the current state and artifacts of an in-flight A2A task on a peer. Use to poll a task that a2a_send returned in a non-terminal state (working/input-required).
tool-a2a-get-task-desc-peer = Configured peer name hosting the task.
tool-a2a-get-task-desc-task-id = The task id returned by a2a_send.
tool-a2a-get-task-desc-agent = Optional agent alias or tenant that created the task (from a2a_send). Helps route the poll to the correct interface when discovery is re-run (the cached route is used first).
tool-a2a-cancel = Cancel an in-flight A2A task on a peer. Returns the updated Task (typically state=canceled, though the spec does not guarantee it).
tool-a2a-cancel-desc-peer = Configured peer name hosting the task.
tool-a2a-cancel-desc-task-id = The task id to cancel.
tool-a2a-cancel-desc-agent = Optional agent alias or tenant that created the task (from a2a_send). Helps route the cancel to the correct interface when discovery is re-run (the cached route is used first).

# Scoped HTTP credentials
tool-http-credential-store = Credential store unavailable
tool-http-credential-missing = Scoped HTTP credential unavailable
tool-http-credential-invalid = Invalid stored HTTP credential
tool-http-credential-origin = Scoped HTTP credential does not allow this HTTPS origin
tool-http-credential-argument = 'credential' must be a string
tool-http-body-argument = 'body' must be a string; serialize JSON payloads to a string first
tool-http-credential-host = A custom Host header is forbidden when using a scoped credential.
tool-http-credential-alias = Credential alias must contain 1 to 64 ASCII letters, numbers, underscores, or hyphens.
tool-http-credential-not-granted = HTTP Request is not authorized to use this credential
tool-http-request-authenticated-response-truncated = [Truncated authenticated response omitted]
tool-http-credential-exclusive = Choose credential or auth_secret, not both

# Task-owned SSH transport lifecycle
tool-ssh-task-start-failed = Cannot start the task SSH owner
tool-ssh-task-stderr-pipe = Task SSH owner has no diagnostic pipe
tool-ssh-task-readiness-pipe = Task SSH owner has no readiness pipe
tool-ssh-task-readiness-timeout = Task SSH owner readiness timed out
tool-ssh-task-readiness-invalid = Invalid task SSH readiness
tool-ssh-task-readiness-failed = Task SSH owner exited without readiness
tool-ssh-task-state-directory = Task SSH owner omitted state directory
tool-native-ssh-arguments = Use a configured SSH destination and an explicit noninteractive command.
tool-native-ssh-denied = Task SSH could not authorize or open the requested transport.
tool-native-ssh-capacity = Task SSH is at capacity (64 active or pending commands). Wait for a command to finish before retrying; this command was not started.
tool-native-ssh-cleanup = Task SSH cleanup failed. Verify that the task's SSH processes have stopped before continuing.
tool-ssh-task-unsupported = The task SSH broker requires Linux.
tool-native-ssh-connection = The managed SSH connection could not be established.
tool-native-ssh-exit-255 = SSH returned status 255; this may be a remote command status or a transport failure. Verify the remote result before retrying.
tool-native-ssh-latched = This SSH transport already failed in this task and will not reconnect.
tool-native-ssh-host-key = SSH host-key verification failed. Check the operator-managed known-hosts configuration.
tool-native-ssh-authentication = SSH authentication failed. Check the configured service agent and identity.

tool-send-via-param-attachments = Workspace file paths to attach to an immediate send. Only accepted together with body and target; refused for routing instructions. Paths follow the same read policy as file_read. The target channel must support attachments and the recipient's peer group must enable them. At most { $max_attachments } files, { $max_attachment_bytes } bytes per file, { $max_total_attachment_bytes } bytes in total; any refused file means nothing is sent.
tool-send-via-error-attachments-not-array = `attachments` must be an array of file path strings
tool-send-via-error-attachments-need-immediate-send = `attachments` need an immediate send: pass `body` and `target` with them; a routing instruction cannot carry files
tool-send-via-error-channel-no-attachments = Channel '{ $channel }' cannot deliver file attachments; send without `attachments` or pick a channel that supports them
tool-send-via-error-attachments-disabled = Attachments are not enabled for peer group '{ $peer_group }'; the operator must set `attachments_enabled = true` on it
tool-send-via-error-too-many-attachments = Too many attachments: { $count } (limit: { $limit } per call)
tool-send-via-error-attachments-total-too-large = Attachments exceed the combined limit of { $limit } bytes per call (reached at '{ $path }')
tool-send-via-error-attachments-load-failed = Attachments could not be loaded ({ $err }); nothing was sent
tool-outbound-attachment-error-empty-path = attachment path is empty
tool-outbound-attachment-error-nul-byte = attachment '{ $path }' is not allowed: the path contains a NUL byte
tool-outbound-attachment-error-parent-dir = attachment '{ $path }' is not allowed: '..' path components are refused
tool-outbound-attachment-error-policy = attachment '{ $path }' is not allowed by security policy
tool-outbound-attachment-error-resolve = attachment '{ $path }' cannot be resolved: { $err }
tool-outbound-attachment-error-outside-readable = attachment '{ $path }' is outside the readable workspace
tool-outbound-attachment-error-runtime-config = attachment '{ $path }' is a runtime configuration file and cannot be sent
tool-outbound-attachment-error-pattern-not-allowed = attachment '{ $path }' is not allowed by the file_read allowed patterns
tool-outbound-attachment-error-inspect = attachment '{ $path }' cannot be inspected: { $err }
tool-outbound-attachment-error-not-regular = attachment '{ $path }' is not a regular file
tool-outbound-attachment-error-too-large = attachment '{ $path }' is too large: { $len } bytes (limit: { $limit } bytes per file)
tool-outbound-attachment-error-no-file-name = attachment '{ $path }' has no file name
tool-outbound-attachment-error-open = attachment '{ $path }' cannot be opened: { $err }
tool-outbound-attachment-error-symlink = attachment '{ $path }' was refused: a symlink appeared on its path while it was opened
tool-outbound-attachment-error-read = attachment '{ $path }' cannot be read: { $err }
# send_via: external-peer routes
tool-send-via-error-no-routed-peer = Peer group '{ $group }' has no routed external peer on '{ $channel }'. This channel identifies external peers by user, not by a place to post, so delivery needs an explicit route: add [peer_groups.{ $group }.routes."<peer>"] with destination = "<where to post>"
tool-send-via-error-routes-unsupported = Peer group '{ $group }' sets routes, but '{ $channel }' does not support peer routes; remove [peer_groups.{ $group }.routes] or use a channel that supports them
tool-send-via-error-several-routed-peers = Peer group '{ $group }' has several routed external peers on '{ $channel }' ({ $peers }), so send_via cannot choose one; use send_message_to_peer to address one peer
tool-send-via-error-route-conflict = External peer '{ $peer }' is routed differently on '{ $channel }' by peer groups { $groups }; make those routes agree or keep the route in one group

tool-send-via-error-no-active-reply = No active channel reply to redirect. To start or resume a conversation, call send_via with both `target` and a non-empty `body`.

tool-send-via-description-background =
    Send a message immediately to a configured channel peer. Both `target` and a non-empty `body` are required: this task has no active channel reply to redirect. Sending starts or resumes the recipient's conversation; no inbound message is required. The target must be a channel alias or a peer group the active agent belongs to. `modality` defaults to the peer group's output modality. To attach workspace files, pass `attachments` with the send.

tool-send-via-description-routing =
    Control where and how this turn's reply is delivered, or send an extra message to another channel.

    WHEN TO USE: call this tool at the start of your response whenever the user requests a specific reply format or destination — e.g. "reply by text", "send as voice", "text only", "send to my email", "redirect to Discord". Do not wait for the user to name the tool; infer intent from natural language just as you would use a weather tool when asked for the weather.

    Without `body` (routing instruction — affects this turn's main reply):
    - `send_via(modality: "text")` — reply by text even on a voice-only peer
    - `send_via(modality: "voice")` — reply by voice even on a text-only peer
    - `send_via(target: "discord.main")` — redirect reply to another channel
    - `send_via(target: "discord.main", modality: "voice")` — redirect + force modality
    At least one of `target` or `modality` is required when `body` is absent.
    Modality applies to this turn's final reply. Progress already streamed earlier in the turn (e.g. Telegram multi_message narration) keeps its streamed modality and is not retracted.

    With `body` (immediate fanout — main reply still goes to originating channel):
    - `send_via(target: "email.default", body: "...")` — send separate content elsewhere
    - `send_via(target: "email.default", body: "...", attachments: ["out/report.pdf"])` — also attach workspace files
    `target` is required when `body` is present. `attachments` is accepted only here.

    `target` must be a channel alias (e.g. `telegram.default`) or a peer group name the active agent belongs to. `modality` defaults to the peer group's output_modality.

tool-send-via-param-target =
    Channel alias (e.g. telegram.default) or peer group name. Required when body is present. Optional otherwise (omit = same channel).

tool-send-via-param-modality =
    Delivery modality. Omit to inherit from the peer group's output_modality.

tool-send-via-param-body =
    Message content for an immediate fanout send. Omit to set a routing instruction for the current reply instead.

tool-send-via-param-background-target =
    Required destination: a configured channel alias or authorized peer group.

tool-send-via-param-background-body =
    Required non-empty message content to send immediately.

tool-http-credential-param-description = Operator-managed credential alias bound to this HTTPS origin. Supports Bearer tokens, X-API-Key, Authorization: Token, and HTTP Basic. Pass only the alias.

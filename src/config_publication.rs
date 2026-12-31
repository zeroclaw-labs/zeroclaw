//! Commit the edits made by `zeroclaw config` that the running daemon has to
//! know about through that daemon: authorization edits, and live settings.
//!
//! The daemon compiles the policy it enforces from the `[users]`,
//! `[permission_profiles]`, `[oidc]`, and `[security.password_auth]` sections and
//! `security.trust_daemon_uid` (`zeroclaw_runtime::rpc::auth::auth_inputs`).
//! An edit that only rewrites config.toml leaves a running daemon enforcing
//! the previous policy while the CLI reports success.
//!
//! A daemon for this configuration is running when the heartbeat beside
//! config.toml is recent and names a process that is alive. When no
//! heartbeat shows one, the CLI probes the configuration's ownership lock
//! once, which every daemon takes before it loads its configuration: while
//! another process holds it, the edit is saved and reported as pending,
//! since that process may be a daemon that is still starting. While no
//! daemon runs and the lock shows none, every edit keeps the direct save and
//! today's output, and no endpoint is contacted, whatever `ZEROCLAW_SOCKET`
//! names.
//!
//! While one runs, an edit that writes the authorization inputs, or changes
//! them, goes to the daemon (`config/set` or `config/set-many`), which
//! validates, saves, swaps and publishes it as one step. A write that
//! re-asserts the value already in the file goes to the daemon too: the file
//! is not what the daemon enforces. When the daemon cannot be reached, is not
//! the process the heartbeat names, runs another release or refuses this
//! caller at the handshake, binding no principal, or when a check of which
//! process serves its named pipe could not be completed, the CLI saves the
//! edit locally and reports it as pending until the daemon reloads. A
//! refusal at the handshake is how a daemon enforcing a deny-all policy
//! answers, and how one answers a caller its roster does not map, so the
//! local save is what lets an operator repair a lockout. When the daemon
//! binds a principal and then refuses it the edit, rejects the edit, or is
//! asked and never answers, the command fails and saves nothing: saving
//! locally would hand the file an edit the daemon refused, install a policy
//! it rejected, or race an edit it may already have applied.
//!
//! A write the daemon's config methods do not take, and `config init`, which
//! has no daemon path for an authorization entry, are saved locally and
//! reported as pending the same way. Every local save reported as pending is
//! compile-checked before it is made. An edit that turns a policy that
//! compiles into one that does not is refused and nothing is saved: the
//! daemon could never take it, and would install a deny-all policy in its
//! place at its next reload. An edit to a policy that already does not
//! compile is saved, so a lockout can be repaired one field at a time. While
//! `ZEROCLAW_*` overrides set authorization inputs, the policy config.toml
//! holds once saved, which keeps the values those overrides replaced, is
//! checked the same way as the one the command sees: a daemon started
//! without the overrides compiles the file's. The persisted check runs on
//! the writer's actual masked and merged document, including non-dirty file
//! edits made while the command waited for the daemon.
//!
//! `config set` hands a live setting ([`is_live_setting`]) to the daemon the
//! same way, so the daemon has the new value at once. When it takes effect is
//! up to the component that reads it. A refusal leaves the file alone.
//! A confirmed daemon reply is required before reporting success.

use std::cell::OnceCell;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;
use zeroclaw_config::live::is_live_limit as is_live_setting;
use zeroclaw_runtime::daemon::{STATUS_FLUSH_SECONDS, state_file_path};
use zeroclaw_runtime::live_config_authority::{ConfigOwnershipError, ConfigOwnershipGuard};
use zeroclaw_runtime::rpc::auth::{auth_inputs, validate_accepted_auth_config};
use zeroclaw_runtime::rpc::types::{ConfigSetManyParams, ConfigSetParams, ConfigSetResult};

use crate::config::Config;
use crate::daemon_rpc::CLI_VERSION;
use crate::daemon_rpc::{self, DaemonCallError};

/// How long to keep asking a running daemon whose endpoint does not accept
/// connections.
const RECONNECT_WINDOW: Duration = Duration::from_secs(3);
const RECONNECT_INTERVAL: Duration = Duration::from_millis(250);

/// Whether the dotted property `path` writes one of the [`auth_inputs`]: the
/// `oidc`, `users`, `permission_profiles`, or `security.password_auth` section,
/// anything under those sections, or
/// `security.trust_daemon_uid`.
///
/// A surface that edits configuration outside the daemon uses this where
/// comparing [`auth_inputs`] before and after the edit is not enough: a write
/// that re-asserts the value already in the file changes nothing there, yet
/// the running daemon may still enforce another one.
fn is_auth_input_path(path: &str) -> bool {
    let section = path.split_once('.').map_or(path, |(section, _)| section);
    matches!(section, "oidc" | "users" | "permission_profiles")
        || path == "security.trust_daemon_uid"
        || path == "security.password_auth"
        || path.starts_with("security.password_auth.")
}

/// What an edit the running daemon is asked to commit changes. Both kinds go
/// through the same checks and the same call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditKind {
    /// The authorization inputs.
    Authorization,
    /// A live setting: [`is_live_setting`].
    LiveSetting,
}

/// The authorization inputs as they stood before a command staged its edit,
/// and the configuration they came from, which tells whether the policy they
/// made compiled.
pub(crate) struct AuthSnapshot {
    inputs: Value,
    config: Box<Config>,
    /// Whether `config`'s policy compiled. Compiling it builds a provider,
    /// and an HTTP client, for every OIDC entry, so it is judged only when an
    /// edit needs the answer, and at most once.
    compiled: OnceCell<bool>,
}

impl AuthSnapshot {
    pub(crate) fn capture(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            inputs: auth_inputs(config)?,
            config: Box::new(config.clone()),
            compiled: OnceCell::new(),
        })
    }

    /// Whether the policy of the configuration this snapshot was captured
    /// from compiled.
    fn compiles(&self) -> bool {
        *self
            .compiled
            .get_or_init(|| validate_accepted_auth_config(&self.config).is_ok())
    }

    /// Whether `staged` compiles to a different authorization policy than the
    /// configuration this snapshot was captured from.
    pub(crate) fn changed_by(&self, staged: &Config) -> anyhow::Result<bool> {
        Ok(auth_inputs(staged)? != self.inputs)
    }

    /// Refuse `staged` when it turns a policy that compiled into one that does
    /// not. A policy that did not compile before the edit may still not
    /// compile after it: a daemon enforcing deny-all in its place can then be
    /// repaired one field at a time.
    ///
    /// This protects the effective policy, which a daemon sharing the CLI's
    /// environment would see. The persisted policy is checked separately
    /// against the writer's actual documents at the local save boundary.
    fn refuse_breaking(&self, staged: &Config, suggest_patch: bool) -> anyhow::Result<()> {
        let refuse = |error: anyhow::Error| CommitFailure::PolicyWouldNotCompile {
            error: error.to_string(),
            suggest_patch,
        };
        if self.compiles() {
            validate_accepted_auth_config(staged).map_err(refuse)?;
        }
        Ok(())
    }
}

/// Compile what the file stores, using the load-time migration/parser but
/// without reapplying this CLI process's environment. Non-auth salvage keeps
/// the same semantics as normal loading; malformed auth sections must not
/// masquerade as a valid policy made from their substituted defaults.
fn validate_persisted_auth(document: Option<&str>, install_root: &Path) -> anyhow::Result<()> {
    let mut config = if let Some(document) = document {
        let loaded = zeroclaw_config::migration::migrate_to_current_salvaged(document);
        if loaded.dropped_security.iter().any(|section| {
            is_auth_input_path(section)
                || section == "security"
                || section == zeroclaw_config::migration::WHOLE_CONFIG_SENTINEL
        }) {
            // Reuse the strict parser's original error instead of treating a
            // dropped authorization section as a compiling empty roster.
            zeroclaw_config::migration::migrate_to_current(document)?
        } else {
            loaded.config
        }
    } else {
        // Creating a missing file starts from the valid default policy;
        // absence is not an already-invalid policy eligible for repair.
        Config::default()
    };
    // The writer has already encrypted the roster. Hydrate just those
    // credentials so an auth edit does not resolve unrelated secrets.
    let store = zeroclaw_config::secrets::SecretStore::new(install_root, config.secrets.encrypt);
    for user in config.users.values_mut() {
        user.decrypt_secrets(&store)?;
    }
    validate_accepted_auth_config(&config)
}

fn refuse_breaking_persisted(
    install_root: &Path,
    before: Option<&str>,
    candidate: &str,
    suggest_patch: bool,
) -> anyhow::Result<()> {
    // Preserve the lockout-repair path, judged from the saved baseline,
    // which may differ from the CLI's env-overridden configuration.
    if validate_persisted_auth(before, install_root).is_err() {
        return Ok(());
    }
    validate_persisted_auth(Some(candidate), install_root).map_err(|error| {
        CommitFailure::PolicyWouldNotCompile {
            error: error.to_string(),
            suggest_patch,
        }
        .into()
    })
}

/// Why an edit was saved without the running daemon having taken it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PendingReason {
    /// The daemon refused this caller at the handshake, binding no principal
    /// to it: a caller its roster does not map, or any caller while it
    /// enforces a deny-all policy.
    Refused,
    /// The daemon runs another release than this CLI.
    VersionMismatch,
    /// The daemon answered, but the handshake failed.
    Handshake,
    /// The endpoint of the running daemon could not be reached.
    Unreachable,
    /// The process serving the endpoint is not the daemon this
    /// configuration's heartbeat names, so it was sent nothing.
    OtherDaemon,
    /// A check of which process serves the daemon's named pipe could not be
    /// completed, so the edit was not sent.
    #[cfg(windows)]
    UnverifiedEndpoint,
    /// No heartbeat confirms a daemon, but another process holds this
    /// configuration's ownership lock, which a daemon takes before it loads
    /// its configuration: it may be a daemon that is still starting. Without
    /// a heartbeat there is no pid to check an endpoint against, so the edit
    /// was not sent.
    OwnerUnconfirmed,
    /// The command has no daemon path for this write and wrote config.toml
    /// itself.
    OfflineCommand,
    /// The daemon's config methods do not take this write (clearing or
    /// masking a secret, creating a keyed list row, an oversized batch), so
    /// the CLI wrote config.toml itself.
    NotReplayable,
}

impl PendingReason {
    /// Stable name for machine-readable output.
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::VersionMismatch => "version_mismatch",
            Self::Handshake => "handshake",
            Self::Unreachable => "unreachable",
            Self::OtherDaemon => "other_daemon",
            #[cfg(windows)]
            Self::UnverifiedEndpoint => "unverified_endpoint",
            Self::OwnerUnconfirmed => "owner_unconfirmed",
            Self::OfflineCommand => "offline_command",
            Self::NotReplayable => "not_replayable",
        }
    }
}

/// What became of an edit the running daemon has to know about.
#[derive(Debug)]
pub(crate) enum Publication {
    /// The edit neither writes nor changes the authorization inputs, nor is it
    /// a `config set` of a live setting; the daemon was not contacted.
    NotAuthorizationEdit,
    /// No daemon for this configuration is running, and none was contacted.
    /// Save locally; output unchanged.
    NoDaemon,
    /// The daemon validated, saved, swapped and published the edit. The
    /// caller must NOT save locally.
    Applied(EditKind, Option<String>),
    /// A daemon runs, or may be starting, but did not take the edit: it could
    /// not be asked, is not this configuration's, refused the caller at the
    /// handshake, or was never asked because the write has no daemon path, no
    /// heartbeat confirms it, or a check of which process serves its named
    /// pipe could not be completed. Save locally and report pending reload.
    ///
    /// `detail` is the evidence behind `reason`: the daemon's refusal or
    /// error, the handshake failure, the identity mismatch, the connect error
    /// or the check that could not be completed. For `VersionMismatch` it is
    /// the daemon's version; for `OwnerUnconfirmed`, the ownership lock
    /// another process holds; for `OfflineCommand` and `NotReplayable` it is
    /// empty.
    Pending {
        kind: EditKind,
        reason: PendingReason,
        detail: String,
    },
}

impl Publication {
    /// Save only an edit the daemon did not apply. Pending saves validate
    /// the exact original and candidate documents materialized by the config
    /// writer, before its first atomic-write effect. Other local writes keep
    /// their existing behavior.
    pub(crate) async fn save_local(
        &self,
        config: &mut Config,
        suggest_patch: bool,
        annotations: &[(String, String)],
    ) -> anyhow::Result<()> {
        match self {
            Self::Applied(..) => Ok(()),
            Self::Pending { .. } => {
                let install_root = config.install_root_dir();
                Box::pin(
                    config.save_dirty_with_validation(annotations, |before, candidate| {
                        refuse_breaking_persisted(&install_root, before, candidate, suggest_patch)
                    }),
                )
                .await
            }
            Self::NotAuthorizationEdit | Self::NoDaemon => {
                Box::pin(config.save_dirty_with_comments(annotations)).await
            }
        }
    }

    /// `Some(json!({"applied": true}))`, `Some(json!({"applied": false,
    /// "pending_reload": true, "reason": code}))`, or `None` when the daemon
    /// has nothing to apply.
    pub(crate) fn envelope_field(&self) -> Option<Value> {
        match self {
            Self::NotAuthorizationEdit | Self::NoDaemon => None,
            Self::Applied(..) => Some(serde_json::json!({ "applied": true })),
            Self::Pending { reason, .. } => Some(serde_json::json!({
                "applied": false,
                "pending_reload": true,
                "reason": reason.code(),
            })),
        }
    }

    /// Print the human notice to stderr (nothing for `NotAuthorizationEdit`
    /// or `NoDaemon`). With `json` output the envelope's `daemon` member
    /// carries the outcome instead, so stderr stays clean for the machine
    /// reading it.
    pub(crate) fn report(&self, json: bool) {
        if json {
            return;
        }
        if let Some(notice) = self.notice() {
            eprintln!("{notice}");
        }
    }

    fn notice(&self) -> Option<String> {
        match self {
            Self::NotAuthorizationEdit | Self::NoDaemon => None,
            Self::Applied(EditKind::Authorization, _) => Some(crate::t(
                "cli-config-auth-applied",
                "Authorization change applied to the running daemon.",
            )),
            Self::Applied(EditKind::LiveSetting, _) => Some(crate::t(
                "cli-config-live-applied",
                "The running daemon now has this value.",
            )),
            Self::Pending {
                kind,
                reason,
                detail,
            } => {
                let reason = match reason {
                    PendingReason::Refused => crate::ta(
                        "cli-config-auth-reason-refused",
                        &[("detail", detail)],
                        "the daemon refused this caller",
                    ),
                    PendingReason::VersionMismatch => crate::ta(
                        "cli-config-auth-reason-version",
                        &[("daemon", detail), ("cli", CLI_VERSION)],
                        "the running daemon is another version; restart the daemon",
                    ),
                    PendingReason::Handshake => crate::ta(
                        "cli-config-auth-reason-handshake",
                        &[("detail", detail)],
                        "the daemon handshake failed",
                    ),
                    PendingReason::Unreachable => crate::ta(
                        "cli-config-auth-reason-unreachable",
                        &[("detail", detail)],
                        "a daemon may be running, but its endpoint could not be reached",
                    ),
                    PendingReason::OtherDaemon => crate::ta(
                        "cli-config-auth-reason-other-daemon",
                        &[("detail", detail)],
                        "the daemon answering at the socket is not the one for this configuration",
                    ),
                    #[cfg(windows)]
                    PendingReason::UnverifiedEndpoint => crate::ta(
                        "cli-config-auth-reason-unverified",
                        &[("detail", detail)],
                        "the CLI could not verify which process serves the daemon's named pipe ({$detail}), so it did not send the edit",
                    ),
                    PendingReason::OwnerUnconfirmed => crate::ta(
                        "cli-config-auth-reason-owner-unconfirmed",
                        &[("detail", detail)],
                        "another ZeroClaw process holds this configuration ({$detail}) but no daemon heartbeat confirms it; a daemon that is still starting may not see this edit until its next reload",
                    ),
                    PendingReason::OfflineCommand => crate::t(
                        "cli-config-auth-reason-offline",
                        "this command writes config.toml directly",
                    ),
                    PendingReason::NotReplayable => crate::t(
                        "cli-config-auth-reason-not-replayable",
                        "this write is one the daemon's config methods do not take, so the CLI wrote config.toml itself",
                    ),
                };
                Some(match kind {
                    EditKind::Authorization => crate::ta(
                        "cli-config-auth-pending",
                        &[("reason", &reason)],
                        "Saved to config.toml, but the running daemon still enforces the previous authorization policy.",
                    ),
                    EditKind::LiveSetting => crate::ta(
                        "cli-config-live-pending",
                        &[("reason", &reason)],
                        "Saved to config.toml. The running daemon has not confirmed the change.",
                    ),
                })
            }
        }
    }
}

/// An edit that failed in a way local saving must not paper over: the caller
/// exits non-zero and saves nothing.
#[derive(Debug)]
pub(crate) enum CommitFailure {
    /// The daemon examined the edit and refused it; nothing was saved.
    /// `code` is the JSON-RPC error code of the verdict (`INVALID_PARAMS` for
    /// an invalid edit). `suggest_patch` is set for a single-field edit, which
    /// may have failed only because it needs another field set with it.
    Rejected {
        message: String,
        code: i64,
        suggest_patch: bool,
    },
    /// The daemon bound this caller to a principal at the handshake, then
    /// refused that principal the edit (AUTH_REQUIRED or FORBIDDEN); nothing
    /// was saved. A local save would put an edit the daemon refused this
    /// caller into the file its next reload installs. `message` is the
    /// daemon's reason.
    Forbidden { message: String },
    /// A daemon runs but the edit is to be saved locally, whether the daemon
    /// did not take it or was never offered it, and saving it would turn a
    /// policy that compiles into one that does not, which the daemon would
    /// replace with deny-all at its next reload; nothing was saved.
    /// `suggest_patch` as for `Rejected`.
    PolicyWouldNotCompile { error: String, suggest_patch: bool },
    /// The daemon did not confirm a definitive outcome. The edit may
    /// have been saved. `path` is a property to check.
    Unknown { path: String },
    /// A `config patch` batch the running daemon would have committed
    /// carries a `test` op on `path`. The op was checked against the CLI's
    /// copy of config.toml, while the batch's writes would land on the
    /// daemon's live configuration, so the daemon was not contacted and
    /// nothing was saved.
    UncheckableTest { path: String },
}

impl fmt::Display for CommitFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (text, suggest_patch) = match self {
            Self::Rejected {
                message,
                suggest_patch,
                ..
            } => (
                crate::ta(
                    "cli-config-auth-rejected",
                    &[("reason", message)],
                    "The running daemon rejected this edit; nothing was saved.",
                ),
                *suggest_patch,
            ),
            // A principal the daemon refused an edit is not helped by
            // setting fields together, so there is no patch hint.
            Self::Forbidden { message } => {
                return f.write_str(&crate::ta(
                    "cli-config-auth-forbidden",
                    &[("reason", message)],
                    "The running daemon identified you and refused this edit; nothing was saved: {$reason}",
                ));
            }
            Self::PolicyWouldNotCompile {
                error,
                suggest_patch,
            } => (
                crate::ta(
                    "cli-config-auth-policy-invalid",
                    &[("error", error)],
                    "Nothing was saved: the authorization policy this edit leaves would not compile, so the running daemon's next reload would refuse every principal.",
                ),
                *suggest_patch,
            ),
            Self::Unknown { path } => {
                return f.write_str(&crate::ta(
                    "cli-config-auth-unknown",
                    &[("path", path)],
                    "The running daemon did not confirm the edit. Check the saved value before retrying.",
                ));
            }
            Self::UncheckableTest { path } => {
                return f.write_str(&crate::ta(
                    "cli-config-auth-patch-test-op",
                    &[("path", path)],
                    "A `test` op on `{$path}` cannot be checked against the running daemon's live configuration, so the patch was not applied; remove the `test` op, or check the value with `zeroclaw config get` first",
                ));
            }
        };
        f.write_str(&text)?;
        if suggest_patch {
            write!(
                f,
                "\n{}",
                crate::t(
                    "cli-config-auth-rejected-hint",
                    "Use `zeroclaw config patch` to set fields that are only valid together.",
                )
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for CommitFailure {}

/// Commit one staged `config set` edit through the daemon when it writes or
/// changes the authorization inputs, or is a live setting. `staged` is the
/// CLI's config with the edit already applied in memory; `value` is the raw
/// string the CLI staged.
/// `holds_config_ownership` is set when the command itself holds the
/// configuration's ownership lock, as an offline agent mutation does.
pub(crate) async fn commit_set(
    before: &AuthSnapshot,
    staged: &Config,
    path: &str,
    value: &str,
    comment: Option<&str>,
    holds_config_ownership: bool,
) -> anyhow::Result<Publication> {
    let kind = if before.changed_by(staged)? || is_auth_input_path(path) {
        EditKind::Authorization
    } else if is_live_setting(staged, path) {
        EditKind::LiveSetting
    } else {
        return Ok(Publication::NotAuthorizationEdit);
    };
    let params = serde_json::to_value(ConfigSetParams {
        prop: path.to_owned(),
        value: Value::String(value.to_owned()),
        // A daemon that applies the edit writes the comment too, under the
        // config write lock it saved under, so the CLI does not touch
        // config.toml after it. The CLI writes the comment itself only when
        // it saves the edit itself.
        comment: comment
            .filter(|comment| !comment.is_empty())
            .map(str::to_owned),
    })?;
    commit(
        kind,
        before,
        staged,
        "config/set",
        params,
        path,
        kind == EditKind::Authorization,
        holds_config_ownership,
        None,
    )
    .await
}

/// Same for a `config patch` batch, through `config/set-many` with
/// `{"sets":[{"prop","value"}...]}` (values are JSON strings). `tested` are
/// the properties the patch's `test` ops checked on `staged`: a running
/// daemon that would take the batch applies its writes to its live
/// configuration instead, so any `test` op then fails the batch with
/// `CommitFailure::UncheckableTest` before the daemon is contacted.
pub(crate) async fn commit_set_many(
    before: &AuthSnapshot,
    staged: &Config,
    sets: &[(String, String)],
    tested: &[String],
    holds_config_ownership: bool,
) -> anyhow::Result<Publication> {
    if !(before.changed_by(staged)? || sets.iter().any(|(prop, _)| is_auth_input_path(prop))) {
        return Ok(Publication::NotAuthorizationEdit);
    }
    let params = serde_json::to_value(ConfigSetManyParams {
        sets: sets
            .iter()
            .map(|(prop, value)| ConfigSetParams {
                prop: prop.clone(),
                value: Value::String(value.clone()),
                comment: None,
            })
            .collect(),
    })?;
    // Every write in the batch lands on the daemon's live configuration, so
    // a `test` op on any property, not only an authorization input, would
    // have been checked against a different copy than the one it guards.
    let uncheckable_test = tested.first().map(String::as_str);
    commit(
        EditKind::Authorization,
        before,
        staged,
        "config/set-many",
        params,
        batch_check_path(sets),
        false,
        holds_config_ownership,
        uncheckable_test,
    )
    .await
}

/// The property a notice that a batch's outcome is unknown points at. The
/// daemon applies a batch as one unit, so any of its properties shows the
/// outcome: the first authorization input it writes, else its first property.
fn batch_check_path(sets: &[(String, String)]) -> &str {
    sets.iter()
        .map(|(prop, _)| prop.as_str())
        .find(|prop| is_auth_input_path(prop))
        .or_else(|| sets.first().map(|(prop, _)| prop.as_str()))
        .unwrap_or_default()
}

/// Classify a write the CLI saves itself (`config init`, or a `config set` or
/// `config patch` the daemon's config methods do not take) before it is
/// saved. `staged` is the config with the write applied in memory, `touched`
/// the properties it wrote.
///
/// `NotAuthorizationEdit` when the write neither changes the authorization
/// inputs nor writes one of them; `NoDaemon` when no daemon for this
/// configuration is running and its ownership lock shows none either;
/// `Pending { reason: OwnerUnconfirmed }` when no heartbeat confirms a daemon
/// but another process holds that lock; else `Pending { reason }`. While a
/// daemon runs or may be starting, a write that turns a policy that compiles
/// into one that does not fails with `CommitFailure::PolicyWouldNotCompile`,
/// and the caller saves nothing. `holds_config_ownership` as for
/// `commit_set`.
pub(crate) fn classify_local_save(
    before: &AuthSnapshot,
    staged: &Config,
    touched: &[String],
    reason: PendingReason,
    suggest_patch: bool,
    holds_config_ownership: bool,
) -> anyhow::Result<Publication> {
    if !(before.changed_by(staged)? || touched.iter().any(|path| is_auth_input_path(path))) {
        return Ok(Publication::NotAuthorizationEdit);
    }
    let (reason, detail) = match daemon_presence(staged, holds_config_ownership) {
        DaemonPresence::Running(_) => (reason, String::new()),
        DaemonPresence::OwnerUnconfirmed { lock } => {
            (PendingReason::OwnerUnconfirmed, lock.display().to_string())
        }
        DaemonPresence::Absent => return Ok(Publication::NoDaemon),
    };
    before.refuse_breaking(staged, suggest_patch)?;
    Ok(Publication::Pending {
        kind: EditKind::Authorization,
        reason,
        detail,
    })
}

/// What the CLI can tell, without contacting anything, about the daemon
/// serving a configuration.
#[derive(Debug)]
enum DaemonPresence {
    /// The heartbeat is recent and names this live process.
    Running(u32),
    /// No heartbeat confirms a daemon, and the ownership lock shows none: it
    /// was free, this command holds it, or it cannot be taken at all.
    Absent,
    /// No heartbeat confirms a daemon, but another process holds the
    /// ownership lock at `lock`.
    OwnerUnconfirmed { lock: PathBuf },
}

/// Look for the daemon serving `config`: the heartbeat first, and only when
/// it shows none, the configuration's ownership lock. A command looks once,
/// so the lock is probed at most once per command.
///
/// Every daemon takes the ownership lock before it loads its configuration
/// and holds it for as long as it runs, so a lock another process holds while
/// no heartbeat shows a daemon may be a daemon that is still starting.
///
/// `holds_config_ownership` is set when this command already holds the lock
/// itself. No daemon can run meanwhile, and a second acquire in this process
/// would conflict with the command's own guard, so the lock is not probed.
fn daemon_presence(config: &Config, holds_config_ownership: bool) -> DaemonPresence {
    if let Some(pid) = running_daemon(config) {
        return DaemonPresence::Running(pid);
    }
    if holds_config_ownership {
        return DaemonPresence::Absent;
    }
    // The probe holds the lock only for the instant of the check. Its side
    // effects, the same ones an offline alias mutation has, are accepted: a
    // daemon launched in that instant fails to start, and a missing lock file,
    // or directory above it, is created.
    match ConfigOwnershipGuard::acquire(&config.data_dir) {
        Ok(guard) => {
            drop(guard);
            DaemonPresence::Absent
        }
        Err(ConfigOwnershipError::AlreadyOwned { path }) => {
            DaemonPresence::OwnerUnconfirmed { lock: path }
        }
        // A daemon takes the same lock before it loads its configuration, so
        // one that cannot be taken here could not be taken by a daemon either.
        Err(ConfigOwnershipError::Unavailable(_)) => DaemonPresence::Absent,
    }
}

/// How many of the heartbeat writer's intervals may pass without a new stamp
/// before the daemon that wrote the last one counts as gone.
const HEARTBEAT_MISSED_WRITES: u64 = 3;

/// How long a reader waits before it reads the heartbeat again when the file
/// is there but did not parse.
const HEARTBEAT_REREAD_DELAY: Duration = Duration::from_millis(20);

/// What the daemon heartbeat at [`state_file_path`] last recorded. The daemon
/// rewrites the file on a fixed interval while it runs and leaves the last
/// one behind when it stops, so a record alone does not show that a daemon
/// runs: [`RecordedDaemon::is_recent`] says whether it still may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecordedDaemon {
    /// The daemon's process id, when the file records one.
    pid: Option<u32>,
    /// When the daemon wrote the file.
    written_at: chrono::DateTime<Utc>,
}

impl RecordedDaemon {
    /// Whether the heartbeat is recent as of `now`: written within three of
    /// the writer's intervals, so the daemon that wrote it has not missed
    /// three writes in a row. A stamp ahead of `now` by as much counts as
    /// recent too: the daemon and its readers share a clock, so a stamp in
    /// the future only means the clock was stepped.
    fn is_recent(&self, now: chrono::DateTime<Utc>) -> bool {
        let stale_after = Duration::from_secs(STATUS_FLUSH_SECONDS * HEARTBEAT_MISSED_WRITES);
        now.signed_duration_since(self.written_at)
            .abs()
            .to_std()
            .is_ok_and(|age| age <= stale_after)
    }
}

/// The heartbeat the daemon serving `config`'s directory last wrote, or
/// `None` when there is none or it does not parse.
///
/// The writer truncates the file before it writes the new stamp, so a read
/// can land between the two and find it empty or partial. A file that is
/// there but does not parse is read once more before it counts as
/// unreadable. On such a torn read this blocks the calling thread for a
/// short re-read delay, so a caller on an async runtime worker should call it
/// through `tokio::task::spawn_blocking`.
fn recorded_daemon(config: &Config) -> Option<RecordedDaemon> {
    let path = state_file_path(config);
    let raw = std::fs::read(&path).ok()?;
    parse_recorded_daemon(&raw).or_else(|| {
        std::thread::sleep(HEARTBEAT_REREAD_DELAY);
        parse_recorded_daemon(&std::fs::read(&path).ok()?)
    })
}

/// The pid and stamp in one heartbeat file's contents, as the writer records
/// them: `pid` from the health snapshot and `written_at` in RFC 3339.
fn parse_recorded_daemon(raw: &[u8]) -> Option<RecordedDaemon> {
    let state: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let written_at =
        chrono::DateTime::parse_from_rfc3339(state.get("written_at")?.as_str()?).ok()?;
    let pid = state
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());
    Some(RecordedDaemon {
        pid,
        written_at: written_at.with_timezone(&Utc),
    })
}

/// The pid of the daemon serving `config`'s directory, when one is running:
/// the heartbeat beside config.toml is recent and the process it names is
/// alive. A daemon that stops leaves its last heartbeat behind, so the stamp
/// alone would call it running for a few seconds after it exits, and a
/// heartbeat that names no process is no evidence of one.
///
/// A torn heartbeat read blocks this thread briefly. The CLI's commands run
/// on the thread that drives its runtime, not on a worker, so the wait holds
/// up only the command itself.
fn running_daemon(config: &Config) -> Option<u32> {
    let recorded = recorded_daemon(config)?;
    if !recorded.is_recent(chrono::Utc::now()) {
        return None;
    }
    recorded.pid.filter(|pid| process_is_alive(*pid))
}

/// Signal 0 delivers nothing and only reports whether `pid` exists. EPERM
/// means it exists under another account, which still counts as running.
/// Pid 0 names no daemon: `kill(0, 0)` would probe this process's own group.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: `kill` with signal 0 performs no action on the target; it only
    // reports whether the process exists and may be signalled.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Pid 0 is the idle process and names no daemon. A pid the probe shows has
/// exited is dead; one that exists, or exists under an account this one may
/// not open, is alive. A probe that fails leaves the heartbeat's own evidence
/// standing: at worst the edit waits out the reconnect window and is reported
/// unreachable, never saved as if no daemon ran.
#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    pid != 0
        && !zeroclaw_runtime::control_plane::authority::pid_is_definitely_absent(pid)
            .unwrap_or(false)
}

/// Send an edit to the daemon the command found running as `pid`.
///
/// A running daemon whose endpoint accepts no connection is usually between
/// generations: a reload rebinds its endpoint within moments, so it is asked
/// again briefly before it counts as unreachable. Each retry reads the
/// heartbeat afresh and asks the daemon it names then, so a successor is
/// asked under its own pid. A heartbeat that stops naming a running daemon
/// does not end the wait: the daemon seen running may be restarting, and its
/// successor may load the file before this edit reaches it. A wait that ends
/// without an answer returns the last connect failure, so the edit is
/// reported pending rather than saved as if no daemon ran. The wait reads
/// only the heartbeat: the ownership lock was probed, if at all, when the
/// command first looked for the daemon.
async fn send(
    config: &Config,
    mut pid: u32,
    method: &str,
    params: Value,
) -> Result<Value, DaemonCallError> {
    let deadline = tokio::time::Instant::now() + RECONNECT_WINDOW;
    loop {
        // Why this attempt reached nothing at the daemon's endpoint.
        let unreachable = match daemon_rpc::call(config, pid, method, params.clone()).await {
            Err(error) if nothing_listening(&error) => error,
            outcome => return outcome,
        };
        pid = loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(unreachable);
            }
            tokio::time::sleep(RECONNECT_INTERVAL).await;
            if let Some(next) = running_daemon(config) {
                break next;
            }
        };
    }
}

/// Whether a call failed because nothing listens at the endpoint: no socket
/// or pipe there, or a socket that refuses connections. Any other connect
/// failure leaves open that the daemon is there and could not be reached.
fn nothing_listening(error: &DaemonCallError) -> bool {
    matches!(
        error,
        DaemonCallError::Unavailable { source, .. }
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            )
    )
}

/// Send an edit to the daemon and classify the outcome.
/// `config` is the CLI's config with the edit staged; `check_path` is the
/// property a caller should inspect when the outcome is unknown;
/// `uncheckable_test` is the property a batch's first `test` op checked on
/// `config`, if any.
async fn commit(
    kind: EditKind,
    before: &AuthSnapshot,
    config: &Config,
    method: &str,
    params: Value,
    check_path: &str,
    suggest_patch: bool,
    holds_config_ownership: bool,
    uncheckable_test: Option<&str>,
) -> anyhow::Result<Publication> {
    let pid = match daemon_presence(config, holds_config_ownership) {
        DaemonPresence::Running(pid) => pid,
        DaemonPresence::Absent => return Ok(Publication::NoDaemon),
        // Without a heartbeat there is no pid to check the process at the
        // endpoint against, so nothing is sent, and the edit is saved like
        // any other a daemon did not take.
        DaemonPresence::OwnerUnconfirmed { lock } => {
            before.refuse_breaking(config, suggest_patch)?;
            return Ok(Publication::Pending {
                kind,
                reason: PendingReason::OwnerUnconfirmed,
                detail: lock.display().to_string(),
            });
        }
    };
    // The daemon would apply the batch to its live configuration, not to the
    // copy its `test` ops were checked against.
    if let Some(path) = uncheckable_test {
        return Err(CommitFailure::UncheckableTest {
            path: path.to_owned(),
        }
        .into());
    }
    let (reason, detail) = match send(config, pid, method, params).await {
        Ok(answer) => {
            let warning = answer
                .get("pre_existing_validation_error")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if kind == EditKind::LiveSetting
                && !serde_json::from_value::<ConfigSetResult>(answer).is_ok_and(|reply| {
                    reply.set && reply.prop == check_path && reply.revision.is_some()
                })
            {
                // A response without the matching acknowledgement is ambiguous.
                // Retrying locally can overwrite a later, successful edit.
                return Err(CommitFailure::Unknown {
                    path: check_path.to_owned(),
                }
                .into());
            }
            return Ok(Publication::Applied(kind, warning));
        }
        #[cfg(windows)]
        Err(DaemonCallError::UnverifiableEndpoint { detail }) => {
            (PendingReason::UnverifiedEndpoint, detail)
        }
        Err(DaemonCallError::Unavailable { path, source }) => (
            PendingReason::Unreachable,
            format!("{}: {source}", path.display()),
        ),
        Err(DaemonCallError::OtherDaemon { detail }) => (PendingReason::OtherDaemon, detail),
        Err(DaemonCallError::VersionMismatch { daemon }) => {
            (PendingReason::VersionMismatch, daemon)
        }
        Err(DaemonCallError::Handshake { detail }) => (PendingReason::Handshake, detail),
        // No principal was bound, which is how a daemon enforcing deny-all
        // answers every caller: the local save is what repairs a lockout.
        Err(DaemonCallError::HandshakeRefused { message, .. }) => (PendingReason::Refused, message),
        Err(DaemonCallError::RequestRefused { message, .. }) => {
            return Err(CommitFailure::Forbidden { message }.into());
        }
        // Publication can fail after the atomic file replacement. An
        // internal error cannot tell the caller whether the save happened.
        Err(DaemonCallError::Rejected { code, .. })
            if kind == EditKind::LiveSetting
                && code == i64::from(zeroclaw_api::jsonrpc::error_codes::INTERNAL_ERROR) =>
        {
            return Err(CommitFailure::Unknown {
                path: check_path.to_owned(),
            }
            .into());
        }
        Err(DaemonCallError::Rejected { code, message }) => {
            return Err(CommitFailure::Rejected {
                message,
                code,
                suggest_patch,
            }
            .into());
        }
        Err(DaemonCallError::NoAnswer { detail }) => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "method": method,
                        "path": check_path,
                        "detail": detail,
                    })),
                "the daemon did not answer a config edit; its outcome is unknown"
            );
            return Err(CommitFailure::Unknown {
                path: check_path.to_owned(),
            }
            .into());
        }
    };
    // The caller saves a pending edit itself while a daemon runs. A policy
    // that does not compile would never reach that daemon, and its next
    // reload or restart would install a deny-all policy in its place, so an
    // edit that breaks a policy that compiles is refused here the way the
    // daemon would refuse it.
    before.refuse_breaking(config, suggest_patch)?;
    Ok(Publication::Pending {
        kind,
        reason,
        detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use zeroclaw_api::jsonrpc::error_codes::INVALID_PARAMS;
    use zeroclaw_config::schema::{
        OidcConfig, PermissionProfileConfig, RuntimeProfileConfig, UserConfig,
    };

    /// A config whose heartbeat and endpoint live in a fresh, empty directory.
    /// On Unix the directory sits under /tmp because macOS caps a socket path
    /// at 104 bytes, and a longer one fails to connect for another reason
    /// than nothing listening.
    fn scratch_config() -> (tempfile::TempDir, Config) {
        assert!(
            std::env::var_os("ZEROCLAW_SOCKET").is_none(),
            "ZEROCLAW_SOCKET would point these tests at a live daemon; unset it"
        );
        #[cfg(unix)]
        let dir = tempfile::Builder::new().prefix("zc").tempdir_in("/tmp");
        #[cfg(not(unix))]
        let dir = tempfile::tempdir();
        let dir = dir.expect("a scratch directory");
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            config_path: dir.path().join("config.toml"),
            ..Config::default()
        };
        (dir, config)
    }

    /// `auth_inputs` is what a client compares to decide whether an edit must
    /// reach the running daemon, and `is_auth_input_path` is how it tells a
    /// write to those inputs by its path, so both have to cover every
    /// authorization section and nothing else.
    #[test]
    fn auth_inputs_change_only_with_the_authorization_sections() {
        let base = Config::default();
        let inputs = auth_inputs(&base).expect("the default config encodes");

        let mut unrelated = base.clone();
        unrelated.gateway.host = "0.0.0.0".into();
        assert_eq!(
            auth_inputs(&unrelated).expect("the edited config encodes"),
            inputs,
            "a gateway edit is not an authorization input"
        );
        assert!(!is_auth_input_path("gateway.host"));

        type Mutation = fn(&mut Config);
        let mutations: [(&str, Mutation); 5] = [
            ("security.password_auth.enabled", |config| {
                config.security.password_auth.enabled = !config.security.password_auth.enabled;
            }),
            ("security.trust_daemon_uid", |config| {
                config.security.trust_daemon_uid = !config.security.trust_daemon_uid;
            }),
            ("users.alice.uid", |config| {
                config.users.insert(
                    "alice".into(),
                    UserConfig {
                        principal_id: None,
                        uid: Some(4242),
                        password_hash: None,
                        permission_profiles: vec!["operator".into()],
                    },
                );
            }),
            ("permission_profiles.operator", |config| {
                config
                    .permission_profiles
                    .insert("operator".into(), PermissionProfileConfig::default());
            }),
            ("oidc.corp", |config| {
                config.oidc.insert("corp".into(), OidcConfig::default());
            }),
        ];
        for (path, mutate) in mutations {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(
                auth_inputs(&changed).expect("the edited config encodes"),
                inputs,
                "a write to {path} must change the authorization inputs"
            );
            assert!(
                is_auth_input_path(path),
                "{path} must name an authorization input"
            );
        }
    }

    /// Every path that writes a section `auth_inputs` reads is an
    /// authorization input path, and nothing else is, however close its name.
    #[test]
    fn is_auth_input_path_names_exactly_the_authorization_sections() {
        for path in [
            "oidc",
            "oidc.corp",
            "oidc.corp.client_secret",
            "users",
            "users.me.uid",
            "users.me.permission_profiles",
            "permission_profiles",
            "permission_profiles.admin.admin",
            "security.trust_daemon_uid",
            "security.password_auth",
            "security.password_auth.enabled",
        ] {
            assert!(is_auth_input_path(path), "{path} is an authorization input");
        }
        for path in [
            "",
            "gateway.host",
            "security",
            "security.trust_daemon_uid_extra",
            "security.password_auth_extra",
            "security.sandbox.enabled",
            "usersx.me.uid",
            "oidc_providers.corp",
            "permission_profiles_extra",
            "agents.users.model",
            "trust_daemon_uid",
        ] {
            assert!(
                !is_auth_input_path(path),
                "{path} is not an authorization input"
            );
        }
    }

    /// The list names single properties of the schema, and nothing beside,
    /// above or below one of them.
    #[test]
    fn is_live_setting_names_single_properties_of_the_schema() {
        let mut config = Config::default();
        config
            .runtime_profiles
            .insert("morning-shift".into(), RuntimeProfileConfig::default());
        for alias in ["slow", "slow.prod"] {
            config
                .runtime_profiles
                .insert(alias.into(), RuntimeProfileConfig::default());
        }
        let known: BTreeSet<String> = config.prop_fields().into_iter().map(|f| f.name).collect();
        for path in [
            "pacing.step_timeout_secs",
            "cost.daily_limit_usd",
            "cost.monthly_limit_usd",
            "runtime_profiles.morning-shift.max_history_messages",
            "runtime_profiles.slow.prod.max_history_messages",
        ] {
            assert!(is_live_setting(&config, path), "{path}");
            assert!(known.contains(path), "{path} is not a property");
        }
        for path in [
            "runtime_profiles..max_history_messages",
            "runtime_profiles.a.b.max_history_messages",
            "runtime_profiles.a.max_history_messages.extra",
            "runtime_profiles.default.max_tool_iterations",
            "cost.enabled",
            "cost.daily_limit_usd.extra",
            "pacing",
            "pacing.loop_detection_enabled",
            "plugins.entries.a.config.step_timeout_secs",
            "agents.research.model_provider",
        ] {
            assert!(!is_live_setting(&config, path), "{path}");
        }
    }

    /// A value for `field` that differs from its current one, derived from
    /// its kind, or `None` where `set_prop` takes no plain value for it.
    fn changed_value(field: &zeroclaw_config::traits::PropFieldInfo) -> Option<String> {
        use zeroclaw_config::traits::{PropKind, UNSET_DISPLAY};
        let current = field.display_value.as_str();
        let unset = current == UNSET_DISPLAY;
        match field.kind {
            PropKind::Bool => Some((current != "true").to_string()),
            PropKind::Integer if unset => Some("1".to_owned()),
            PropKind::Integer => Some(current.parse::<i64>().ok()?.checked_add(1)?.to_string()),
            PropKind::Float if unset => Some("1.0".to_owned()),
            PropKind::Float => Some((current.parse::<f64>().ok()? + 1.0).to_string()),
            PropKind::String | PropKind::AliasRef if unset => Some("drift-guard".to_owned()),
            PropKind::String | PropKind::AliasRef => Some(format!("{current}-drift-guard")),
            PropKind::Enum => (field.enum_variants?)()
                .into_iter()
                .find(|variant| variant != current),
            PropKind::StringArray => {
                let mut items: Vec<String> = if unset {
                    Vec::new()
                } else {
                    serde_json::from_str(current).ok()?
                };
                items.push("drift-guard".to_owned());
                serde_json::to_string(&items).ok()
            }
            // A secret map's row is its container; its entries are separate
            // secret rows, which the loop exercises on their own.
            PropKind::Object | PropKind::ObjectArray | PropKind::SecretMap => None,
        }
    }

    /// The drift guard for `is_auth_input_path`: a property whose write
    /// changes the authorization inputs but which the predicate does not
    /// name would let an edit bypass the running daemon's policy. Every
    /// property the configuration exposes, with one entry in each
    /// authorization section so their fields are exposed too, is changed on
    /// its own and the inputs compared before and after.
    #[test]
    fn is_auth_input_path_names_every_property_that_changes_the_authorization_inputs() {
        let mut config = Config::default();
        config.users.insert(
            "alice".into(),
            UserConfig {
                principal_id: None,
                uid: Some(4242),
                password_hash: None,
                permission_profiles: vec!["operator".into()],
            },
        );
        config
            .permission_profiles
            .insert("operator".into(), PermissionProfileConfig::default());
        config.oidc.insert("corp".into(), OidcConfig::default());
        let inputs = auth_inputs(&config).expect("the fixture encodes");
        let serialized = |config: &Config| toml::to_string(config).expect("the config encodes");
        let unedited = serialized(&config);

        let mut exercised: Vec<String> = Vec::new();
        for field in config.prop_fields() {
            let Some(value) = changed_value(&field) else {
                continue;
            };
            let mut staged = config.clone();
            if staged.set_prop(&field.name, &value).is_err() {
                continue;
            }
            // `get_prop` masks a secret whatever its value, so a write to one
            // is seen in the serialized configuration instead.
            let took_effect = staged.get_prop(&field.name).ok()
                != config.get_prop(&field.name).ok()
                || (field.is_secret && serialized(&staged) != unedited);
            if !took_effect {
                continue;
            }
            let changed = auth_inputs(&staged).expect("the edited config encodes") != inputs;
            if changed {
                assert!(
                    is_auth_input_path(&field.name),
                    "a write to {} changes the authorization inputs, but is_auth_input_path does not name it",
                    field.name
                );
            } else {
                // No property under the authorization sections takes a write
                // that serialization does not show, so none is exempt here.
                assert!(
                    !is_auth_input_path(&field.name),
                    "is_auth_input_path names {}, but a write to it leaves the authorization inputs unchanged",
                    field.name
                );
            }
            exercised.push(field.name);
        }

        for section in ["users.", "permission_profiles.", "oidc."] {
            assert!(
                exercised.iter().any(|name| name.starts_with(section)),
                "no property under {section} was exercised: {exercised:?}"
            );
        }
        assert!(
            exercised
                .iter()
                .any(|name| name == "security.trust_daemon_uid"),
            "security.trust_daemon_uid was not exercised: {exercised:?}"
        );
    }

    /// Write `contents` where `spawn_state_writer` writes the heartbeat.
    fn write_heartbeat_file(config: &Config, contents: &[u8]) {
        let path = state_file_path(config);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn recorded_daemon_reads_what_the_heartbeat_writer_records() {
        let (_tmp, config) = scratch_config();
        assert_eq!(recorded_daemon(&config), None, "no heartbeat yet");

        // The writer's format: the health snapshot, which carries the pid,
        // plus the stamp, pretty-printed.
        let written_at = Utc::now();
        let mut state = zeroclaw_runtime::health::snapshot_json();
        state["written_at"] = serde_json::json!(written_at.to_rfc3339());
        write_heartbeat_file(&config, &serde_json::to_vec_pretty(&state).unwrap());
        assert_eq!(
            recorded_daemon(&config),
            Some(RecordedDaemon {
                pid: Some(std::process::id()),
                written_at,
            })
        );

        let unstamped_pid = serde_json::json!({ "written_at": written_at.to_rfc3339() });
        write_heartbeat_file(&config, unstamped_pid.to_string().as_bytes());
        assert_eq!(
            recorded_daemon(&config).map(|recorded| recorded.pid),
            Some(None),
            "a heartbeat without a pid still records its stamp"
        );
    }

    /// The writer truncates before it writes, so a reader can find the file
    /// empty or cut short; a file that never parses records nothing.
    #[test]
    fn recorded_daemon_records_nothing_for_a_torn_or_unstamped_heartbeat() {
        let (_tmp, config) = scratch_config();
        let stamp = Utc::now().to_rfc3339();
        for torn in [
            String::new(),
            format!("{{\"pid\": 4321, \"written_at\": \"{stamp}"),
            serde_json::json!({ "pid": 4321 }).to_string(),
            serde_json::json!({ "pid": 4321, "written_at": "yesterday" }).to_string(),
        ] {
            write_heartbeat_file(&config, torn.as_bytes());
            assert_eq!(recorded_daemon(&config), None, "{torn:?}");
        }
    }

    #[test]
    fn a_heartbeat_is_recent_within_three_writer_intervals_either_way() {
        let now = Utc::now();
        let written = |seconds_ago: i64| RecordedDaemon {
            pid: Some(4321),
            written_at: now - chrono::TimeDelta::seconds(seconds_ago),
        };
        let bound = i64::try_from(STATUS_FLUSH_SECONDS * HEARTBEAT_MISSED_WRITES).unwrap();

        assert!(written(0).is_recent(now), "written just now");
        assert!(
            written(bound).is_recent(now),
            "three intervals is the bound"
        );
        assert!(
            !written(bound + 1).is_recent(now),
            "three missed writes and more mean the writer is gone"
        );
        assert!(
            written(-2).is_recent(now),
            "a stamp slightly ahead of this clock is still recent"
        );
        assert!(
            !written(-(bound + 1)).is_recent(now),
            "a stamp far ahead of this clock is not"
        );
    }

    /// Record `pid` as `config`'s daemon, stamped `written_at`, where the
    /// daemon's heartbeat goes.
    fn write_heartbeat_of(config: &Config, written_at: chrono::DateTime<chrono::Utc>, pid: u32) {
        let state = serde_json::json!({ "pid": pid, "written_at": written_at.to_rfc3339() });
        write_heartbeat_file(config, state.to_string().as_bytes());
    }

    /// Record this test process as `config`'s running daemon: a fresh stamp
    /// and a pid that is alive.
    fn record_running_daemon(config: &Config) {
        write_heartbeat_of(config, chrono::Utc::now(), std::process::id());
    }

    /// A pid no process can have, so nothing runs under it: every Unix keeps
    /// its pids far below `i32::MAX` (Linux stops at 2^22, macOS and the BSDs
    /// below 100000).
    ///
    /// The pid of a child started and reaped here would race the other tests
    /// in this module: a child started while one of them holds its ownership
    /// lock shares that open lock file, so the lock stays taken after the test
    /// lets go of it, until the child closes the file too, and that test's
    /// next probe finds it taken.
    #[cfg(unix)]
    fn absent_pid() -> u32 {
        i32::MAX.unsigned_abs()
    }

    /// The pid of a process that has already exited, so nothing runs under it.
    #[cfg(windows)]
    fn absent_pid() -> u32 {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .expect("`cmd` is available");
        child.wait().expect("`cmd` exits");
        child.id()
    }

    /// A pid this account may not signal or open, which still names a running
    /// process: init on Unix, the System process on Windows.
    fn guarded_pid() -> u32 {
        if cfg!(windows) { 4 } else { 1 }
    }

    fn with_trust_flipped(config: &Config) -> Config {
        let mut staged = config.clone();
        staged.security.trust_daemon_uid = !staged.security.trust_daemon_uid;
        staged
    }

    /// `config` with a roster entry that has a uid and no permission profile,
    /// which no authorization policy compiles.
    fn with_profileless_user(config: &Config) -> Config {
        let mut staged = config.clone();
        staged.users.insert(
            "bob".into(),
            UserConfig {
                principal_id: None,
                uid: Some(4242),
                password_hash: None,
                permission_profiles: Vec::new(),
            },
        );
        staged
    }

    /// `config` with roster entries alice (uid 1000) and bob (uid 3000), both
    /// granted the `operator` profile: a policy that compiles.
    fn with_roster(config: &Config) -> Config {
        let mut staged = config.clone();
        staged
            .permission_profiles
            .insert("operator".into(), PermissionProfileConfig::default());
        for (name, uid) in [("alice", 1000), ("bob", 3000)] {
            staged.users.insert(
                name.into(),
                UserConfig {
                    principal_id: None,
                    uid: Some(uid),
                    password_hash: None,
                    permission_profiles: vec!["operator".into()],
                },
            );
        }
        staged
    }

    /// `config` as loaded with `ZEROCLAW_users__alice__uid=2000` exported:
    /// the override's value in memory, and the value it replaced kept for a
    /// save to write back. The process environment is left alone, since
    /// other tests load configurations meanwhile.
    fn with_alice_uid_overridden(config: &Config) -> Config {
        let mut loaded = config.clone();
        loaded
            .users
            .get_mut("alice")
            .expect("alice is on the roster")
            .uid = Some(2000);
        loaded.env_overridden_paths.insert("users.alice.uid".into());
        loaded
            .pre_override_snapshots
            .insert("users.alice.uid".into(), "1000".into());
        loaded
    }

    /// What keeps an endpoint from being connected to: nothing on Unix, where
    /// the path does it, and the pipe instance that refuses the open on
    /// Windows.
    #[cfg(unix)]
    type Unconnectable = ();
    #[cfg(windows)]
    type Unconnectable = tokio::net::windows::named_pipe::NamedPipeServer;

    /// `config` with an endpoint a connect to fails for another reason than
    /// nothing listening there, and what keeps it that way. On Unix the
    /// endpoint sits at a path too long for a unix socket. On Windows the pipe
    /// of a data dir of its own is served by an instance that takes no reads,
    /// so opening it for reading and writing is refused.
    fn unconnectable_endpoint(config: &Config) -> (Config, Unconnectable) {
        #[cfg(unix)]
        {
            let mut staged = config.clone();
            staged.data_dir = config.data_dir.join("d".repeat(120));
            (staged, ())
        }
        #[cfg(windows)]
        {
            let mut staged = config.clone();
            staged.data_dir = config.data_dir.join("unconnectable");
            let name = zeroclaw_runtime::rpc::local::socket_path(&staged)
                .to_string_lossy()
                .into_owned();
            let server = tokio::net::windows::named_pipe::ServerOptions::new()
                .access_outbound(false)
                .first_pipe_instance(true)
                .create(&name)
                .unwrap_or_else(|error| panic!("create {name}: {error}"));
            (staged, server)
        }
    }

    fn assert_would_not_compile(failure: &anyhow::Error, suggest: bool) {
        match failure.downcast_ref::<CommitFailure>() {
            Some(CommitFailure::PolicyWouldNotCompile {
                error,
                suggest_patch,
            }) => {
                assert!(error.contains("users.bob"), "{error}");
                assert_eq!(*suggest_patch, suggest);
            }
            other => panic!("expected PolicyWouldNotCompile, got {other:?}"),
        }
    }

    #[test]
    fn persisted_policy_validation_does_not_accept_salvaged_auth_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let valid = format!(
            "schema_version = {}\n",
            zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
        );
        let malformed = format!("{valid}\n[users.bob]\nuid = \"not-a-uid\"\n");
        assert!(validate_persisted_auth(Some(&malformed), dir.path()).is_err());
        let failure = refuse_breaking_persisted(dir.path(), Some(&valid), &malformed, true)
            .expect_err("a dropped auth section is not a valid empty policy");
        assert!(matches!(
            failure.downcast_ref::<CommitFailure>(),
            Some(CommitFailure::PolicyWouldNotCompile { .. })
        ));
        refuse_breaking_persisted(dir.path(), Some(&malformed), &valid, true)
            .expect("a malformed persisted policy remains repairable");
    }

    #[test]
    fn unrelated_salvage_does_not_disable_persisted_policy_validation() {
        let dir = tempfile::tempdir().unwrap();
        let before = format!(
            "schema_version = {}\n[gateway]\nport = \"not-a-port\"\n",
            zeroclaw_config::migration::CURRENT_SCHEMA_VERSION
        );
        validate_persisted_auth(Some(&before), dir.path())
            .expect("non-auth salvage preserves a valid policy");
        let after = format!("{before}\n[users.bob]\nuid = 4242\n");
        let failure = refuse_breaking_persisted(dir.path(), Some(&before), &after, false)
            .expect_err("non-auth salvage must not let a profileless user through");
        assert_would_not_compile(&failure, false);
    }

    #[tokio::test]
    async fn pending_local_save_checks_encrypted_passwords() {
        const HASH: &str = "$scrypt$ln=15,r=8,p=3$BwcHBwcHBwcHBwcHBwcHBw$\
                            CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk";
        let (_dir, config) = scratch_config();
        let mut staged = with_roster(&config);
        Box::pin(staged.save()).await.unwrap();
        let publication = Publication::Pending {
            kind: EditKind::Authorization,
            reason: PendingReason::Unreachable,
            detail: String::new(),
        };
        staged
            .set_prop_persistent("users.bob.password_hash", HASH)
            .unwrap();
        publication
            .save_local(&mut staged, false, &[])
            .await
            .expect("a valid first password can be saved while the daemon is unreachable");
        let saved = std::fs::read_to_string(&staged.config_path).unwrap();
        assert!(saved.contains("enc2:"));
        assert!(!saved.contains(HASH));

        // The encrypted baseline still compiles, so the lockout repair
        // exception must not let a malformed replacement through.
        staged
            .set_prop_persistent("users.bob.password_hash", "invalid-hash")
            .unwrap();
        let failure = publication
            .save_local(&mut staged, false, &[])
            .await
            .expect_err("the decrypted password hash must satisfy the policy");
        assert_would_not_compile(&failure, false);
        assert!(!failure.to_string().contains("invalid-hash"));
        assert_eq!(std::fs::read_to_string(&staged.config_path).unwrap(), saved);
    }

    #[tokio::test]
    async fn pending_local_save_validates_new_file_against_the_default_policy() {
        let (_dir, config) = scratch_config();
        let publication = Publication::Pending {
            kind: EditKind::Authorization,
            reason: PendingReason::OfflineCommand,
            detail: String::new(),
        };
        let mut invalid = with_profileless_user(&config);
        invalid.mark_dirty("users");
        let failure = publication
            .save_local(&mut invalid, true, &[])
            .await
            .expect_err("absence is not an already-invalid policy");
        assert_would_not_compile(&failure, true);
        assert!(!config.config_path.exists());
        assert!(invalid.dirty_paths.contains("users"));
        let mut valid = with_trust_flipped(&config);
        valid.mark_dirty("security.trust_daemon_uid");
        publication
            .save_local(&mut valid, true, &[])
            .await
            .expect("valid file creation");
        validate_persisted_auth(
            Some(&std::fs::read_to_string(&config.config_path).unwrap()),
            &config.install_root_dir(),
        )
        .expect("new file compiles");
    }

    #[test]
    fn auth_snapshot_sees_only_authorization_edits() {
        let config = Config::default();
        let before = AuthSnapshot::capture(&config).expect("the default config encodes");
        assert!(before.compiles(), "the default policy compiles");

        let mut unrelated = config.clone();
        unrelated.gateway.host = "0.0.0.0".into();
        assert!(!before.changed_by(&unrelated).expect("encodes"));

        assert!(
            before
                .changed_by(&with_trust_flipped(&config))
                .expect("encodes")
        );

        let mut profiled = config.clone();
        profiled
            .permission_profiles
            .insert("operator".into(), PermissionProfileConfig::default());
        assert!(before.changed_by(&profiled).expect("encodes"));

        let broken = AuthSnapshot::capture(&with_profileless_user(&config)).expect("encodes");
        assert!(
            !broken.compiles(),
            "a profileless roster entry does not compile"
        );
    }

    #[test]
    fn envelope_field_reports_whether_the_daemon_applied_the_edit() {
        assert_eq!(Publication::NotAuthorizationEdit.envelope_field(), None);
        assert_eq!(Publication::NoDaemon.envelope_field(), None);
        assert_eq!(
            Publication::Applied(EditKind::Authorization, None).envelope_field(),
            Some(serde_json::json!({ "applied": true }))
        );
        for (reason, code) in [
            (PendingReason::Refused, "refused"),
            (PendingReason::VersionMismatch, "version_mismatch"),
            (PendingReason::Handshake, "handshake"),
            (PendingReason::Unreachable, "unreachable"),
            (PendingReason::OtherDaemon, "other_daemon"),
            #[cfg(windows)]
            (PendingReason::UnverifiedEndpoint, "unverified_endpoint"),
            (PendingReason::OwnerUnconfirmed, "owner_unconfirmed"),
            (PendingReason::OfflineCommand, "offline_command"),
            (PendingReason::NotReplayable, "not_replayable"),
        ] {
            let pending = Publication::Pending {
                kind: EditKind::Authorization,
                reason,
                detail: "evidence".into(),
            };
            assert_eq!(
                pending.envelope_field(),
                Some(serde_json::json!({
                    "applied": false,
                    "pending_reload": true,
                    "reason": code,
                }))
            );
        }
    }

    /// The notices name the evidence the operator needs, and every Fluent key
    /// resolves (a missing key renders as `{key}`).
    #[test]
    fn notices_carry_their_evidence() {
        assert!(Publication::NoDaemon.notice().is_none());
        assert!(Publication::NotAuthorizationEdit.notice().is_none());
        let applied = Publication::Applied(EditKind::Authorization, None)
            .notice()
            .expect("applied has a notice");
        assert!(!applied.contains("{cli-"), "{applied}");

        let version = Publication::Pending {
            kind: EditKind::Authorization,
            reason: PendingReason::VersionMismatch,
            detail: "0.0.1".into(),
        }
        .notice()
        .expect("pending has a notice");
        assert!(version.contains("0.0.1"), "{version}");
        assert!(version.contains(CLI_VERSION), "{version}");
        assert!(!version.contains("{cli-"), "{version}");

        for reason in [
            PendingReason::Refused,
            PendingReason::Handshake,
            PendingReason::Unreachable,
            PendingReason::OtherDaemon,
            #[cfg(windows)]
            PendingReason::UnverifiedEndpoint,
        ] {
            let notice = Publication::Pending {
                kind: EditKind::Authorization,
                reason,
                detail: "the daemon's own words".into(),
            }
            .notice()
            .expect("pending has a notice");
            assert!(notice.contains("the daemon's own words"), "{notice}");
            assert!(!notice.contains("{cli-"), "{notice}");
        }
        let unconfirmed = Publication::Pending {
            kind: EditKind::Authorization,
            reason: PendingReason::OwnerUnconfirmed,
            detail: "/data/config-lifecycle.lock".into(),
        }
        .notice()
        .expect("pending has a notice");
        assert!(
            unconfirmed.contains("/data/config-lifecycle.lock"),
            "the notice names the lock another process holds: {unconfirmed}"
        );
        assert!(!unconfirmed.contains("{cli-"), "{unconfirmed}");
        let mut local_notices = BTreeSet::new();
        for reason in [PendingReason::OfflineCommand, PendingReason::NotReplayable] {
            let notice = Publication::Pending {
                kind: EditKind::Authorization,
                reason,
                detail: String::new(),
            }
            .notice()
            .expect("pending has a notice");
            assert!(!notice.contains("{cli-"), "{notice}");
            local_notices.insert(notice);
        }
        assert_eq!(
            local_notices.len(),
            2,
            "each reason without evidence says why: {local_notices:?}"
        );
    }

    /// A live setting is no authorization policy, and its notices say so.
    #[test]
    fn notices_for_a_live_setting_do_not_speak_of_authorization() {
        let applied = Publication::Applied(EditKind::LiveSetting, None)
            .notice()
            .expect("applied has a notice");
        let pending = Publication::Pending {
            kind: EditKind::LiveSetting,
            reason: PendingReason::Unreachable,
            detail: "the daemon's own words".into(),
        }
        .notice()
        .expect("pending has a notice");
        assert!(pending.contains("the daemon's own words"), "{pending}");
        for notice in [applied, pending] {
            assert!(!notice.contains("{cli-"), "{notice}");
            assert!(!notice.to_lowercase().contains("authorization"), "{notice}");
        }
    }

    /// The daemon's answer does not say whether every component that uses the
    /// setting has the new value.
    #[test]
    fn the_notice_for_an_applied_live_setting_does_not_rule_out_a_reload() {
        let notice = Publication::Applied(EditKind::LiveSetting, None)
            .notice()
            .expect("applied has a notice");
        assert!(!notice.contains("reload"), "{notice}");
    }

    #[test]
    fn commit_failures_name_the_reason_and_the_property_to_check() {
        let rejected = |suggest_patch| {
            CommitFailure::Rejected {
                message: "users.alice.permission_profiles is required".into(),
                code: i64::from(INVALID_PARAMS),
                suggest_patch,
            }
            .to_string()
        };
        let plain = rejected(false);
        assert!(
            plain.contains("users.alice.permission_profiles is required"),
            "{plain}"
        );
        let hinted = rejected(true);
        assert!(
            hinted.starts_with(&plain) && hinted.len() > plain.len(),
            "a single-field edit adds the patch hint: {hinted}"
        );
        assert!(!hinted.contains("{cli-"), "{hinted}");

        let unknown = CommitFailure::Unknown {
            path: "users.alice.uid".into(),
        }
        .to_string();
        assert!(unknown.contains("users.alice.uid"), "{unknown}");
        assert!(!unknown.contains("{cli-"), "{unknown}");

        let forbidden = CommitFailure::Forbidden {
            message: "Principal is not granted config:update".into(),
        }
        .to_string();
        assert!(
            forbidden.contains("Principal is not granted config:update")
                && forbidden.contains("nothing was saved"),
            "{forbidden}"
        );
        assert!(!forbidden.contains("{cli-"), "{forbidden}");

        let uncheckable = CommitFailure::UncheckableTest {
            path: "users.alice.uid".into(),
        }
        .to_string();
        assert!(
            uncheckable.contains("`users.alice.uid`")
                && uncheckable.contains("zeroclaw config get"),
            "the failure names the property and how to check it: {uncheckable}"
        );
        assert!(!uncheckable.contains("{cli-"), "{uncheckable}");

        let uncompilable = |suggest_patch| {
            CommitFailure::PolicyWouldNotCompile {
                error: "users.alice.permission_profiles is required".into(),
                suggest_patch,
            }
            .to_string()
        };
        let plain = uncompilable(false);
        assert!(
            plain.contains("users.alice.permission_profiles is required"),
            "{plain}"
        );
        assert!(!plain.contains("{cli-"), "{plain}");
        let hinted = uncompilable(true);
        assert!(
            hinted.starts_with(&plain) && hinted.len() > plain.len(),
            "a single-field edit adds the patch hint: {hinted}"
        );
    }

    /// An unknown outcome of a batch points at the first authorization input
    /// it writes, which is what the operator needs to check.
    #[test]
    fn a_batch_points_an_unknown_outcome_at_its_first_authorization_input() {
        let sets = |props: &[&str]| -> Vec<(String, String)> {
            props
                .iter()
                .map(|prop| ((*prop).to_owned(), String::new()))
                .collect()
        };
        assert_eq!(
            batch_check_path(&sets(&[
                "gateway.host",
                "users.bob.uid",
                "oidc.corp.issuer"
            ])),
            "users.bob.uid"
        );
        assert_eq!(
            batch_check_path(&sets(&["gateway.host", "gateway.port"])),
            "gateway.host",
            "a batch without one points at its first property"
        );
        assert_eq!(batch_check_path(&[]), "");
    }

    #[test]
    fn a_daemon_runs_while_its_heartbeat_is_recent_and_names_a_live_process() {
        let (_dir, config) = scratch_config();
        assert_eq!(running_daemon(&config), None, "no heartbeat");

        let now = chrono::Utc::now();
        let own = std::process::id();
        write_heartbeat_of(&config, now, own);
        assert_eq!(running_daemon(&config), Some(own));

        write_heartbeat_of(&config, now - chrono::TimeDelta::seconds(60), own);
        assert_eq!(running_daemon(&config), None, "a stale heartbeat");

        write_heartbeat_of(&config, now + chrono::TimeDelta::seconds(2), own);
        assert_eq!(
            running_daemon(&config),
            Some(own),
            "a stamp slightly ahead of this clock is still recent"
        );

        write_heartbeat_of(&config, now, absent_pid());
        assert_eq!(
            running_daemon(&config),
            None,
            "a fresh stamp that names no running process"
        );
        write_heartbeat_of(&config, now, guarded_pid());
        assert_eq!(
            running_daemon(&config),
            Some(guarded_pid()),
            "a process this account may not inspect still counts as running"
        );
        write_heartbeat_of(&config, now, 0);
        assert_eq!(
            running_daemon(&config),
            None,
            "pid 0 names no daemon, only this process's own group"
        );

        let unstamped = serde_json::json!({ "written_at": now.to_rfc3339() });
        std::fs::write(
            zeroclaw_runtime::daemon::state_file_path(&config),
            unstamped.to_string(),
        )
        .expect("writable");
        assert_eq!(
            running_daemon(&config),
            None,
            "a heartbeat that names no process"
        );
        std::fs::write(zeroclaw_runtime::daemon::state_file_path(&config), "{").expect("writable");
        assert_eq!(running_daemon(&config), None, "an unreadable heartbeat");
    }

    /// With no daemon running the direct save is unchanged, even one whose
    /// policy would not compile: nothing is contacted and nothing checked.
    #[test]
    fn classify_local_save_checks_nothing_without_a_running_daemon() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        let broken = with_profileless_user(&config);
        let touched = ["users.bob.uid".to_owned()];

        let publication = classify_local_save(
            &before,
            &broken,
            &touched,
            PendingReason::OfflineCommand,
            true,
            false,
        )
        .expect("no daemon, no compile check");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );

        write_heartbeat_of(
            &broken,
            chrono::Utc::now() - chrono::TimeDelta::seconds(60),
            std::process::id(),
        );
        let publication = classify_local_save(
            &before,
            &broken,
            &touched,
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect("a stale heartbeat is no daemon");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );

        let unrelated = ["gateway.host".to_owned()];
        let publication = classify_local_save(
            &before,
            &config,
            &unrelated,
            PendingReason::OfflineCommand,
            true,
            false,
        )
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NotAuthorizationEdit),
            "{publication:?}"
        );
    }

    /// While a daemon runs, a local save that would break a policy that
    /// compiles is refused, and one that keeps it compiling is pending.
    #[test]
    fn classify_local_save_refuses_to_break_a_compiling_policy_while_a_daemon_runs() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        record_running_daemon(&config);
        let touched = ["users.bob.uid".to_owned()];

        for suggest_patch in [true, false] {
            let failure = classify_local_save(
                &before,
                &with_profileless_user(&config),
                &touched,
                PendingReason::OfflineCommand,
                suggest_patch,
                false,
            )
            .expect_err("a policy that stops compiling is refused");
            assert_would_not_compile(&failure, suggest_patch);
        }

        for reason in [PendingReason::OfflineCommand, PendingReason::NotReplayable] {
            let publication = classify_local_save(
                &before,
                &with_trust_flipped(&config),
                &["security.trust_daemon_uid".to_owned()],
                reason,
                true,
                false,
            )
            .expect("a policy that still compiles is saved");
            assert!(
                matches!(
                    publication,
                    Publication::Pending { kind: EditKind::Authorization, reason: pending, ref detail }
                        if pending == reason && detail.is_empty()
                ),
                "a running daemon still enforces the old policy: {publication:?}"
            );
        }
    }

    /// A file whose policy already does not compile leaves the daemon
    /// enforcing deny-all; an edit to it is saved and pending, so the lockout
    /// can be repaired one field at a time.
    #[test]
    fn classify_local_save_allows_an_edit_to_a_policy_that_already_did_not_compile() {
        let (_dir, config) = scratch_config();
        let broken = with_profileless_user(&config);
        let before = AuthSnapshot::capture(&broken).expect("encodes");
        record_running_daemon(&broken);

        let publication = classify_local_save(
            &before,
            &with_trust_flipped(&broken),
            &["security.trust_daemon_uid".to_owned()],
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect("a policy that did not compile before may still not");
        assert!(
            matches!(
                publication,
                Publication::Pending {
                    reason: PendingReason::NotReplayable,
                    ..
                }
            ),
            "{publication:?}"
        );
    }

    /// Pending saves preserve both policies: the effective one this CLI
    /// loaded, and the actual masked document the writer would persist.
    #[tokio::test]
    async fn pending_local_save_judges_effective_and_persisted_policies() {
        let (_dir, config) = scratch_config();
        let persisted = with_roster(&config);
        Box::pin(persisted.save())
            .await
            .expect("persist a valid baseline");
        let loaded = with_alice_uid_overridden(&persisted);
        let before = AuthSnapshot::capture(&loaded).expect("encodes");
        record_running_daemon(&loaded);
        let touched = ["users.bob.uid".to_owned()];

        let mut colliding = loaded.clone();
        colliding
            .set_prop_persistent("users.bob.uid", "1000")
            .unwrap();
        validate_accepted_auth_config(&colliding)
            .expect("effective policy maps alice to 2000 and bob to 1000");
        let publication = classify_local_save(
            &before,
            &colliding,
            &touched,
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect("the effective policy still compiles");
        let original = std::fs::read_to_string(&loaded.config_path).unwrap();
        let failure = publication
            .save_local(&mut colliding, true, &[])
            .await
            .expect_err("the file would map uid 1000 to both alice and bob");
        assert_would_not_compile(&failure, true);
        assert_eq!(
            std::fs::read_to_string(&loaded.config_path).unwrap(),
            original
        );

        let mut effective_collision = loaded.clone();
        effective_collision
            .set_prop_persistent("users.bob.uid", "2000")
            .unwrap();
        let failure = classify_local_save(
            &before,
            &effective_collision,
            &touched,
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect_err("the effective policy must still compile too");
        assert_would_not_compile(&failure, true);
        assert_eq!(
            std::fs::read_to_string(&loaded.config_path).unwrap(),
            original
        );

        let mut renumbered = loaded.clone();
        renumbered
            .set_prop_persistent("users.bob.uid", "4000")
            .unwrap();
        let publication = classify_local_save(
            &before,
            &renumbered,
            &touched,
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect("both policies still compile");
        publication
            .save_local(&mut renumbered, true, &[])
            .await
            .expect("save valid policy");
        let saved: Config =
            toml::from_str(&std::fs::read_to_string(&loaded.config_path).unwrap()).unwrap();
        assert_eq!(saved.users["alice"].uid, Some(1000));
        assert_eq!(saved.users["bob"].uid, Some(4000));
    }

    /// A write to an authorization input counts even when it leaves the
    /// inputs as they were on disk: the daemon may enforce something else.
    #[test]
    fn classify_local_save_counts_an_authorization_path_that_changed_nothing() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        record_running_daemon(&config);

        let publication = classify_local_save(
            &before,
            &config,
            &["users.me.permission_profiles".to_owned()],
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect("classifies");
        assert!(
            matches!(
                publication,
                Publication::Pending {
                    reason: PendingReason::NotReplayable,
                    ..
                }
            ),
            "{publication:?}"
        );
    }

    #[tokio::test]
    async fn commits_contact_no_daemon_unless_one_is_running() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");

        let mut unrelated = config.clone();
        unrelated.gateway.host = "0.0.0.0".into();
        let unrelated_sets = [("gateway.host".to_owned(), "0.0.0.0".to_owned())];
        let publication = commit_set(&before, &unrelated, "gateway.host", "0.0.0.0", None, false)
            .await
            .expect("classifies");
        assert!(
            matches!(publication, Publication::NotAuthorizationEdit),
            "{publication:?}"
        );
        let publication = commit_set_many(&before, &unrelated, &unrelated_sets, &[], false)
            .await
            .expect("classifies");
        assert!(
            matches!(publication, Publication::NotAuthorizationEdit),
            "{publication:?}"
        );

        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();
        let sets = [("security.trust_daemon_uid".to_owned(), value.clone())];
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "no heartbeat: {publication:?}"
        );
        let publication = commit_set_many(&before, &staged, &sets, &[], false)
            .await
            .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "no heartbeat: {publication:?}"
        );

        // Re-asserting the value already on disk still looks for the daemon,
        // which finds none here.
        let value = config.security.trust_daemon_uid.to_string();
        let publication = commit_set(
            &before,
            &config,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "an authorization path is committed even when nothing changed: {publication:?}"
        );
        let publication = commit_set_many(
            &before,
            &config,
            &[
                ("gateway.host".to_owned(), config.gateway.host.clone()),
                ("security.trust_daemon_uid".to_owned(), value),
            ],
            &[],
            false,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "a batch with an authorization path is committed even when nothing changed: {publication:?}"
        );

        // With no daemon the edit keeps today's direct save, even one whose
        // policy would not compile.
        let publication = commit_set(
            &before,
            &with_profileless_user(&config),
            "users.bob.uid",
            "4242",
            None,
            false,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );

        // A heartbeat that went stale names no running daemon either.
        write_heartbeat_of(
            &config,
            chrono::Utc::now() - chrono::TimeDelta::seconds(60),
            std::process::id(),
        );
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            "true",
            None,
            false,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "a stale heartbeat: {publication:?}"
        );
    }

    /// Listen where `config`'s daemon endpoint is, so a test can tell whether
    /// anything connected to it.
    #[cfg(unix)]
    fn listen_at_the_endpoint(config: &Config) -> std::os::unix::net::UnixListener {
        let endpoint = zeroclaw_runtime::rpc::local::socket_path(config);
        let listener = std::os::unix::net::UnixListener::bind(&endpoint)
            .unwrap_or_else(|error| panic!("bind {}: {error}", endpoint.display()));
        listener
            .set_nonblocking(true)
            .expect("the listener can be made nonblocking");
        listener
    }

    /// Serve `config`'s pipe with one pending instance, so a test can tell
    /// whether anything opened it.
    #[cfg(windows)]
    fn listen_at_the_endpoint(config: &Config) -> tokio::net::windows::named_pipe::NamedPipeServer {
        let name = zeroclaw_runtime::rpc::local::socket_path(config)
            .to_string_lossy()
            .into_owned();
        tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&name)
            .unwrap_or_else(|error| panic!("create {name}: {error}"))
    }

    /// A connection the CLI made would wait in the accept queue.
    #[cfg(unix)]
    fn assert_nothing_connected(listener: &std::os::unix::net::UnixListener) {
        match listener.accept() {
            Err(error) => assert_eq!(
                error.kind(),
                std::io::ErrorKind::WouldBlock,
                "accept must find the queue empty, not fail: {error}"
            ),
            Ok((_, peer)) => panic!("something connected to the endpoint: {peer:?}"),
        }
    }

    /// A client that opened the pipe, even one that closed it again, would
    /// complete the pending instance's connect.
    #[cfg(windows)]
    async fn assert_nothing_connected(listener: &tokio::net::windows::named_pipe::NamedPipeServer) {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.connect())
                .await
                .is_err(),
            "something opened the endpoint"
        );
    }

    /// Only `config set` offers the daemon a live setting. `config patch` and
    /// `config init` write the file, and contact nothing, as they do for any
    /// setting outside the authorization inputs.
    #[tokio::test]
    async fn only_config_set_offers_a_live_setting_to_the_daemon() {
        let (_dir, config) = scratch_config();
        let (config, _endpoint) = unconnectable_endpoint(&config);
        let before = AuthSnapshot::capture(&config).expect("encodes");
        record_running_daemon(&config);
        let mut staged = config.clone();
        staged.cost.daily_limit_usd = 17.5;
        let path = "cost.daily_limit_usd".to_owned();

        let publication = commit_set(&before, &staged, &path, "17.5", None, false)
            .await
            .expect("classifies");
        assert!(
            matches!(
                publication,
                Publication::Pending {
                    kind: EditKind::LiveSetting,
                    reason: PendingReason::Unreachable,
                    ..
                }
            ),
            "{publication:?}"
        );
        let sets = [(path.clone(), "17.5".to_owned())];
        let publication = commit_set_many(&before, &staged, &sets, &[], false)
            .await
            .expect("classifies");
        assert!(
            matches!(publication, Publication::NotAuthorizationEdit),
            "{publication:?}"
        );
        for reason in [PendingReason::OfflineCommand, PendingReason::NotReplayable] {
            let touched = std::slice::from_ref(&path);
            let publication = classify_local_save(&before, &staged, touched, reason, true, false)
                .expect("classifies");
            assert!(
                matches!(publication, Publication::NotAuthorizationEdit),
                "{publication:?}"
            );
        }
    }

    /// With no heartbeat, the ownership lock is probed and released: a free
    /// lock is no daemon, and it is free again afterwards.
    #[tokio::test]
    async fn a_free_ownership_lock_without_a_heartbeat_is_no_daemon() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();

        let publication = classify_local_save(
            &before,
            &staged,
            &["security.trust_daemon_uid".to_owned()],
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );
        ConfigOwnershipGuard::acquire(&config.data_dir)
            .expect("the probe holds the lock only for the instant of the check");
    }

    /// Another process holding the ownership lock while no heartbeat shows a
    /// daemon may be a daemon that is still starting: the edit is saved and
    /// pending, nothing is contacted, and the compile guard still applies.
    /// The lock this test holds is a separate open of the lock file, which
    /// conflicts with the probe the way another process's would.
    #[tokio::test]
    async fn a_lock_another_process_holds_without_a_heartbeat_leaves_the_edit_pending() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        let owner =
            ConfigOwnershipGuard::acquire(&config.data_dir).expect("the test takes the lock");
        let listener = listen_at_the_endpoint(&config);
        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();
        // The lock reports where it lives when it is already held, which
        // keeps this test independent of the lock's layout under the data
        // directory.
        let lock = match ConfigOwnershipGuard::acquire(&config.data_dir) {
            Err(ConfigOwnershipError::AlreadyOwned { path }) => path.display().to_string(),
            other => panic!("the test's own guard holds the lock: {other:?}"),
        };
        let unconfirmed = |publication: &Publication| {
            matches!(
                publication,
                Publication::Pending {
                    kind: EditKind::Authorization,
                    reason: PendingReason::OwnerUnconfirmed,
                    detail,
                } if *detail == lock
            )
        };

        let publication = classify_local_save(
            &before,
            &staged,
            &["security.trust_daemon_uid".to_owned()],
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect("classifies");
        assert!(unconfirmed(&publication), "{publication:?}");
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("classifies");
        assert!(unconfirmed(&publication), "{publication:?}");
        // The batch is saved to the copy its `test` op was checked against,
        // so the op keeps its meaning.
        let publication = commit_set_many(
            &before,
            &staged,
            &[("security.trust_daemon_uid".to_owned(), value)],
            &["users.me.permission_profiles".to_owned()],
            false,
        )
        .await
        .expect("classifies");
        assert!(unconfirmed(&publication), "{publication:?}");

        let broken = with_profileless_user(&config);
        let failure = classify_local_save(
            &before,
            &broken,
            &["users.bob.uid".to_owned()],
            PendingReason::NotReplayable,
            true,
            false,
        )
        .expect_err("a policy that stops compiling is refused");
        assert_would_not_compile(&failure, true);
        let failure = commit_set(&before, &broken, "users.bob.uid", "4242", None, false)
            .await
            .expect_err("a policy that stops compiling is refused");
        assert_would_not_compile(&failure, true);

        #[cfg(unix)]
        assert_nothing_connected(&listener);
        #[cfg(windows)]
        assert_nothing_connected(&listener).await;
        drop(owner);
    }

    /// A command that holds the ownership lock itself, as an offline agent
    /// mutation does, knows no daemon runs, and does not probe the lock: a
    /// second acquire in its own process would conflict with its own guard.
    #[tokio::test]
    async fn a_command_that_holds_the_ownership_lock_finds_no_daemon() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        let held = ConfigOwnershipGuard::acquire(&config.data_dir).expect("the command's lock");
        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();

        let publication = classify_local_save(
            &before,
            &staged,
            &["security.trust_daemon_uid".to_owned()],
            PendingReason::OfflineCommand,
            true,
            true,
        )
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            true,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );
        let publication = commit_set_many(
            &before,
            &staged,
            &[("security.trust_daemon_uid".to_owned(), value)],
            &["users.me.permission_profiles".to_owned()],
            true,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::NoDaemon),
            "{publication:?}"
        );
        drop(held);
    }

    /// A batch a running daemon would commit applies all of its writes to the
    /// daemon's live configuration, so any `test` op the CLI checked on its
    /// own copy fails the batch before the daemon is contacted, whether it
    /// tests an authorization input or not. A batch without `test` ops is
    /// still offered to the daemon.
    #[tokio::test]
    async fn a_batch_with_a_test_op_is_not_sent_to_a_running_daemon() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        record_running_daemon(&config);
        let listener = listen_at_the_endpoint(&config);
        let staged = with_trust_flipped(&config);
        let sets = [(
            "security.trust_daemon_uid".to_owned(),
            staged.security.trust_daemon_uid.to_string(),
        )];

        let failure = commit_set_many(
            &before,
            &staged,
            &sets,
            &[
                "gateway.host".to_owned(),
                "users.me.permission_profiles".to_owned(),
            ],
            false,
        )
        .await
        .expect_err("the batch is refused");
        match failure.downcast_ref::<CommitFailure>() {
            Some(CommitFailure::UncheckableTest { path }) => {
                assert_eq!(path, "gateway.host", "the first `test` op is named");
            }
            other => panic!("expected UncheckableTest, got {other:?}"),
        }
        #[cfg(unix)]
        assert_nothing_connected(&listener);
        #[cfg(windows)]
        assert_nothing_connected(&listener).await;

        let failure = commit_set_many(&before, &staged, &sets, &["gateway.host".to_owned()], false)
            .await
            .expect_err("a `test` op outside the authorization inputs also refuses the batch");
        assert!(
            matches!(
                failure.downcast_ref::<CommitFailure>(),
                Some(CommitFailure::UncheckableTest { path }) if path == "gateway.host"
            ),
            "{failure:?}"
        );
        #[cfg(unix)]
        assert_nothing_connected(&listener);
        #[cfg(windows)]
        assert_nothing_connected(&listener).await;

        // An endpoint that fails at once shows a batch without `test` ops is
        // still offered to the daemon.
        let (unconnectable, _endpoint) = unconnectable_endpoint(&config);
        record_running_daemon(&unconnectable);
        let staged = with_trust_flipped(&unconnectable);
        let publication = commit_set_many(&before, &staged, &sets, &[], false)
            .await
            .expect("classifies");
        assert!(
            matches!(
                publication,
                Publication::Pending {
                    reason: PendingReason::Unreachable,
                    ..
                }
            ),
            "{publication:?}"
        );
    }

    /// A connect failure other than nothing listening, while a daemon runs,
    /// leaves open that the daemon is there, so the edit is pending rather
    /// than unremarked, and only if it does not break a policy that compiles.
    #[tokio::test]
    async fn an_endpoint_that_fails_otherwise_is_unreachable_not_absent() {
        let (_dir, config) = scratch_config();
        let (config, _endpoint) = unconnectable_endpoint(&config);
        let endpoint = zeroclaw_runtime::rpc::local::socket_path(&config)
            .display()
            .to_string();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        record_running_daemon(&config);

        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("classifies");
        match publication {
            Publication::Pending {
                reason: PendingReason::Unreachable,
                detail,
                ..
            } => assert!(detail.contains(&endpoint), "{detail}"),
            other => panic!("expected Pending(Unreachable), got {other:?}"),
        }

        let staged = with_profileless_user(&config);
        let failure = commit_set(&before, &staged, "users.bob.uid", "4242", None, false)
            .await
            .expect_err("a policy that stops compiling is refused");
        assert_would_not_compile(&failure, true);
        let text = failure.to_string();
        assert!(text.contains("would not compile"), "{text}");
        assert!(
            !text.contains("rejected"),
            "the daemon never examined this edit, so the CLI must not say it rejected it: {text}"
        );
    }

    /// A daemon seen running whose heartbeat then disappears may be
    /// restarting, and its successor may load the file before the edit
    /// reaches it: the edit is left pending as unreachable, never saved as if
    /// no daemon ran.
    #[tokio::test]
    async fn a_daemon_whose_heartbeat_disappears_while_asked_leaves_the_edit_unreachable() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        record_running_daemon(&config);
        let heartbeat = zeroclaw_runtime::daemon::state_file_path(&config);
        let stop = zeroclaw_spawn::spawn!(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            std::fs::remove_file(heartbeat).expect("the heartbeat is removable");
        });

        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("classifies");
        stop.await.expect("the heartbeat was removed");
        assert!(
            matches!(
                publication,
                Publication::Pending {
                    reason: PendingReason::Unreachable,
                    ..
                }
            ),
            "a daemon seen running is never taken for none: {publication:?}"
        );
    }

    /// A daemon enforcing deny-all in place of a policy that does not compile
    /// refuses every caller, so each repair is saved locally; an endpoint
    /// that cannot be reached stands in for that refusal here. A step that
    /// still leaves the policy uncompiled is saved like the last one.
    #[tokio::test]
    async fn a_policy_that_did_not_compile_can_be_repaired_one_field_at_a_time() {
        let (_dir, config) = scratch_config();
        let (broken, _endpoint) = unconnectable_endpoint(&with_profileless_user(&config));
        let before = AuthSnapshot::capture(&broken).expect("encodes");
        record_running_daemon(&broken);

        let staged = with_trust_flipped(&broken);
        let value = staged.security.trust_daemon_uid.to_string();
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("an edit to a policy that did not compile is saved");
        assert!(
            matches!(
                publication,
                Publication::Pending {
                    reason: PendingReason::Unreachable,
                    ..
                }
            ),
            "{publication:?}"
        );
    }

    /// The daemon's own listener runs in this process, which the kernel names
    /// as the pipe's server, so a daemon recorded as this process takes the
    /// edit over its pipe.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_running_daemon_takes_the_edit_over_its_pipe() {
        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        record_running_daemon(&config);
        let _daemon = crate::daemon_rpc::support::serve(&config).await;

        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await
        .expect("classifies");
        assert!(
            matches!(publication, Publication::Applied(..)),
            "{publication:?}"
        );
        assert!(
            config.config_path.exists(),
            "the daemon saved the edit it applied"
        );
    }

    /// The heartbeat names a live process that is not the one serving the
    /// pipe, so the server is another daemon's and is sent nothing, not even
    /// the handshake: the edit is saved locally and pending.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_pipe_served_by_another_process_leaves_the_edit_pending_as_other_daemon() {
        use tokio::io::AsyncReadExt;

        let (_dir, config) = scratch_config();
        let before = AuthSnapshot::capture(&config).expect("encodes");
        let mut bystander = std::process::Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
            .spawn()
            .expect("spawn a long-lived process");
        write_heartbeat_of(&config, chrono::Utc::now(), bystander.id());
        let mut server = listen_at_the_endpoint(&config);

        let staged = with_trust_flipped(&config);
        let value = staged.security.trust_daemon_uid.to_string();
        let publication = commit_set(
            &before,
            &staged,
            "security.trust_daemon_uid",
            &value,
            None,
            false,
        )
        .await;
        bystander.kill().expect("terminate the process");
        bystander.wait().expect("reap the process");
        match publication.expect("classifies") {
            Publication::Pending {
                reason: PendingReason::OtherDaemon,
                detail,
                ..
            } => {
                assert!(
                    detail.contains(&format!("server as pid {}", std::process::id())),
                    "{detail}"
                );
            }
            other => panic!("expected Pending(OtherDaemon), got {other:?}"),
        }

        // The CLI opened the pipe to ask the kernel who serves it, then hung
        // up without writing a byte. An instance whose client left before it
        // looked reports ERROR_NO_DATA instead of connecting.
        match tokio::time::timeout(Duration::from_secs(1), server.connect()).await {
            Err(elapsed) => panic!("the CLI never opened the pipe: {elapsed}"),
            Ok(Err(error)) if error.raw_os_error() == Some(232) => return,
            Ok(Err(error)) => panic!("the pending instance did not connect: {error}"),
            Ok(Ok(())) => {}
        }
        let mut bytes = Vec::new();
        match tokio::time::timeout(Duration::from_secs(1), server.read_to_end(&mut bytes)).await {
            Ok(_) => assert!(
                bytes.is_empty(),
                "{} byte(s) were sent to another daemon's pipe",
                bytes.len()
            ),
            Err(elapsed) => panic!("the CLI kept the pipe open: {elapsed}"),
        }
    }
}

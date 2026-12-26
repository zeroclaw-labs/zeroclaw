//! Emergency-stop authority.
//!
//! One [`EstopAuthority`] exists per process. It owns the live stop state and
//! a monotonic revision; every `engage`/`resume` is one transaction serialized
//! by a transaction mutex (read, authorize, mutate, commit). The state itself
//! sits behind a separate read-write lock that the tool-dispatch gate reads
//! through [`zeroclaw_api::dispatch_gate`], so there is no cache and no
//! acknowledgement barrier: a call whose gate runs after an `engage` returned
//! observes it.
//!
//! The state file is a recovery record. It is read once when the authority is
//! created and never again; its contents or presence do not decide live
//! enforcement. A missing file is a first start with nothing engaged, so a
//! stop that was engaged and whose file was then deleted is not restored; an
//! unreadable or unparsable file starts the authority in kill-all.
//!
//! Enforced today: `kill_all` and `frozen_tools`. `network_kill` and
//! `blocked_domains` are not enforced by any path; they are accepted only as
//! legacy fields in an existing state file, reported as such, and can be
//! cleared with `resume`.

use crate::security::otp::OtpValidator;
use anyhow::{Context, Result};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroclaw_api::dispatch_gate::{DispatchDenied, DispatchGate};
use zeroclaw_config::schema::EstopConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EstopLevel {
    KillAll,
    /// Not enforced by any runtime path; `engage` refuses it.
    NetworkKill,
    /// Not enforced by any runtime path; `engage` refuses it.
    DomainBlock(Vec<String>),
    ToolFreeze(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeSelector {
    KillAll,
    Network,
    Domains(Vec<String>),
    Tools(Vec<String>),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
pub struct EstopState {
    #[serde(default)]
    pub kill_all: bool,
    /// Legacy field: no runtime path enforces it.
    #[serde(default)]
    pub network_kill: bool,
    /// Legacy field: no runtime path enforces it.
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    #[serde(default)]
    pub frozen_tools: Vec<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    /// The revision contract:
    ///
    /// - Within one process every committed state has its own revision and
    ///   revisions only grow, up to `u64::MAX`, where a hand-edited file makes
    ///   them saturate: later states then share that number.
    /// - A start recovers above the state file's revision (`file + 1`) and
    ///   does not write it: the number is persisted by the next engage or
    ///   resume. Two starts with no engage or resume between them hand out the
    ///   same number, and for the same contents, because the file did not
    ///   change. A start with no state file counts from `1`. The one start
    ///   that does write is the one that replaces an unreadable or unparsable
    ///   file with the fail-closed state: it writes that state with the number
    ///   it hands out, so the next start hands out one more, for the same
    ///   contents.
    /// - A snapshot with `durable == true` means the file holds its state. A
    ///   snapshot with `durable == false` means the daemon could not confirm
    ///   that: usually the write failed and the file holds an older state, so
    ///   after a restart the same number can name other contents. A client must
    ///   not order such a revision against revisions of a later start, and a
    ///   stop is only certain to survive a restart when `durable` is `true`.
    ///   (A failed directory sync can leave the file already holding the new
    ///   state; the report is then conservative.)
    /// - A state file that cannot be parsed keeps its numbering when its text
    ///   still holds `"revision": <number>` (valid JSON with a wrongly typed
    ///   field, or a truncated file; a stray non-UTF-8 byte does not matter).
    ///   One that cannot be read at all gives no number to continue from, so
    ///   that start counts from `1` again.
    #[serde(default)]
    pub revision: u64,
}

impl EstopState {
    pub fn fail_closed() -> Self {
        Self {
            kill_all: true,
            network_kill: false,
            blocked_domains: Vec::new(),
            frozen_tools: Vec::new(),
            updated_at: Some(now_rfc3339()),
            revision: 0,
        }
    }

    pub fn is_engaged(&self) -> bool {
        self.kill_all
            || self.network_kill
            || !self.blocked_domains.is_empty()
            || !self.frozen_tools.is_empty()
    }

    /// Whether the state holds legacy dimensions that nothing enforces.
    pub fn has_unenforced(&self) -> bool {
        self.network_kill || !self.blocked_domains.is_empty()
    }

    fn normalize(&mut self) {
        self.blocked_domains = dedup_sort(&self.blocked_domains);
        self.frozen_tools = dedup_sort(&self.frozen_tools);
    }
}

/// A committed state with its revision and whether it reached the state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EstopSnapshot {
    pub state: EstopState,
    pub revision: u64,
    /// `false` when the state is live in memory but the state file could not
    /// be written: a restart may lose it (a failed directory sync can leave
    /// the file already holding the new state).
    pub durable: bool,
    /// Why the state file write failed, when `durable` is `false`.
    pub persist_error: Option<String>,
}

struct Inner {
    state: EstopState,
    durable: bool,
    persist_error: Option<String>,
}

impl Inner {
    fn snapshot(&self) -> EstopSnapshot {
        EstopSnapshot {
            revision: self.state.revision,
            state: self.state.clone(),
            durable: self.durable,
            persist_error: self.persist_error.clone(),
        }
    }
}

/// The operator is not authorized to resume (missing, wrong, replayed or
/// rate-limited OTP). A distinct type so callers classify the refusal by type
/// and not by message text.
#[derive(Debug)]
pub struct ResumeDenied(pub String);

impl std::fmt::Display for ResumeDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ResumeDenied {}

/// The resume was authorized but the state file could not be written, so the
/// stop is still in place. Not a refusal of the request: the caller reports a
/// server fault, and tells the operator whether the one-time code was spent.
#[derive(Debug)]
pub struct ResumeNotSaved(pub String);

impl std::fmt::Display for ResumeNotSaved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ResumeNotSaved {}

/// A resume that needs a one-time code and was sent none: the one refusal an
/// operator fixes by supplying a code, so the RPC handler tells the client to
/// ask for one. It does not count against the OTP failure limit.
#[derive(Debug)]
pub struct OtpRequired(pub String);

impl std::fmt::Display for OtpRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OtpRequired {}

pub struct EstopAuthority {
    /// Serializes `engage`/`resume` transactions across their file I/O.
    txn: Mutex<()>,
    /// Live state. Held only briefly: readers are the dispatch gate.
    inner: RwLock<Inner>,
    state_path: PathBuf,
    require_otp_to_resume: bool,
    otp: Option<OtpValidator>,
}

impl std::fmt::Debug for EstopAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EstopAuthority")
            .field("state_path", &self.state_path)
            .field("require_otp_to_resume", &self.require_otp_to_resume)
            .finish_non_exhaustive()
    }
}

impl EstopAuthority {
    /// Create the authority and read the recovery record once.
    ///
    /// A missing file is "never engaged". Any other read or parse failure
    /// starts in `kill_all`. When `require_otp_to_resume` is set a validator
    /// must be supplied: the authority never mints a secret.
    pub fn new(config: &EstopConfig, config_dir: &Path, otp: Option<OtpValidator>) -> Result<Self> {
        if config.require_otp_to_resume && otp.is_none() {
            anyhow::bail!(
                "security.estop.require_otp_to_resume is true but no OTP secret is enrolled; \
                 enable security.otp and enroll a secret, or set require_otp_to_resume to false"
            );
        }

        let state_path = state_path_for(config_dir, &config.state_file);
        if state_path != resolve_state_file_path(config_dir, &config.state_file) {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({
                        "path": state_path.display().to_string(),
                    })),
                "estop state is kept at the earlier default location; set \
                 security.estop.state_file to keep it elsewhere"
            );
        }
        let mut fail_closed = false;
        let mut state = match fs::read(&state_path) {
            Ok(raw) => match serde_json::from_slice::<EstopState>(&raw) {
                Ok(parsed) => parsed,
                Err(error) => {
                    ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"path": state_path.display().to_string(), "error": format!("{}", error)})), "Failed to parse estop state file; entering fail-closed mode: ");
                    fail_closed = true;
                    let mut state = EstopState::fail_closed();
                    // Keep the numbering when the unparsable file still names
                    // a revision, so recovery does not go backwards.
                    state.revision = salvage_revision(&String::from_utf8_lossy(&raw));
                    state
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => EstopState::default(),
            Err(error) => {
                ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"path": state_path.display().to_string(), "error": format!("{}", error)})), "Failed to read estop state file; entering fail-closed mode: ");
                fail_closed = true;
                EstopState::fail_closed()
            }
        };
        state.normalize();
        // Never reuse a revision that an earlier process may have handed out.
        state.revision = state.revision.saturating_add(1);

        // Only the fail-closed replacement is written here. A state that was
        // recovered intact is not rewritten at startup: a second process that
        // starts while a daemon is running must not be able to overwrite that
        // daemon's file (it fails on the endpoint only afterwards). The
        // recovered revision is persisted by the next engage or resume.
        let mut durable = true;
        let mut persist_error = None;
        if fail_closed && let Err(error) = persist(&state_path, &state) {
            durable = false;
            persist_error = Some(format!("{error:#}"));
        }

        Ok(Self {
            txn: Mutex::new(()),
            inner: RwLock::new(Inner {
                state,
                durable,
                persist_error,
            }),
            state_path,
            require_otp_to_resume: config.require_otp_to_resume,
            otp,
        })
    }

    pub fn status(&self) -> EstopSnapshot {
        self.inner.read().snapshot()
    }

    /// Engage a level. The new state is live in memory before the state file
    /// is written (the safe direction); a failed write is reported in the
    /// returned snapshot (`durable == false`), not hidden.
    pub fn engage(&self, level: EstopLevel) -> Result<EstopSnapshot> {
        // Validate before taking the lock: a refused request changes nothing.
        let mut next_tools = Vec::new();
        let mut kill_all = false;
        match level {
            EstopLevel::KillAll => kill_all = true,
            EstopLevel::NetworkKill | EstopLevel::DomainBlock(_) => {
                anyhow::bail!(zeroclaw_i18n::get_required_cli_string(
                    "cli-estop-level-not-enforced"
                ));
            }
            EstopLevel::ToolFreeze(tools) => {
                if tools.is_empty() {
                    anyhow::bail!(zeroclaw_i18n::get_required_cli_string(
                        "cli-estop-tool-freeze-needs-tools"
                    ));
                }
                for tool in tools {
                    next_tools.push(normalize_tool_name(&tool)?);
                }
            }
        }

        // One transaction at a time; the state lock below is held only for
        // the in-memory publish, never across file I/O, so tool dispatch is
        // not blocked by a slow disk.
        let _txn = self.txn.lock();
        let mut next = self.inner.read().state.clone();
        if kill_all {
            next.kill_all = true;
        }
        next.frozen_tools.extend(next_tools);
        next.updated_at = Some(now_rfc3339());
        next.revision = next.revision.saturating_add(1);
        next.normalize();

        // Publish first: from this point every gate check observes the stop.
        {
            let mut inner = self.inner.write();
            inner.state = next.clone();
            inner.durable = false;
            inner.persist_error = Some("not yet written to the state file".to_string());
        }

        let outcome = persist(&self.state_path, &next);
        let mut inner = self.inner.write();
        match outcome {
            Ok(()) => {
                inner.durable = true;
                inner.persist_error = None;
            }
            Err(error) => {
                inner.durable = false;
                inner.persist_error = Some(format!("{error:#}"));
            }
        }
        Ok(inner.snapshot())
    }

    /// Resume a selector. Authorization, mutation and commit happen under one
    /// lock. The new state is written to the state file before it is
    /// published in memory, so a failed write leaves the stop in place.
    pub fn resume(
        &self,
        selector: ResumeSelector,
        otp_code: Option<&str>,
    ) -> Result<EstopSnapshot> {
        self.resume_many(vec![selector], otp_code)
    }

    /// Resume several selectors in one transaction: one authorization, one
    /// revision, one state-file write.
    pub fn resume_many(
        &self,
        selectors: Vec<ResumeSelector>,
        otp_code: Option<&str>,
    ) -> Result<EstopSnapshot> {
        // Validate every selector before authorizing: a malformed request must
        // not consume a one-time code.
        let mut prepared = Vec::with_capacity(selectors.len());
        for selector in selectors {
            prepared.push(match selector {
                ResumeSelector::Tools(tools) => ResumeSelector::Tools(
                    tools
                        .iter()
                        .map(|tool| normalize_tool_name(tool))
                        .collect::<Result<Vec<_>>>()?,
                ),
                ResumeSelector::Domains(domains) => ResumeSelector::Domains(
                    domains
                        .iter()
                        .map(|domain| domain.trim().to_ascii_lowercase())
                        .collect(),
                ),
                other => other,
            });
        }

        let _txn = self.txn.lock();
        // A missing state directory fails every write: refuse before the
        // one-time code is consumed.
        if let Some(dir) = state_dir(&self.state_path)
            && let Err(error) = ensure_state_dir_exists(dir)
        {
            return Err(self.resume_not_saved(&error, false));
        }
        self.authorize_resume(otp_code)?;

        let mut next = self.inner.read().state.clone();
        for selector in prepared {
            match selector {
                ResumeSelector::KillAll => next.kill_all = false,
                ResumeSelector::Network => next.network_kill = false,
                ResumeSelector::Domains(domains) => {
                    next.blocked_domains
                        .retain(|existing| !domains.iter().any(|target| target == existing));
                }
                ResumeSelector::Tools(tools) => {
                    next.frozen_tools
                        .retain(|existing| !tools.iter().any(|target| target == existing));
                }
            }
        }
        next.updated_at = Some(now_rfc3339());
        next.revision = next.revision.saturating_add(1);
        next.normalize();

        // Persist before publishing: a failed write leaves the stop in place.
        // The state lock is not held across the write. A file that was
        // replaced but whose directory could not be synced already holds the
        // resumed state, so the stop is lifted in memory too and the snapshot
        // reports it as not durable, instead of leaving memory and file apart.
        let sync_error = match persist_replacing(&self.state_path, &next) {
            Ok(sync_error) => sync_error,
            Err(error) => {
                return Err(self.resume_not_saved(&error, true));
            }
        };
        let mut inner = self.inner.write();
        inner.state = next;
        match sync_error {
            None => {
                inner.durable = true;
                inner.persist_error = None;
            }
            Some(message) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "path": self.state_path.display().to_string(),
                            "error": message,
                        })),
                    "estop state file replaced but its directory could not be synced"
                );
                inner.durable = false;
                inner.persist_error = Some(message);
            }
        }
        Ok(inner.snapshot())
    }

    /// The error for a resume whose state file could not be written. It
    /// carries the cause, so the operator learns it without the daemon log.
    fn resume_not_saved(&self, error: &anyhow::Error, code_spent: bool) -> anyhow::Error {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Fail)
                .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                .with_attrs(::serde_json::json!({
                    "path": self.state_path.display().to_string(),
                    "error": format!("{error:#}"),
                })),
            "estop resume authorized but the state file could not be written"
        );
        let spent = if self.require_otp_to_resume && code_spent {
            "; the one-time code was used, so the next attempt needs a new one"
        } else {
            ""
        };
        anyhow::Error::new(ResumeNotSaved(format!(
            "the emergency-stop state file could not be written ({error:#}), so the stop is \
             still in place{spent}"
        )))
    }

    /// Authorize a resume. The one-time code is consumed before the state
    /// file is written: if the write then fails the stop stays in place and
    /// the operator needs the next code.
    fn authorize_resume(&self, otp_code: Option<&str>) -> Result<()> {
        if !self.require_otp_to_resume {
            return Ok(());
        }
        let denied = |message: &str| anyhow::Error::new(ResumeDenied(message.to_string()));
        let code = otp_code
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::Error::new(OtpRequired(zeroclaw_i18n::get_required_cli_string(
                    "cli-estop-otp-required",
                )))
            })?;
        let validator = self.otp.as_ref().ok_or_else(|| {
            denied(&zeroclaw_i18n::get_required_cli_string(
                "cli-estop-otp-validator-missing",
            ))
        })?;
        match validator.validate_single_use(code) {
            Ok(true) => Ok(()),
            Ok(false) => Err(denied(&zeroclaw_i18n::get_required_cli_string(
                "cli-estop-otp-invalid",
            ))),
            Err(error) => Err(denied(&format!("{error:#}"))),
        }
    }

    /// The state lock is held only to read the decision; the message is
    /// formatted after it is released.
    fn deny_reason(&self, tool: Option<&str>) -> Option<String> {
        let (kill_all, frozen_tool, revision) = {
            let inner = self.inner.read();
            let frozen_tool = tool
                .map(|tool| tool.trim().to_ascii_lowercase())
                .filter(|canonical| inner.state.frozen_tools.contains(canonical));
            (inner.state.kill_all, frozen_tool, inner.state.revision)
        };
        let revision = revision.to_string();
        if kill_all {
            return Some(zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-estop-refused-kill-all",
                &[("revision", &revision)],
            ));
        }
        frozen_tool.map(|tool| {
            zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-estop-refused-tool-frozen",
                &[("tool", &tool), ("revision", &revision)],
            )
        })
    }
}

impl DispatchGate for EstopAuthority {
    fn check_tool(&self, tool_name: &str) -> std::result::Result<(), DispatchDenied> {
        match self.deny_reason(Some(tool_name)) {
            Some(reason) => Err(DispatchDenied::new(reason)),
            None => Ok(()),
        }
    }

    fn check_work(&self, what: &str) -> std::result::Result<(), DispatchDenied> {
        match self.deny_reason(None) {
            Some(reason) => Err(DispatchDenied::new(format!("{what} refused: {reason}"))),
            None => Ok(()),
        }
    }
}

struct SharedGate(Arc<EstopAuthority>);

impl DispatchGate for SharedGate {
    fn check_tool(&self, tool_name: &str) -> std::result::Result<(), DispatchDenied> {
        self.0.check_tool(tool_name)
    }

    fn check_work(&self, what: &str) -> std::result::Result<(), DispatchDenied> {
        self.0.check_work(what)
    }
}

/// The process-wide decision: `Some(authority)` when estop was enabled the
/// first time the process looked, `None` when it was disabled. Set once.
static AUTHORITY: OnceLock<Option<Arc<EstopAuthority>>> = OnceLock::new();

/// The process-wide authority, if estop was enabled at first start.
pub fn global() -> Option<Arc<EstopAuthority>> {
    AUTHORITY.get().and_then(|decided| decided.clone())
}

/// Serializes the process-wide decision, so the gate is installed and
/// `AUTHORITY` is set as one step that no other call can interleave with.
static DECISION: Mutex<()> = Mutex::new(());

/// Create the process-wide authority and install it as the dispatch gate.
///
/// `AUTHORITY` is set only after the gate is installed: if the install fails
/// nothing is decided, so a later call cannot be told that a stop exists that
/// nothing enforces.
fn install_global(
    config: &EstopConfig,
    config_dir: &Path,
    otp: Option<OtpValidator>,
) -> Result<Option<Arc<EstopAuthority>>> {
    let _deciding = DECISION.lock();
    if let Some(decided) = AUTHORITY.get() {
        return Ok(decided.clone());
    }
    let authority = Arc::new(EstopAuthority::new(config, config_dir, otp)?);
    // If another gate already holds the slot, the stop would be reported and
    // never enforced, so the process must not go on.
    if !zeroclaw_api::dispatch_gate::install(Box::new(SharedGate(Arc::clone(&authority)))) {
        anyhow::bail!(
            "another dispatch gate is already installed in this process; \
             an emergency stop would be reported but not enforced"
        );
    }
    let _ = AUTHORITY.set(Some(Arc::clone(&authority)));
    Ok(Some(authority))
}

/// Decide, once per process, whether an emergency-stop authority exists, and
/// install it as the dispatch gate when `security.estop.enabled` is set.
///
/// The first call fixes the answer for the life of the process: later calls
/// (a daemon reload re-enters the daemon) return the same decision and ignore
/// their config. `enabled`, `state_file` and `require_otp_to_resume` therefore
/// change only on restart, and a reload can neither install an authority that
/// was not there nor rebuild the live state from the state file.
///
/// Fails when the authority cannot be created (for example
/// `require_otp_to_resume` without an enrolled OTP secret): a process that
/// cannot honor an enabled emergency stop must not start without one.
pub fn install_for_config(
    config: &zeroclaw_config::schema::Config,
) -> Result<Option<Arc<EstopAuthority>>> {
    if let Some(decided) = AUTHORITY.get() {
        let ignored = estop_settings_a_reload_cannot_change(decided.as_deref(), config);
        if !ignored.is_empty() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"settings": ignored})),
                "the emergency-stop settings in the reloaded config differ from the ones this \
                 process started with and were not applied; they take effect after a restart"
            );
        }
        return Ok(decided.clone());
    }
    if !config.security.estop.enabled {
        let _deciding = DECISION.lock();
        let decided = AUTHORITY.get_or_init(|| None);
        return Ok(decided.clone());
    }
    let config_dir = config
        .config_path
        .parent()
        .context("Config path must have a parent directory")?;
    let otp = if config.security.estop.require_otp_to_resume {
        let store = crate::security::SecretStore::new(config_dir, config.secrets.encrypt);
        Some(
            OtpValidator::from_existing(&config.security.otp, config_dir, &store).context(
                "security.estop.require_otp_to_resume is true, so the emergency stop needs an \
                 enrolled OTP secret: set security.otp.enabled = true and start any zeroclaw \
                 command once to enroll one, or set security.estop.require_otp_to_resume = false",
            )?,
        )
    } else {
        None
    };
    install_global(&config.security.estop, config_dir, otp)
}

/// The emergency-stop settings in `config` that differ from what the process
/// decided at first start. A reload does not apply them; this names them so
/// the operator is told, not left to find out.
fn estop_settings_a_reload_cannot_change(
    decided: Option<&EstopAuthority>,
    config: &zeroclaw_config::schema::Config,
) -> Vec<&'static str> {
    let estop = &config.security.estop;
    let Some(authority) = decided else {
        return if estop.enabled {
            vec!["security.estop.enabled"]
        } else {
            Vec::new()
        };
    };
    if !estop.enabled {
        return vec!["security.estop.enabled"];
    }
    let mut changed = Vec::new();
    let wanted_path = config
        .config_path
        .parent()
        .map(|dir| state_path_for(dir, &estop.state_file));
    if wanted_path.is_some_and(|path| path != authority.state_path) {
        changed.push("security.estop.state_file");
    }
    if estop.require_otp_to_resume != authority.require_otp_to_resume {
        changed.push("security.estop.require_otp_to_resume");
    }
    // The OTP validator keeps the `security.otp` settings it was built with,
    // so a reload does not change how a `resume` code is checked either. Only
    // the settings the validator reads are named: the others (`gated_actions`
    // among them) are not part of checking a `resume` code.
    if let Some(validator) = authority.otp.as_ref() {
        let (wanted, kept) = (&config.security.otp, validator.config());
        if wanted.token_ttl_secs != kept.token_ttl_secs {
            changed.push("security.otp.token_ttl_secs");
        }
        if wanted.cache_valid_secs != kept.cache_valid_secs {
            changed.push("security.otp.cache_valid_secs");
        }
        if wanted.challenge_max_attempts != kept.challenge_max_attempts {
            changed.push("security.otp.challenge_max_attempts");
        }
    }
    changed
}

/// The file the authority keeps its state in: `state_file` resolved against
/// `config_dir`, except that the default name keeps using a state file at the
/// earlier default location while there is none beside `config.toml`, so a
/// stop recorded there is not lost when the default moved.
pub fn state_path_for(config_dir: &Path, state_file: &str) -> PathBuf {
    state_path_with_earlier_default(
        config_dir,
        state_file,
        zeroclaw_config::schema::earlier_default_estop_state_path().as_deref(),
    )
}

fn state_path_with_earlier_default(
    config_dir: &Path,
    state_file: &str,
    earlier_default: Option<&Path>,
) -> PathBuf {
    let resolved = resolve_state_file_path(config_dir, state_file);
    if state_file != zeroclaw_config::schema::DEFAULT_ESTOP_STATE_FILE || may_exist(&resolved) {
        return resolved;
    }
    match earlier_default {
        Some(earlier) if earlier != resolved && may_exist(earlier) => earlier.to_path_buf(),
        _ => resolved,
    }
}

/// Whether a record may be at `path`: false only when it is known to be absent.
/// A path whose existence cannot be told, because the filesystem refused the
/// lookup, counts as present, so the startup read of it fails and the stop starts
/// engaged instead of the record being taken for "never engaged".
fn may_exist(path: &Path) -> bool {
    !matches!(path.try_exists(), Ok(false))
}

pub fn resolve_state_file_path(config_dir: &Path, state_file: &str) -> PathBuf {
    let expanded = shellexpand::tilde(state_file).into_owned();
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        path
    } else {
        config_dir.join(path)
    }
}

/// Write the state atomically and durably: temp file, `fsync`, rename, then
/// `fsync` of the directory where the platform allows it.
fn persist(state_path: &Path, state: &EstopState) -> Result<()> {
    match persist_replacing(state_path, state)? {
        None => Ok(()),
        Some(sync_error) => Err(anyhow::Error::msg(sync_error)),
    }
}

/// [`persist`], but a failure of the final directory `fsync` is returned as
/// `Ok(Some(message))`: by then the file already holds the new state, so the
/// caller can tell "not written" from "written, not yet known to survive a
/// crash". `Err` always means the file was not replaced.
///
/// The directory that holds the state file must already exist. It is not
/// created here: only the directory that holds the file is synced, so the
/// entry of a directory created by this write could still be lost in a crash
/// after the write was reported durable, and a start with no state file
/// starts with nothing engaged.
fn persist_replacing(state_path: &Path, state: &EstopState) -> Result<Option<String>> {
    let parent = state_dir(state_path);
    if let Some(parent) = parent {
        ensure_state_dir_exists(parent)?;
    }

    let body = serde_json::to_string_pretty(state).context("Failed to serialize estop state")?;
    let temp_path = state_path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));

    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp_path).with_context(|| {
        format!(
            "Failed to create temporary estop state file {}",
            temp_path.display()
        )
    })?;
    let written = file
        .write_all(body.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| {
            format!(
                "Failed to write temporary estop state file {}",
                temp_path.display()
            )
        });
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    if let Err(error) = fs::rename(&temp_path, state_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error).with_context(|| {
            format!(
                "Failed to atomically replace estop state file {}",
                state_path.display()
            )
        });
    }

    #[cfg(unix)]
    if let Some(parent) = parent
        && let Err(error) = fs::File::open(parent).and_then(|dir| dir.sync_all())
    {
        return Ok(Some(format!(
            "Failed to sync estop state dir {}: {error}",
            parent.display()
        )));
    }

    Ok(None)
}

/// The directory that holds the state file, when the path names one.
fn state_dir(state_path: &Path) -> Option<&Path> {
    state_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

/// Refuse to write into a directory that does not exist: see
/// [`persist_replacing`].
fn ensure_state_dir_exists(dir: &Path) -> Result<()> {
    match fs::metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => anyhow::bail!("estop state dir {} is not a directory", dir.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
            "estop state dir {} does not exist; create it so the stop can be recorded durably",
            dir.display()
        ),
        Err(error) => Err(error)
            .with_context(|| format!("Failed to inspect estop state dir {}", dir.display())),
    }
}

/// A scope list that the requested level does not take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MisplacedScope {
    /// Tool names given with a level other than `tool-freeze`.
    Tools,
    /// Domain patterns given with a level other than `domain-block`.
    Domains,
}

/// Which scope list, if any, the requested engage level does not take: tool
/// names belong to `tool-freeze` and domain patterns to `domain-block`.
/// Silently dropping the list would engage a different stop than the one
/// asked for. The CLI and the daemon both ask this one question; an unknown
/// level is not judged here, the caller rejects it separately.
pub fn misplaced_scope(
    level: &str,
    tools: &[String],
    domains: &[String],
) -> Option<MisplacedScope> {
    if !matches!(
        level,
        "kill-all" | "network-kill" | "domain-block" | "tool-freeze"
    ) {
        return None;
    }
    if !tools.is_empty() && level != "tool-freeze" {
        return Some(MisplacedScope::Tools);
    }
    if !domains.is_empty() && level != "domain-block" {
        return Some(MisplacedScope::Domains);
    }
    None
}

/// Tool names are matched case-insensitively against the registry's canonical
/// names; the gate lowercases the called name the same way.
fn normalize_tool_name(raw: &str) -> Result<String> {
    let value = raw.trim().to_ascii_lowercase();
    if value.is_empty() {
        anyhow::bail!(zeroclaw_i18n::get_required_cli_string(
            "cli-estop-tool-name-empty"
        ));
    }
    if !value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        anyhow::bail!(zeroclaw_i18n::get_required_cli_string_with_args(
            "cli-estop-tool-name-invalid",
            &[("name", raw)],
        ));
    }
    Ok(value)
}

/// The `revision` an unparsable state file still names, or `0` when it names
/// none. A file that is valid JSON with one wrongly typed field is read as
/// loose JSON; a truncated or half-edited one is scanned for the first
/// `"revision": <digits>` its text still holds. The caller passes the file
/// decoded leniently, so one stray byte does not discard the numbering.
fn salvage_revision(raw: &str) -> u64 {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        return value
            .get("revision")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
    }
    const KEY: &str = "\"revision\"";
    let mut rest = raw;
    while let Some((_, after_key)) = rest.split_once(KEY) {
        rest = after_key;
        let after = rest.trim_start();
        if let Some(number) = after.strip_prefix(':') {
            let digits: String = number
                .trim_start()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(revision) = digits.parse::<u64>() {
                return revision;
            }
        }
    }
    0
}

fn dedup_sort(values: &[String]) -> Vec<String> {
    let mut deduped = values
        .iter()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>();
    deduped.sort_unstable();
    deduped.dedup();
    deduped
}

fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs as i64, 0)
        .unwrap_or(chrono::DateTime::<chrono::Utc>::UNIX_EPOCH)
        .to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::SecretStore;
    use tempfile::tempdir;
    use zeroclaw_config::schema::OtpConfig;

    fn estop_config(path: &Path) -> EstopConfig {
        EstopConfig {
            enabled: true,
            state_file: path.display().to_string(),
            require_otp_to_resume: false,
        }
    }

    fn otp_validator(dir: &Path) -> OtpValidator {
        let otp_cfg = OtpConfig {
            enabled: true,
            ..OtpConfig::default()
        };
        let store = SecretStore::new(dir, true);
        OtpValidator::from_config(&otp_cfg, dir, &store).unwrap().0
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    #[test]
    fn a_reload_names_the_estop_settings_it_cannot_apply() {
        let dir = tempdir().unwrap();
        let state = dir.path().join("estop-state.json");
        let authority = EstopAuthority::new(&estop_config(&state), dir.path(), None).unwrap();
        let config_with = |estop: EstopConfig| {
            let mut config = zeroclaw_config::schema::Config {
                config_path: dir.path().join("config.toml"),
                ..Default::default()
            };
            config.security.estop = estop;
            config
        };

        assert!(
            estop_settings_a_reload_cannot_change(
                Some(&authority),
                &config_with(estop_config(&state))
            )
            .is_empty(),
            "the settings the process started with are not a change"
        );
        let mut turned_off = estop_config(&state);
        turned_off.enabled = false;
        assert_eq!(
            estop_settings_a_reload_cannot_change(Some(&authority), &config_with(turned_off)),
            vec!["security.estop.enabled"]
        );
        let moved = estop_config(&dir.path().join("elsewhere.json"));
        assert_eq!(
            estop_settings_a_reload_cannot_change(Some(&authority), &config_with(moved)),
            vec!["security.estop.state_file"]
        );
        let mut needs_code = estop_config(&state);
        needs_code.require_otp_to_resume = true;
        assert_eq!(
            estop_settings_a_reload_cannot_change(Some(&authority), &config_with(needs_code)),
            vec!["security.estop.require_otp_to_resume"]
        );

        // A process that started with the stop off cannot grow one on a reload.
        assert_eq!(
            estop_settings_a_reload_cannot_change(None, &config_with(estop_config(&state))),
            vec!["security.estop.enabled"]
        );
        let mut still_off = estop_config(&state);
        still_off.enabled = false;
        assert!(estop_settings_a_reload_cannot_change(None, &config_with(still_off)).is_empty());

        // With a code required, the OTP settings the validator was built with
        // are fixed too.
        let mut with_code = estop_config(&state);
        with_code.require_otp_to_resume = true;
        let otp_authority =
            EstopAuthority::new(&with_code, dir.path(), Some(otp_validator(dir.path()))).unwrap();
        let config_with_otp = |otp: OtpConfig| {
            let mut config = config_with(with_code.clone());
            config.security.otp = otp;
            config
        };
        let started_with = OtpConfig {
            enabled: true,
            ..OtpConfig::default()
        };
        assert!(
            estop_settings_a_reload_cannot_change(
                Some(&otp_authority),
                &config_with_otp(started_with.clone())
            )
            .is_empty(),
            "the OTP settings the validator was built with are not a change"
        );
        let more_attempts = OtpConfig {
            challenge_max_attempts: started_with.challenge_max_attempts + 1,
            ..started_with.clone()
        };
        assert_eq!(
            estop_settings_a_reload_cannot_change(
                Some(&otp_authority),
                &config_with_otp(more_attempts)
            ),
            vec!["security.otp.challenge_max_attempts"]
        );
        // A setting the validator does not read is not a change to the stop.
        let other_gated_actions = OtpConfig {
            gated_actions: vec!["browser".to_string()],
            ..started_with
        };
        assert!(
            estop_settings_a_reload_cannot_change(
                Some(&otp_authority),
                &config_with_otp(other_gated_actions)
            )
            .is_empty(),
            "gated_actions is not read when a resume code is checked"
        );
    }

    #[test]
    fn engage_freezes_tools_and_resume_unfreezes() {
        let dir = tempdir().unwrap();
        let cfg = estop_config(&dir.path().join("estop-state.json"));
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();

        authority
            .engage(EstopLevel::ToolFreeze(vec!["Shell".into()]))
            .unwrap();
        assert!(authority.check_tool("shell").is_err());
        assert!(authority.check_tool("SHELL").is_err());
        assert!(authority.check_tool("file_read").is_ok());
        assert!(authority.check_work("cron shell job").is_ok());

        authority
            .resume(ResumeSelector::Tools(vec!["shell".into()]), None)
            .unwrap();
        assert!(authority.check_tool("shell").is_ok());
    }

    #[test]
    fn kill_all_denies_every_tool_and_non_tool_work() {
        let dir = tempdir().unwrap();
        let cfg = estop_config(&dir.path().join("estop-state.json"));
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();

        authority.engage(EstopLevel::KillAll).unwrap();
        assert!(authority.check_tool("anything").is_err());
        assert!(authority.check_work("cron shell job").is_err());

        authority.resume(ResumeSelector::KillAll, None).unwrap();
        assert!(authority.check_tool("anything").is_ok());
    }

    #[test]
    fn unenforced_levels_are_refused() {
        let dir = tempdir().unwrap();
        let cfg = estop_config(&dir.path().join("estop-state.json"));
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();

        assert!(authority.engage(EstopLevel::NetworkKill).is_err());
        assert!(
            authority
                .engage(EstopLevel::DomainBlock(vec!["*.chase.com".into()]))
                .is_err()
        );
        assert!(!authority.status().state.is_engaged());
        assert_eq!(authority.status().revision, 1);
    }

    #[test]
    fn revision_is_monotonic_and_survives_restart() {
        let dir = tempdir().unwrap();
        let cfg = estop_config(&dir.path().join("estop-state.json"));

        let first = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let r0 = first.status().revision;
        let r1 = first.engage(EstopLevel::KillAll).unwrap().revision;
        let r2 = first
            .resume(ResumeSelector::KillAll, None)
            .unwrap()
            .revision;
        let r3 = first.engage(EstopLevel::KillAll).unwrap().revision;
        assert!(r0 < r1 && r1 < r2 && r2 < r3);
        drop(first);

        let second = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert!(second.status().state.kill_all, "engage survives restart");
        assert!(second.status().revision > r3);
        assert!(second.check_tool("shell").is_err());
    }

    /// A start does not write the state file, so two starts with no engage or
    /// resume between them hand out the same number, for the same contents;
    /// the next transaction persists a number above both.
    #[test]
    fn restarts_that_change_nothing_hand_out_the_same_number_for_the_same_contents() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let cfg = estop_config(&state_path);
        let first = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let engaged = first.engage(EstopLevel::KillAll).unwrap();
        assert!(engaged.durable);
        drop(first);
        let before = fs::read(&state_path).unwrap();

        let second = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let second_status = second.status();
        assert!(second_status.durable, "{:?}", second_status.persist_error);
        assert!(second_status.revision > engaged.revision);
        drop(second);
        assert_eq!(
            fs::read(&state_path).unwrap(),
            before,
            "a start must not rewrite a state file it recovered intact"
        );

        let third = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let third_status = third.status();
        assert_eq!(third_status.revision, second_status.revision);
        assert_eq!(third_status.state, second_status.state);

        // The next transaction persists a number above all of them.
        let resumed = third.resume(ResumeSelector::KillAll, None).unwrap();
        assert!(resumed.revision > third_status.revision);
        let on_disk: EstopState =
            serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(on_disk.revision, resumed.revision);
    }

    /// An engage whose write fails is live and acknowledged as not durable;
    /// a restart recovers from the file, which never held it. The revision
    /// the engage returned is then free to be reused, which is what
    /// `durable == false` tells the client: that number is local to the
    /// process that handed it out.
    #[test]
    fn an_engage_that_could_not_be_saved_is_not_durable_and_is_lost_on_restart() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let cfg = estop_config(&state_path);
        let first = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let before = first
            .engage(EstopLevel::ToolFreeze(vec!["shell".into()]))
            .unwrap();
        assert!(before.durable);

        // Make the file unwritable: a directory sits where `rename` lands.
        let saved = fs::read(&state_path).unwrap();
        fs::remove_file(&state_path).unwrap();
        fs::create_dir(&state_path).unwrap();
        let lost = first.engage(EstopLevel::KillAll).unwrap();
        assert!(lost.state.kill_all, "the engage is live in memory");
        assert!(!lost.durable, "and acknowledged as not restart-safe");
        assert!(lost.persist_error.is_some());
        assert!(lost.revision > before.revision);
        drop(first);

        // The operator fixes the path; the file still holds the older state.
        fs::remove_dir(&state_path).unwrap();
        fs::write(&state_path, saved).unwrap();
        let restarted = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let status = restarted.status();
        assert!(!status.state.kill_all, "the unsaved engage did not survive");
        assert!(status.durable, "{:?}", status.persist_error);
        assert!(
            status.revision > before.revision,
            "recovery stays above the last durable revision"
        );
        // The number the lost engage returned is free again: the client was
        // told so by `durable == false`.
        assert_eq!(status.revision, lost.revision);
        drop(restarted);

        // The restart did not write, so the next start hands out the same
        // number for the same contents.
        let again = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert_eq!(again.status().revision, status.revision);
        assert_eq!(again.status().state, status.state);
    }

    /// A write that failed is not lost for good: the stop it engaged is live in
    /// memory, so the next transaction whose write succeeds saves it too, is
    /// acknowledged as durable again, and a restart then recovers both.
    #[test]
    fn a_write_that_failed_is_covered_by_the_next_one_that_succeeds() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let cfg = estop_config(&state_path);
        let first = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let before = first
            .engage(EstopLevel::ToolFreeze(vec!["shell".into()]))
            .unwrap();
        assert!(before.durable);

        fs::remove_file(&state_path).unwrap();
        fs::create_dir(&state_path).unwrap();
        let lost = first.engage(EstopLevel::KillAll).unwrap();
        assert!(!lost.durable && lost.state.kill_all);

        fs::remove_dir(&state_path).unwrap();
        let saved = first
            .engage(EstopLevel::ToolFreeze(vec!["file_write".into()]))
            .unwrap();
        assert!(saved.durable, "{:?}", saved.persist_error);
        assert!(saved.persist_error.is_none());
        assert!(saved.revision > lost.revision);
        let on_disk: EstopState =
            serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert!(
            on_disk.kill_all,
            "the engage whose own write failed is saved by the next one"
        );
        assert_eq!(on_disk.revision, saved.revision);
        drop(first);

        let restarted = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let status = restarted.status();
        assert!(status.state.kill_all, "the stop survives the restart");
        assert_eq!(
            status.state.frozen_tools,
            vec!["file_write".to_string(), "shell".to_string()]
        );
        assert!(status.revision > saved.revision);
    }

    /// The start that replaces an unparsable file writes the replacement with
    /// the number it hands out, so the next start hands out one more for the
    /// same contents; from then on starts that change nothing share a number.
    #[test]
    fn a_start_that_replaces_an_unparsable_file_is_followed_by_a_higher_number() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let cfg = estop_config(&state_path);
        fs::write(&state_path, r#"{"kill_all": "yes", "revision": 41}"#).unwrap();

        let first = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let first_status = first.status();
        assert_eq!(first_status.revision, 42);
        assert!(first_status.durable, "{:?}", first_status.persist_error);
        drop(first);
        let written: EstopState =
            serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(written.revision, 42, "the replacement carries its number");

        let second = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let second_status = second.status();
        assert_eq!(second_status.revision, 43);
        assert_eq!(second_status.state.kill_all, first_status.state.kill_all);
        assert_eq!(
            second_status.state.frozen_tools,
            first_status.state.frozen_tools
        );
        drop(second);

        let third = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert_eq!(
            third.status().revision,
            43,
            "a start that recovered the file intact does not write it"
        );
    }

    /// A file that no longer parses still says how far the numbering got;
    /// recovery continues from it instead of starting over.
    #[test]
    fn an_unparsable_state_file_keeps_its_revision_when_it_names_one() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(&state_path, r#"{"kill_all": "yes", "revision": 41}"#).unwrap();
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        let status = authority.status();
        assert!(status.state.kill_all, "an unparsable file fails closed");
        assert_eq!(status.revision, 42);
    }

    /// A truncated file (a half-saved edit) still names its revision in text.
    #[test]
    fn a_truncated_state_file_keeps_its_revision() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(
            &state_path,
            r#"{"kill_all": true, "revision":  41, "frozen_tools": ["sh"#,
        )
        .unwrap();
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        let status = authority.status();
        assert!(status.state.kill_all, "an unparsable file fails closed");
        assert_eq!(status.revision, 42);
    }

    /// One stray non-UTF-8 byte makes the file unparsable but does not hide
    /// the revision it carries.
    #[test]
    fn a_state_file_with_a_stray_byte_keeps_its_revision() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(&state_path, b"{\"revision\": 41, \"updated_at\": \"\xff\"}").unwrap();
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        let status = authority.status();
        assert!(status.state.kill_all, "an unparsable file fails closed");
        assert_eq!(status.revision, 42);
    }

    #[test]
    fn salvage_revision_reads_only_a_number_that_follows_the_key() {
        assert_eq!(salvage_revision(r#"{"revision": 7}"#), 7);
        assert_eq!(salvage_revision(r#"{"revision": "7"}"#), 0);
        assert_eq!(salvage_revision(r#"{"revision": -7}"#), 0);
        assert_eq!(
            salvage_revision(r#"{"note": "revision", "revision" : 9, "x""#),
            9
        );
        assert_eq!(salvage_revision("{not json"), 0);
    }

    #[test]
    fn corrupted_state_defaults_to_fail_closed_kill_all() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(&state_path, "{not-valid-json").unwrap();
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert!(authority.status().state.kill_all);
        assert!(authority.check_tool("shell").is_err());
    }

    #[test]
    fn a_tool_whose_name_has_other_characters_cannot_be_frozen_by_name() {
        // Gateway node tools are named `node:<id>:<capability>`: the name is
        // refused, nothing is frozen, and `kill-all` is what covers them.
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        let error = authority
            .engage(EstopLevel::ToolFreeze(vec!["node:lab:camera".into()]))
            .expect_err("a name outside letters, digits, `_` and `-` is refused");
        assert!(
            error.to_string().contains("invalid characters"),
            "{error:#}"
        );
        assert!(authority.check_tool("node:lab:camera").is_ok());
        assert!(authority.status().state.frozen_tools.is_empty());

        authority.engage(EstopLevel::KillAll).unwrap();
        assert!(authority.check_tool("node:lab:camera").is_err());
    }

    #[test]
    fn a_hand_edited_state_file_with_mixed_case_names_still_freezes_the_tool() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(
            &state_path,
            r#"{"frozen_tools": [" Shell ", "FILE_WRITE"]}"#,
        )
        .unwrap();
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        assert!(authority.check_tool("shell").is_err());
        assert!(authority.check_tool("file_write").is_err());
        assert!(authority.check_tool("memory_recall").is_ok());
        assert_eq!(
            authority.status().state.frozen_tools,
            vec!["file_write".to_string(), "shell".to_string()]
        );
    }

    #[test]
    fn unreadable_state_path_fails_closed_not_open() {
        let dir = tempdir().unwrap();
        // A directory where the state file should be: reading it is an I/O
        // error that is not `NotFound`.
        let state_path = dir.path().join("estop-state.json");
        fs::create_dir(&state_path).unwrap();
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert!(authority.status().state.kill_all);
        let status = authority.status();
        assert!(
            !status.durable && status.persist_error.is_some(),
            "the replacement state could not be saved, and the snapshot says so"
        );
        assert_eq!(
            status.revision, 1,
            "a file that cannot be read gives no number to continue from"
        );
    }

    #[test]
    fn missing_state_file_means_never_engaged() {
        let dir = tempdir().unwrap();
        let cfg = estop_config(&dir.path().join("absent.json"));
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert!(!authority.status().state.is_engaged());
    }

    /// The documented exception to "a durable revision is in the file": with
    /// no file nothing is recovered and nothing is written, so the next such
    /// start counts from the same number.
    #[test]
    fn a_start_with_no_state_file_writes_nothing_and_counts_from_one() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("absent.json");
        let cfg = estop_config(&state_path);

        let first = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert_eq!(first.status().revision, 1);
        assert!(!state_path.exists(), "no recovery, so no write");
        drop(first);
        let second = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert_eq!(second.status().revision, 1);
    }

    /// A hand-edited file at the top of the range: the counter saturates, so
    /// states share the last number. Engage still applies.
    #[test]
    fn a_saturated_revision_still_lets_the_stop_engage() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(&state_path, format!(r#"{{"revision": {}}}"#, u64::MAX)).unwrap();
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        let engaged = authority.engage(EstopLevel::KillAll).unwrap();
        assert!(engaged.state.kill_all);
        assert_eq!(engaged.revision, u64::MAX);
        assert!(authority.check_tool("shell").is_err());
    }

    /// At the top of the range the states after it share the last number: the
    /// counter does not wrap to a number already handed out.
    #[test]
    fn a_saturated_revision_is_shared_by_the_states_after_it() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(&state_path, format!(r#"{{"revision": {}}}"#, u64::MAX)).unwrap();
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        let engaged = authority.engage(EstopLevel::KillAll).unwrap();
        let resumed = authority.resume(ResumeSelector::KillAll, None).unwrap();
        assert_eq!(engaged.revision, u64::MAX);
        assert_eq!(resumed.revision, u64::MAX);
        assert!(!resumed.state.kill_all);
    }

    #[test]
    fn legacy_unenforced_fields_are_kept_reported_and_clearable() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        fs::write(
            &state_path,
            r#"{"network_kill":true,"blocked_domains":["*.paypal.com"]}"#,
        )
        .unwrap();
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();

        let status = authority.status();
        assert!(status.state.has_unenforced());
        assert!(!status.state.kill_all && status.state.frozen_tools.is_empty());
        assert!(authority.check_tool("shell").is_ok());

        authority.resume(ResumeSelector::Network, None).unwrap();
        authority
            .resume(ResumeSelector::Domains(vec!["*.paypal.com".into()]), None)
            .unwrap();
        assert!(!authority.status().state.has_unenforced());
    }

    #[test]
    fn engage_reports_non_durable_state_instead_of_failing_open() {
        let dir = tempdir().unwrap();
        // The state file path is a directory: `rename` onto it fails.
        let state_path = dir.path().join("blocked");
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        fs::create_dir(&state_path).unwrap();

        let snapshot = authority.engage(EstopLevel::KillAll).unwrap();
        assert!(!snapshot.durable);
        assert!(snapshot.persist_error.is_some());
        assert!(
            authority.check_tool("shell").is_err(),
            "engage is live in memory even when it could not be persisted"
        );
    }

    /// The state file's directory does not exist: the write does not create
    /// it, because the new directory's own entry is not synced and could be
    /// lost in a crash after the stop was reported durable. The stop is live
    /// and reported not durable; once the directory exists, the next engage
    /// is recorded durably and a restart recovers it.
    #[test]
    fn an_engage_into_a_missing_state_dir_is_live_and_not_durable() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("missing");
        let state_path = state_dir.join("estop-state.json");
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();

        let snapshot = authority.engage(EstopLevel::KillAll).unwrap();
        assert!(snapshot.state.kill_all);
        assert!(!snapshot.durable);
        let error = snapshot.persist_error.expect("the reason is reported");
        assert!(error.contains("does not exist"), "{error}");
        assert!(authority.check_tool("shell").is_err());
        assert!(!state_dir.exists(), "the directory is not created");

        fs::create_dir(&state_dir).unwrap();
        let saved = authority
            .engage(EstopLevel::ToolFreeze(vec!["shell".into()]))
            .unwrap();
        assert!(saved.durable, "{:?}", saved.persist_error);
        let restarted = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        assert!(restarted.status().state.kill_all);
    }

    /// A resume whose state file directory is gone is refused, the stop
    /// stays in place, and the directory is not created again.
    #[test]
    fn a_resume_into_a_missing_state_dir_is_refused() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        let state_path = state_dir.join("estop-state.json");
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let engaged = authority.engage(EstopLevel::KillAll).unwrap();
        assert!(engaged.durable, "{:?}", engaged.persist_error);

        fs::remove_dir_all(&state_dir).unwrap();
        let refused = authority
            .resume(ResumeSelector::KillAll, None)
            .expect_err("a resume into a missing directory is refused");
        assert!(refused.is::<ResumeNotSaved>(), "{refused:#}");
        assert!(
            format!("{refused:#}").contains("does not exist"),
            "the refusal names the cause: {refused:#}"
        );
        assert!(authority.check_tool("shell").is_err());
        assert_eq!(authority.status().revision, engaged.revision);
        assert!(!state_dir.exists(), "the directory is not created");
    }

    /// The missing directory is found before the one-time code is checked,
    /// so the code is not spent and works once the directory exists.
    #[test]
    fn a_resume_into_a_missing_state_dir_does_not_spend_the_code() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let state_path = state_dir.join("estop-state.json");
        let mut cfg = estop_config(&state_path);
        cfg.require_otp_to_resume = true;
        let validator = otp_validator(dir.path());
        let code = validator.code_for_timestamp(now_secs());
        let authority = EstopAuthority::new(&cfg, dir.path(), Some(validator)).unwrap();
        authority.engage(EstopLevel::KillAll).unwrap();

        let refused = authority
            .resume(ResumeSelector::KillAll, Some(&code))
            .expect_err("a resume into a missing directory is refused");
        assert!(
            !format!("{refused:#}").contains("one-time code was used"),
            "{refused:#}"
        );

        fs::create_dir(&state_dir).unwrap();
        let resumed = authority
            .resume(ResumeSelector::KillAll, Some(&code))
            .expect("the code was not spent by the refused attempt");
        assert!(!resumed.state.kill_all);
        assert!(resumed.durable, "{:?}", resumed.persist_error);
    }

    #[test]
    fn the_default_state_file_keeps_a_stop_recorded_at_the_earlier_default() {
        let config_dir = tempdir().unwrap();
        let earlier_dir = tempdir().unwrap();
        let earlier = earlier_dir.path().join("estop-state.json");
        let default_name = zeroclaw_config::schema::DEFAULT_ESTOP_STATE_FILE;
        let beside_config = config_dir.path().join(default_name);

        // Nothing recorded anywhere: the file beside config.toml.
        assert_eq!(
            state_path_with_earlier_default(config_dir.path(), default_name, Some(&earlier)),
            beside_config
        );
        // A stop recorded at the earlier default is kept there.
        fs::write(&earlier, "{}").unwrap();
        assert_eq!(
            state_path_with_earlier_default(config_dir.path(), default_name, Some(&earlier)),
            earlier
        );
        // Once a file exists beside config.toml, it wins.
        fs::write(&beside_config, "{}").unwrap();
        assert_eq!(
            state_path_with_earlier_default(config_dir.path(), default_name, Some(&earlier)),
            beside_config
        );
        // A configured path is never redirected.
        let configured = config_dir.path().join("elsewhere.json");
        assert_eq!(
            state_path_with_earlier_default(
                config_dir.path(),
                &configured.display().to_string(),
                Some(&earlier)
            ),
            configured
        );
    }

    /// A record whose existence cannot be told is not taken for an absent one: the
    /// path is kept, so the startup read of it fails and the stop starts engaged.
    /// A path with an interior NUL stands for a lookup the filesystem refuses, the
    /// same on every platform.
    #[test]
    fn an_earlier_default_that_cannot_be_looked_up_is_kept_not_skipped() {
        let config_dir = tempdir().unwrap();
        let default_name = zeroclaw_config::schema::DEFAULT_ESTOP_STATE_FILE;
        let unknown = Path::new("earlier\0estop-state.json");
        assert!(
            unknown.try_exists().is_err(),
            "the fixture must be a lookup that fails, not one that finds nothing"
        );

        let chosen =
            state_path_with_earlier_default(config_dir.path(), default_name, Some(unknown));
        assert_eq!(chosen, unknown, "an unknown record is kept as the path");
        assert_ne!(
            fs::read(&chosen).unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
            "reading it must fail in a way that starts the stop engaged"
        );

        // A record known to be absent is still skipped.
        let absent = config_dir
            .path()
            .join("no-such-dir")
            .join("estop-state.json");
        assert_eq!(
            state_path_with_earlier_default(config_dir.path(), default_name, Some(&absent)),
            config_dir.path().join(default_name)
        );
    }

    #[test]
    fn failed_resume_persist_leaves_the_stop_in_place() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        let engaged = authority.engage(EstopLevel::KillAll).unwrap();

        fs::remove_file(&state_path).unwrap();
        fs::create_dir(&state_path).unwrap();
        assert!(authority.resume(ResumeSelector::KillAll, None).is_err());
        assert!(authority.check_tool("shell").is_err());
        assert_eq!(
            authority.status().revision,
            engaged.revision,
            "a resume that was not saved publishes no revision"
        );
    }

    /// The file is replaced but its directory cannot be opened to sync: the
    /// file already says "resumed", so memory must say so too, and the
    /// snapshot must report that it is not known to be durable.
    #[cfg(unix)]
    #[test]
    fn a_resume_whose_directory_sync_fails_is_applied_and_reported_not_durable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        let state_path = state_dir.join("estop-state.json");
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();
        authority.engage(EstopLevel::KillAll).unwrap();

        // Write and search permission without read: `rename` works, opening
        // the directory to sync it does not (unless the test runs as root).
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o300)).unwrap();
        let can_open = fs::File::open(&state_dir).is_ok();
        let result = if can_open {
            None
        } else {
            Some(authority.resume(ResumeSelector::KillAll, None))
        };
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let Some(result) = result else {
            return;
        };

        let snapshot = result.expect("the file was replaced, so the resume applies");
        assert!(!snapshot.state.kill_all);
        assert!(!snapshot.durable);
        assert!(snapshot.persist_error.is_some());
        assert!(authority.check_tool("shell").is_ok());
        let on_disk: EstopState =
            serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert!(!on_disk.kill_all, "memory and file must agree");
    }

    /// The same for an engage: the file is replaced but its directory cannot
    /// be opened to sync, so the stop is live and the file holds it, and the
    /// snapshot still reports that it is not known to be durable.
    #[cfg(unix)]
    #[test]
    fn an_engage_whose_directory_sync_fails_is_applied_and_reported_not_durable() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir(&state_dir).unwrap();
        let state_path = state_dir.join("estop-state.json");
        let cfg = estop_config(&state_path);
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();

        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o300)).unwrap();
        let can_open = fs::File::open(&state_dir).is_ok();
        let result = if can_open {
            None
        } else {
            Some(authority.engage(EstopLevel::KillAll))
        };
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let Some(result) = result else {
            return;
        };

        let snapshot = result.expect("an engage always applies in memory");
        assert!(snapshot.state.kill_all);
        assert!(!snapshot.durable);
        assert!(snapshot.persist_error.is_some());
        assert!(authority.check_tool("shell").is_err());
        let on_disk: EstopState =
            serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert!(
            on_disk.kill_all,
            "the file was replaced, so it holds the stop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn state_file_is_private_and_leaves_no_temporary_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();

        authority.engage(EstopLevel::KillAll).unwrap();
        authority.resume(ResumeSelector::KillAll, None).unwrap();

        let mode = fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the state file must not be readable by others");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "estop-state.json")
            .collect();
        assert!(
            leftovers.is_empty(),
            "temporary files left behind: {leftovers:?}"
        );
    }

    #[test]
    fn concurrent_engage_and_resume_keep_memory_and_file_in_step() {
        const THREADS: usize = 8;
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let authority = EstopAuthority::new(&estop_config(&state_path), dir.path(), None).unwrap();
        let start = authority.status().revision;

        let revisions: Vec<u64> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|i| {
                    let authority = &authority;
                    scope.spawn(move || {
                        let tool = format!("tool_{i}");
                        let engaged = authority
                            .engage(EstopLevel::ToolFreeze(vec![tool.clone()]))
                            .unwrap();
                        assert!(engaged.durable, "{:?}", engaged.persist_error);
                        let resumed = authority
                            .resume(ResumeSelector::Tools(vec![tool]), None)
                            .unwrap();
                        vec![engaged.revision, resumed.revision]
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap())
                .collect()
        });

        // Every transaction got its own revision, with no gaps or repeats.
        let mut sorted = revisions.clone();
        sorted.sort_unstable();
        let expected: Vec<u64> = (start + 1..=start + 2 * THREADS as u64).collect();
        assert_eq!(sorted, expected, "revisions must be unique and contiguous");

        // Memory and the state file agree on the final state.
        let status = authority.status();
        assert_eq!(status.revision, start + 2 * THREADS as u64);
        assert!(status.state.frozen_tools.is_empty());
        let on_disk: EstopState =
            serde_json::from_str(&fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(on_disk.revision, status.revision);
        assert_eq!(on_disk.frozen_tools, status.state.frozen_tools);
    }

    #[test]
    fn scope_lists_belong_to_their_own_level() {
        let tools = vec!["shell".to_string()];
        let domains = vec!["x.com".to_string()];
        let none: Vec<String> = Vec::new();

        for level in ["kill-all", "network-kill", "domain-block"] {
            assert_eq!(
                misplaced_scope(level, &tools, &none),
                Some(MisplacedScope::Tools),
                "{level} must not take tools"
            );
        }
        for level in ["kill-all", "network-kill", "tool-freeze"] {
            assert_eq!(
                misplaced_scope(level, &none, &domains),
                Some(MisplacedScope::Domains),
                "{level} must not take domains"
            );
        }
        assert_eq!(misplaced_scope("tool-freeze", &tools, &none), None);
        assert_eq!(misplaced_scope("domain-block", &none, &domains), None);
        assert_eq!(misplaced_scope("kill-all", &none, &none), None);
        // An unknown level is rejected by the caller, not mistaken for a scope error.
        assert_eq!(misplaced_scope("bogus", &tools, &domains), None);
    }

    #[test]
    fn new_requires_a_validator_when_otp_is_required() {
        let dir = tempdir().unwrap();
        let mut cfg = estop_config(&dir.path().join("estop-state.json"));
        cfg.require_otp_to_resume = true;
        let error = EstopAuthority::new(&cfg, dir.path(), None).unwrap_err();
        assert!(error.to_string().contains("no OTP secret is enrolled"));
        assert!(
            !crate::security::otp::secret_file_path(dir.path()).exists(),
            "the authority must not mint an OTP secret"
        );
    }

    #[test]
    fn resume_requires_valid_otp_when_enabled() {
        let dir = tempdir().unwrap();
        let mut cfg = estop_config(&dir.path().join("estop-state.json"));
        cfg.require_otp_to_resume = true;
        let authority =
            EstopAuthority::new(&cfg, dir.path(), Some(otp_validator(dir.path()))).unwrap();
        authority.engage(EstopLevel::KillAll).unwrap();

        let error = authority
            .resume(ResumeSelector::KillAll, None)
            .expect_err("resume should require OTP");
        assert!(error.to_string().contains("OTP code is required"));
        assert!(authority.status().state.kill_all);
    }

    #[test]
    fn a_resume_with_no_code_asks_for_one_and_never_counts_as_a_failed_attempt() {
        let dir = tempdir().unwrap();
        let mut cfg = estop_config(&dir.path().join("estop-state.json"));
        cfg.require_otp_to_resume = true;
        let validator = otp_validator(dir.path());
        let code = validator.code_for_timestamp(now_secs());
        let authority = EstopAuthority::new(&cfg, dir.path(), Some(validator)).unwrap();
        authority.engage(EstopLevel::KillAll).unwrap();

        // More refusals than the lockout allows wrong codes.
        for missing in [None, Some(""), Some("   "), None, None, None] {
            let error = authority
                .resume(ResumeSelector::KillAll, missing)
                .expect_err("a resume with no code is refused");
            assert!(error.is::<OtpRequired>(), "{error:#}");
            assert!(!error.is::<ResumeDenied>(), "{error:#}");
            assert!(authority.status().state.kill_all);
        }

        // None of them locked the verifier: the right code still works.
        authority
            .resume(ResumeSelector::KillAll, Some(&code))
            .expect("the code is accepted after any number of missing-code attempts");
        assert!(!authority.status().state.kill_all);
    }

    #[test]
    fn a_wrong_code_is_denied_not_asked_for_again() {
        let dir = tempdir().unwrap();
        let mut cfg = estop_config(&dir.path().join("estop-state.json"));
        cfg.require_otp_to_resume = true;
        let authority =
            EstopAuthority::new(&cfg, dir.path(), Some(otp_validator(dir.path()))).unwrap();
        authority.engage(EstopLevel::KillAll).unwrap();

        let error = authority
            .resume(ResumeSelector::KillAll, Some("000000"))
            .expect_err("a wrong code is refused");
        assert!(error.is::<ResumeDenied>(), "{error:#}");
        assert!(!error.is::<OtpRequired>(), "{error:#}");
    }

    #[test]
    fn resume_accepts_a_valid_otp_code_once() {
        let dir = tempdir().unwrap();
        let mut cfg = estop_config(&dir.path().join("estop-state.json"));
        cfg.require_otp_to_resume = true;
        let validator = otp_validator(dir.path());
        let code = validator.code_for_timestamp(now_secs());
        let authority = EstopAuthority::new(&cfg, dir.path(), Some(validator)).unwrap();

        authority.engage(EstopLevel::KillAll).unwrap();
        authority
            .resume(ResumeSelector::KillAll, Some(&code))
            .unwrap();
        assert!(!authority.status().state.kill_all);

        authority.engage(EstopLevel::KillAll).unwrap();
        let replay = authority
            .resume(ResumeSelector::KillAll, Some(&code))
            .expect_err("the same code must not authorize a second resume");
        assert!(replay.to_string().contains("Invalid OTP code"));
        assert!(authority.status().state.kill_all);
    }

    /// The code is consumed before the state file is written, so a write that
    /// then fails leaves the stop in place and spends the code.
    #[test]
    fn a_resume_whose_write_fails_spends_the_code_and_keeps_the_stop() {
        let dir = tempdir().unwrap();
        let state_path = dir.path().join("estop-state.json");
        let mut cfg = estop_config(&state_path);
        cfg.require_otp_to_resume = true;
        let validator = otp_validator(dir.path());
        let code = validator.code_for_timestamp(now_secs());
        let authority = EstopAuthority::new(&cfg, dir.path(), Some(validator)).unwrap();
        authority.engage(EstopLevel::KillAll).unwrap();

        fs::remove_file(&state_path).unwrap();
        fs::create_dir(&state_path).unwrap();
        let failed = authority
            .resume(ResumeSelector::KillAll, Some(&code))
            .expect_err("the write fails");
        assert!(failed.is::<ResumeNotSaved>(), "{failed:#}");
        assert!(
            failed.to_string().contains("one-time code was used"),
            "{failed:#}"
        );
        assert!(authority.status().state.kill_all);

        // The file is writable again, but the same code no longer works.
        fs::remove_dir(&state_path).unwrap();
        let replay = authority
            .resume(ResumeSelector::KillAll, Some(&code))
            .expect_err("the spent code is refused");
        assert!(replay.is::<ResumeDenied>(), "{replay:#}");
        assert!(authority.status().state.kill_all);
    }

    /// Tool refusals, the unsupported-level error, and the missing-OTP error
    /// are the Fluent catalog strings, so a translated locale does not fall
    /// back to a second English copy on these paths.
    #[test]
    fn stop_refusals_come_from_the_cli_catalog() {
        let dir = tempdir().unwrap();
        let cfg = estop_config(&dir.path().join("estop-state.json"));
        let authority = EstopAuthority::new(&cfg, dir.path(), None).unwrap();

        let unsupported = authority
            .engage(EstopLevel::NetworkKill)
            .expect_err("network-kill is not enforced");
        assert_eq!(
            unsupported.to_string(),
            zeroclaw_i18n::get_required_cli_string("cli-estop-level-not-enforced")
        );

        let engaged = authority.engage(EstopLevel::KillAll).unwrap();
        let revision = engaged.revision.to_string();
        let denied = authority
            .check_tool("shell")
            .expect_err("kill-all refuses every tool");
        assert_eq!(
            denied.reason(),
            zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-estop-refused-kill-all",
                &[("revision", &revision)],
            )
        );

        authority.resume(ResumeSelector::KillAll, None).unwrap();
        authority
            .engage(EstopLevel::ToolFreeze(vec!["shell".into()]))
            .unwrap();
        let revision = authority.status().revision.to_string();
        let frozen = authority
            .check_tool("shell")
            .expect_err("a frozen tool is refused");
        assert_eq!(
            frozen.reason(),
            zeroclaw_i18n::get_required_cli_string_with_args(
                "cli-estop-refused-tool-frozen",
                &[("tool", "shell"), ("revision", &revision)],
            )
        );

        let otp_dir = tempdir().unwrap();
        let mut otp_cfg = estop_config(&otp_dir.path().join("estop-state.json"));
        otp_cfg.require_otp_to_resume = true;
        let otp_authority = EstopAuthority::new(
            &otp_cfg,
            otp_dir.path(),
            Some(otp_validator(otp_dir.path())),
        )
        .unwrap();
        otp_authority.engage(EstopLevel::KillAll).unwrap();
        let missing = otp_authority
            .resume(ResumeSelector::KillAll, None)
            .expect_err("resume requires an OTP");
        assert_eq!(
            missing.to_string(),
            zeroclaw_i18n::get_required_cli_string("cli-estop-otp-required")
        );
    }
}

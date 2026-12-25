//! JSONL-based session persistence for channel conversations.

use crate::session_backend::{
    ChannelAuthority, OwnedSessionWrite, ScopedSessionAccess, SessionBackend, SessionContext,
    SessionDeletionAdmission, SessionDeletionAuthorization, SessionDeletionCandidate,
    SessionMetadata, check_claimed_owner, check_session_ownership,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use zeroclaw_api::model_provider::ChatMessage;
pub use zeroclaw_api::session_keys::sanitize_session_key;
use zeroclaw_api::session_keys::{
    JSONL_SESSION_FILE_SUFFIX as SESSION_FILE_SUFFIX,
    JSONL_SESSION_METADATA_FILE_SUFFIX as METADATA_FILE_SUFFIX,
    JSONL_SESSION_MIGRATED_METADATA_FILE_SUFFIX,
};

#[derive(Default)]
pub(crate) struct MutationState {
    migrated: bool,
    receipt_state_uncertain: bool,
    deletion_observations: HashMap<PathBuf, Vec<Weak<AtomicBool>>>,
    append_observations: HashMap<PathBuf, Vec<Weak<AtomicBool>>>,
}

// Resolve aliases before unlink or rewrite changes the file identity.
fn append_observation_paths(state: &MutationState, path: &Path) -> Vec<PathBuf> {
    state
        .append_observations
        .keys()
        .filter(|observed| *observed == path || possibly_same_transcript(observed, path))
        .cloned()
        .collect()
}

fn invalidate_transcript_observations(
    state: &mut MutationState,
    path: &Path,
    append_paths: Vec<PathBuf>,
) {
    let observations = state.deletion_observations.remove(path);
    let append_observations = append_paths
        .iter()
        .filter_map(|path| state.append_observations.remove(path));
    for token in observations
        .into_iter()
        .chain(append_observations)
        .flatten()
    {
        if let Some(token) = token.upgrade() {
            token.store(false, Ordering::Release);
        }
    }
}

#[cfg(unix)]
fn possibly_same_transcript(first: &Path, second: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (
        std::fs::symlink_metadata(first),
        std::fs::symlink_metadata(second),
    ) {
        (Ok(first), Ok(second)) => first.dev() == second.dev() && first.ino() == second.ino(),
        _ => true,
    }
}

#[cfg(windows)]
fn possibly_same_transcript(first: &Path, second: &Path) -> bool {
    match (
        same_file::Handle::from_path(first),
        same_file::Handle::from_path(second),
    ) {
        (Ok(first), Ok(second)) => first == second,
        _ => true,
    }
}

#[cfg(not(any(unix, windows)))]
fn possibly_same_transcript(_first: &Path, _second: &Path) -> bool {
    true
}

/// Durable facts that cannot be recovered from the append-only message file.
/// Message count and timestamps remain derived from the session files at read
/// time so the JSONL backend does not duplicate them in a second source.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct JsonlSessionMetadata {
    pub(crate) name: Option<String>,
    pub(crate) agent_alias: Option<String>,
    pub(crate) channel_id: Option<String>,
    pub(crate) room_id: Option<String>,
    pub(crate) sender_id: Option<String>,
}

fn metadata_sidecar_path(sessions_dir: &Path, session_key: &str) -> PathBuf {
    sessions_dir.join(format!(
        "{}{METADATA_FILE_SUFFIX}",
        sanitize_session_key(session_key)
    ))
}

/// Read a session's ownership sidecar without taking the per-directory
/// mutation lock. SQLite migration already holds that lock for the whole
/// handoff, so it must not re-enter it through `SessionStore`.
pub(crate) fn read_metadata_sidecar(
    sessions_dir: &Path,
    session_key: &str,
) -> std::io::Result<Option<JsonlSessionMetadata>> {
    match std::fs::File::open(metadata_sidecar_path(sessions_dir, session_key)) {
        Ok(file) => serde_json::from_reader(std::io::BufReader::new(file))
            .map(Some)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Archive a session's ownership sidecar alongside its migrated JSONL file.
///
/// Callers reach this only after the transcript is archived and the sidecar's
/// ownership fields are committed to SQLite, so a sidecar left live here would
/// list as an empty session that no longer has a transcript. When the rename
/// cannot complete, delete the sidecar instead and surface the rename failure
/// only if that cleanup also fails.
pub(crate) fn mark_metadata_sidecar_migrated(
    sessions_dir: &Path,
    session_key: &str,
) -> std::io::Result<()> {
    let path = metadata_sidecar_path(sessions_dir, session_key);
    if !path.exists() {
        return Ok(());
    }
    let migrated = sessions_dir.join(format!(
        "{}{}",
        sanitize_session_key(session_key),
        JSONL_SESSION_MIGRATED_METADATA_FILE_SUFFIX
    ));
    let Err(rename_error) = std::fs::rename(&path, migrated) else {
        return Ok(());
    };
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(rename_error),
    }
}

pub(crate) type MutationLock = parking_lot::Mutex<MutationState>;

struct MutationLockRecord {
    lock: Weak<MutationLock>,
    migrated: bool,
}

static MUTATION_LOCKS: OnceLock<parking_lot::Mutex<HashMap<PathBuf, MutationLockRecord>>> =
    OnceLock::new();

/// Append-only JSONL session store for channel conversations.
pub struct SessionStore {
    sessions_dir: PathBuf,
    mutation_lock: Arc<MutationLock>,
}

struct JsonlDeletionAdmission {
    store: Arc<SessionStore>,
    candidates: Vec<(String, PathBuf)>,
    selected: Option<(String, PathBuf)>,
    current: Arc<AtomicBool>,
}

struct JsonlExistingAppend {
    store: Arc<SessionStore>,
    key: String,
    current: Arc<AtomicBool>,
}

impl crate::session_backend::ExistingSessionAppend for JsonlExistingAppend {
    fn key(&self) -> &str {
        &self.key
    }

    fn append(
        &self,
        message: &ChatMessage,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
        include_count: bool,
        committed: &mut dyn FnMut(),
    ) -> std::io::Result<Option<usize>> {
        let _guard = self.store.mutation_guard()?;
        if !self.current.load(Ordering::Acquire)
            || !validate_jsonl_session_file_path(&self.store.session_path(&self.key))?
        {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        let _authority = authorize(None)?;
        let count = include_count
            .then(|| self.store.try_load(&self.key).map(|items| items.len() + 1))
            .transpose()?;
        self.store.append_unlocked(&self.key, message)?;
        committed();
        Ok(count)
    }

    fn append_with_authority(
        &self,
        message: &ChatMessage,
        agent_alias: &str,
        authority: &ChannelAuthority,
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        let _guard = self.store.mutation_guard()?;
        if !self.current.load(Ordering::Acquire)
            || !validate_jsonl_session_file_path(&self.store.session_path(&self.key))?
        {
            return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        }
        let mut result = Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "channel authority unavailable",
        ));
        authority(&mut |channel_ids| {
            result = (|| {
                let Some((owner_agent, owner_channel)) =
                    self.store.ownership_for_session(&self.key)
                else {
                    return Ok(ScopedSessionAccess::Missing);
                };
                if let Err(denial) = check_session_ownership(
                    owner_agent.as_deref(),
                    owner_channel.as_deref(),
                    agent_alias,
                    channel_ids,
                ) {
                    return Ok(ScopedSessionAccess::Denied(denial));
                }
                self.store.append_unlocked(&self.key, message)?;
                Ok(ScopedSessionAccess::Granted(()))
            })();
        });
        result
    }
}

impl Drop for JsonlExistingAppend {
    fn drop(&mut self) {
        let path = self.store.session_path(&self.key);
        let mut guard = self.store.mutation_lock.lock();
        if let Some(tokens) = guard.append_observations.get_mut(&path) {
            tokens.retain(|token| {
                !token.ptr_eq(&Arc::downgrade(&self.current)) && token.strong_count() > 0
            });
            if tokens.is_empty() {
                guard.append_observations.remove(&path);
            }
        }
    }
}

// A JSONL filename is not provenance: sanitization applies to the entire
// historical key. Only accept a spelling where that transformation is injective
// and the directory has a positively established bytewise lookup policy.
#[cfg(target_os = "linux")]
fn bytewise_directory(directory: &Path) -> std::io::Result<bool> {
    use rustix::fs::{fstatfs, ioctl_getflags};
    let fd = std::fs::File::open(directory)?;
    const EXT_SUPER_MAGIC: u64 = 0xef53;
    const FS_CASEFOLD_FL: u32 = 0x4000_0000;
    let fs = fstatfs(&fd).map_err(std::io::Error::other)?;
    if fs.f_type as u64 != EXT_SUPER_MAGIC {
        return Ok(false);
    }
    let flags = ioctl_getflags(&fd).map_err(std::io::Error::other)?;
    Ok(flags.bits() & FS_CASEFOLD_FL == 0)
}

#[cfg(not(target_os = "linux"))]
fn bytewise_directory(_directory: &Path) -> std::io::Result<bool> {
    Ok(false)
}

fn jsonl_key_has_unique_spelling(key: &str, bytewise: bool) -> bool {
    bytewise && !key.contains('_') && sanitize_session_key(key) == key
}

fn proved_jsonl_path(directory: &Path, key: &str, path: &Path) -> std::io::Result<bool> {
    if !jsonl_key_has_unique_spelling(key, bytewise_directory(directory)?) {
        return Ok(false);
    }
    let Some(file_name) = path.file_name() else {
        return Ok(false);
    };
    let mut found = false;
    for entry in std::fs::read_dir(directory)? {
        if entry?.file_name() == file_name {
            found = true;
            break;
        }
    }
    if !found {
        return Ok(false);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if std::fs::symlink_metadata(path)?.nlink() != 1 {
            return Ok(false);
        }
    }
    Ok(true)
}

fn jsonl_deletion_observation(
    candidates: &[(String, PathBuf)],
) -> std::io::Result<Vec<SessionDeletionCandidate>> {
    let mut present = Vec::new();
    for (key, path) in candidates {
        if validate_jsonl_session_file_path(path)? {
            present.push(SessionDeletionCandidate {
                key: key.clone(),
                principal: None,
            });
        }
    }
    Ok(present)
}

fn jsonl_deletion_target(
    directory: &Path,
    candidates: &[(String, PathBuf)],
    present: &[SessionDeletionCandidate],
) -> std::io::Result<Option<(String, PathBuf)>> {
    if present.len() > 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "ambiguous session keys; refusing deletion",
        ));
    }
    let Some(candidate) = present.first() else {
        return Ok(None);
    };
    let Some((key, path)) = candidates.iter().find(|(key, _)| key == &candidate.key) else {
        return Err(std::io::Error::other("invalid deletion observation"));
    };
    if !proved_jsonl_path(directory, key, path)? {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "JSONL session identity cannot be established",
        ));
    }
    Ok(Some((key.clone(), path.clone())))
}

impl JsonlDeletionAdmission {
    fn observe_and_effect(
        &self,
        authorize: &SessionDeletionAuthorization<'_>,
        effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let present = jsonl_deletion_observation(&self.candidates)?;
        let _authority = authorize(&present)?;
        if !self.current.load(Ordering::Acquire)
            || jsonl_deletion_target(&self.store.sessions_dir, &self.candidates, &present)?
                != self.selected
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session deletion target changed",
            ));
        }
        effect()
    }

    fn delete_locked(
        &self,
        guard: &mut MutationState,
        authorize: &SessionDeletionAuthorization<'_>,
    ) -> std::io::Result<bool> {
        let present = jsonl_deletion_observation(&self.candidates)?;
        let _authority = authorize(&present)?;
        if !self.current.load(Ordering::Acquire)
            || jsonl_deletion_target(&self.store.sessions_dir, &self.candidates, &present)?
                != self.selected
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "session deletion target changed",
            ));
        }
        let Some((key, _)) = self.selected.as_ref() else {
            return Ok(false);
        };
        self.store.delete_session_unlocked(guard, key)
    }

    fn try_mutation_guard(&self) -> std::io::Result<parking_lot::MutexGuard<'_, MutationState>> {
        let guard = self
            .store
            .mutation_lock
            .try_lock()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::WouldBlock))?;
        if guard.migrated || guard.receipt_state_uncertain {
            return Err(std::io::Error::other(
                "JSONL session store is inactive after SQLite migration",
            ));
        }
        Ok(guard)
    }
}

impl SessionDeletionAdmission for JsonlDeletionAdmission {
    fn selected_key(&self) -> Option<&str> {
        self.selected.as_ref().map(|(key, _)| key.as_str())
    }
    fn principal(&self) -> Option<&str> {
        None
    }

    fn queue_identity_is_exact(&self) -> bool {
        self.selected.is_some()
    }

    fn with_current(
        &self,
        authorize: &SessionDeletionAuthorization<'_>,
        effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let _guard = self.store.mutation_guard()?;
        self.observe_and_effect(authorize, effect)
    }

    fn try_with_current(
        &self,
        authorize: &SessionDeletionAuthorization<'_>,
        effect: &mut dyn FnMut() -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let _guard = self.try_mutation_guard()?;
        self.observe_and_effect(authorize, effect)
    }

    fn delete(&self, authorize: &SessionDeletionAuthorization<'_>) -> std::io::Result<bool> {
        let mut guard = self.store.mutation_guard()?;
        self.delete_locked(&mut guard, authorize)
    }

    fn try_delete(&self, authorize: &SessionDeletionAuthorization<'_>) -> std::io::Result<bool> {
        let mut guard = self.try_mutation_guard()?;
        self.delete_locked(&mut guard, authorize)
    }
}

impl Drop for JsonlDeletionAdmission {
    fn drop(&mut self) {
        if let Some((_, path)) = self.selected.as_ref() {
            let mut guard = self.store.mutation_lock.lock();
            if let Some(observers) = guard.deletion_observations.get_mut(path) {
                observers.retain(|observer| {
                    observer
                        .upgrade()
                        .is_some_and(|token| !Arc::ptr_eq(&token, &self.current))
                });
                if observers.is_empty() {
                    guard.deletion_observations.remove(path);
                }
            }
        }
    }
}

impl SessionStore {
    fn mutation_guard(&self) -> std::io::Result<parking_lot::MutexGuard<'_, MutationState>> {
        let guard = self.mutation_lock.lock();
        if guard.migrated || guard.receipt_state_uncertain {
            return Err(std::io::Error::other(
                "JSONL session store is inactive after SQLite migration",
            ));
        }
        Ok(guard)
    }

    /// Create a new session store, ensuring the sessions directory exists.
    pub fn new(workspace_dir: &Path) -> std::io::Result<Self> {
        let sessions_dir = workspace_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir)?;
        let sessions_dir = sessions_dir.canonicalize()?;
        let mutation_lock = mutation_lock_for(&sessions_dir)?;
        {
            let mut state = mutation_lock.lock();
            match crate::session_sqlite::has_committed_jsonl_import_receipts(workspace_dir) {
                Ok(true) => mark_session_directory_migrated(&sessions_dir, &mut state)?,
                Ok(false) => state.receipt_state_uncertain = false,
                Err(error) => {
                    state.receipt_state_uncertain = true;
                    return Err(std::io::Error::other(format!(
                        "Failed to inspect durable JSONL migration state: {error:#}"
                    )));
                }
            }
        }
        Ok(Self {
            sessions_dir,
            mutation_lock,
        })
    }

    /// Compute the file path for a session key, sanitizing for filesystem safety.
    fn session_path(&self, session_key: &str) -> PathBuf {
        self.sessions_dir.join(format!(
            "{}{SESSION_FILE_SUFFIX}",
            sanitize_session_key(session_key)
        ))
    }

    fn metadata_path(&self, session_key: &str) -> PathBuf {
        self.sessions_dir.join(format!(
            "{}{METADATA_FILE_SUFFIX}",
            sanitize_session_key(session_key)
        ))
    }

    fn read_metadata(&self, session_key: &str) -> std::io::Result<Option<JsonlSessionMetadata>> {
        let path = self.metadata_path(session_key);
        match std::fs::File::open(path) {
            Ok(file) => serde_json::from_reader(std::io::BufReader::new(file))
                .map(Some)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn write_metadata_unlocked(
        &self,
        session_key: &str,
        metadata: &JsonlSessionMetadata,
    ) -> std::io::Result<()> {
        let path = self.metadata_path(session_key);
        let mut temp = tempfile::NamedTempFile::new_in(&self.sessions_dir)?;
        serde_json::to_writer(&mut temp, metadata)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        temp.write_all(b"\n")?;
        temp.as_file().sync_all()?;
        temp.persist(path).map(|_| ()).map_err(|error| error.error)
    }

    fn update_metadata<F>(&self, session_key: &str, update: F) -> std::io::Result<()>
    where
        F: FnOnce(&mut JsonlSessionMetadata),
    {
        let _guard = self.mutation_guard()?;
        self.update_metadata_unlocked(session_key, update)
    }

    fn update_metadata_unlocked<F>(&self, session_key: &str, update: F) -> std::io::Result<()>
    where
        F: FnOnce(&mut JsonlSessionMetadata),
    {
        let mut metadata = self.read_metadata(session_key)?.unwrap_or_default();
        update(&mut metadata);
        // A sidecar is a claim on a real zero-or-more-message session, not a
        // standalone session representation. Materialize the empty transcript
        // first so hygiene, migration, and later appends always move the
        // ownership fact with its canonical message file.
        let transcript = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.session_path(session_key))?;
        transcript.sync_all()?;
        self.write_metadata_unlocked(session_key, &metadata)
    }

    /// Admit a claimed turn's later write or read (see
    /// [`check_claimed_owner`]). With `reestablish`, an absent session is
    /// first recorded as `agent_alias`'s, with its empty transcript. The
    /// caller holds the mutation guard.
    fn admit_claimed_owner_unlocked(
        &self,
        session_key: &str,
        agent_alias: &str,
        reestablish: bool,
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        let metadata = self.read_metadata(session_key)?;
        // A transcript without a sidecar is an unattributed session, not an
        // absent one.
        let ownership =
            (metadata.is_some() || self.session_path(session_key).exists()).then(|| {
                let metadata = metadata.unwrap_or_default();
                (metadata.agent_alias, metadata.channel_id)
            });
        let admission = check_claimed_owner(
            ownership
                .as_ref()
                .map(|(agent, channel)| (agent.as_deref(), channel.as_deref())),
            agent_alias,
        )?;
        if reestablish && admission == ScopedSessionAccess::Missing {
            self.update_metadata_unlocked(session_key, |metadata| {
                metadata.agent_alias = Some(agent_alias.to_string());
            })?;
            return Ok(ScopedSessionAccess::Granted(()));
        }
        Ok(admission)
    }

    fn set_session_context_unlocked(
        &self,
        session_key: &str,
        context: &SessionContext<'_>,
    ) -> std::io::Result<()> {
        fn normalize(value: Option<&str>) -> Option<String> {
            value
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        }

        let channel_id = normalize(context.channel_id);
        let room_id = normalize(context.room_id);
        let sender_id = normalize(context.sender_id);
        self.update_metadata_unlocked(session_key, |metadata| {
            if channel_id.is_some() {
                metadata.channel_id = channel_id;
            }
            if room_id.is_some() {
                metadata.room_id = room_id;
            }
            if sender_id.is_some() {
                metadata.sender_id = sender_id;
            }
        })
    }

    /// Ownership recorded for an existing session, without parsing the
    /// transcript. A sidecar-less transcript is unattributed, not absent.
    /// Authorization uses this so a long history cannot stall other sessions
    /// while the directory-wide mutation lock is held.
    fn ownership_for_session(&self, session_key: &str) -> Option<(Option<String>, Option<String>)> {
        let session_path = self.session_path(session_key);
        let metadata_path = self.metadata_path(session_key);
        if !session_path.exists() && !metadata_path.exists() {
            return None;
        }
        let persisted = self
            .read_metadata(session_key)
            .ok()
            .flatten()
            .unwrap_or_default();
        Some((persisted.agent_alias, persisted.channel_id))
    }

    fn metadata_for_session(&self, session_key: &str) -> Option<SessionMetadata> {
        let session_path = self.session_path(session_key);
        let metadata_path = self.metadata_path(session_key);
        if !session_path.exists() && !metadata_path.exists() {
            return None;
        }

        // Corrupt or unreadable sidecars deliberately degrade to unattributed
        // metadata. Scoped callers therefore fail closed without hiding the
        // underlying conversation from unscoped administrative surfaces.
        let persisted = self
            .read_metadata(session_key)
            .ok()
            .flatten()
            .unwrap_or_default();
        let message_count = self.load(session_key).len();
        let file_metadata = std::fs::metadata(&session_path)
            .or_else(|_| std::fs::metadata(&metadata_path))
            .ok();
        let last_activity = file_metadata
            .as_ref()
            .and_then(|metadata| metadata.modified().ok())
            .map(DateTime::<Utc>::from)
            .unwrap_or_else(Utc::now);
        let created_at = file_metadata
            .as_ref()
            .and_then(|metadata| metadata.created().ok())
            .map(DateTime::<Utc>::from)
            .unwrap_or(last_activity);

        Some(SessionMetadata {
            key: sanitize_session_key(session_key),
            name: persisted.name,
            title: None,
            created_at,
            last_activity,
            message_count,
            agent_alias: persisted.agent_alias,
            channel_id: persisted.channel_id,
            room_id: persisted.room_id,
            sender_id: persisted.sender_id,
            principal_id: None,
        })
    }

    /// Sidecar file recording whether `session_key`'s transcript currently
    /// starts with the synthetic trim breadcrumb. Kept as a canonical fact
    /// next to the transcript so restore never has to infer provenance from
    /// message text.
    fn trim_breadcrumb_path(&self, session_key: &str) -> PathBuf {
        self.sessions_dir.join(format!(
            "{}.trim_breadcrumb",
            sanitize_session_key(session_key)
        ))
    }

    /// Persist whether the session's transcript starts with the synthetic
    /// trim breadcrumb. Respects the migration fence: fails if the JSONL
    /// store has been migrated to SQLite.
    pub fn set_trim_breadcrumb(&self, session_key: &str, present: bool) -> std::io::Result<()> {
        let _guard = self.mutation_guard()?;
        self.set_trim_breadcrumb_unlocked(session_key, present)
    }

    fn set_trim_breadcrumb_unlocked(
        &self,
        session_key: &str,
        present: bool,
    ) -> std::io::Result<()> {
        std::fs::write(
            self.trim_breadcrumb_path(session_key),
            if present { b"1" as &[u8] } else { b"0" },
        )
    }

    /// Read the persisted breadcrumb flag. `None` if never recorded.
    ///
    /// Only an exact one-byte `b"0"` or `b"1"` is a verified reading; any
    /// other content (empty, truncated, extra bytes, a stray byte) is not
    /// something `set_trim_breadcrumb` ever wrote, so it is corruption, not a
    /// legitimate `false`. Treating it as `Some(false)` would let a restore
    /// mark an untrimmed transcript as trim-clean and skip persisting the
    /// correction. Callers must fail closed on this `Err`, the same as any
    /// other unreadable breadcrumb.
    pub fn get_trim_breadcrumb(&self, session_key: &str) -> std::io::Result<Option<bool>> {
        match std::fs::read(self.trim_breadcrumb_path(session_key)) {
            Ok(bytes) => match bytes.as_slice() {
                [b'0'] => Ok(Some(false)),
                [b'1'] => Ok(Some(true)),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "corrupt trim breadcrumb for session {session_key}: expected a single \
                         b'0' or b'1' byte, got {} byte(s)",
                        bytes.len()
                    ),
                )),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Load all messages for a session from its JSONL file.
    /// Returns an empty vec if the path is not a regular JSONL session file or
    /// the file is unreadable.
    pub fn load(&self, session_key: &str) -> Vec<ChatMessage> {
        let path = self.session_path(session_key);
        match validate_jsonl_session_file_path(&path) {
            Ok(false) => return Vec::new(),
            Ok(true) => {}
            Err(_) => return Vec::new(),
        }
        let Ok(file) = std::fs::File::open(&path) else {
            return Vec::new();
        };
        let reader = std::io::BufReader::new(file);
        let mut messages = Vec::new();
        for line in reader.lines() {
            let Ok(line) = line else { continue };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<ChatMessage>(trimmed) {
                messages.push(msg);
            }
        }
        messages
    }

    /// Like `load`, but fails closed: a missing file returns `Ok(empty)`,
    /// while an unreadable file, a line-read error, or a JSON parse failure
    /// returns `Err` so callers can distinguish "no session" from "existing
    /// transcript that could not be verified" instead of seeding a
    /// new-message-only cache over an existing transcript.
    pub fn try_load(&self, session_key: &str) -> std::io::Result<Vec<ChatMessage>> {
        let path = self.session_path(session_key);
        match validate_jsonl_session_file_path(&path) {
            Ok(false) => return Ok(Vec::new()),
            Ok(true) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        }
        let file = std::fs::File::open(&path)?;
        let reader = std::io::BufReader::new(file);
        let mut messages = Vec::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: ChatMessage = serde_json::from_str(trimmed).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("corrupt session JSONL line: {e}"),
                )
            })?;
            messages.push(msg);
        }
        Ok(messages)
    }

    /// Append a single message to the session JSONL file.
    pub fn append(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<()> {
        let _guard = self.mutation_guard()?;
        self.append_unlocked(session_key, message)
    }

    fn append_unlocked(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<()> {
        let path = self.session_path(session_key);
        validate_jsonl_session_file_path(&path)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;

        let json = serde_json::to_string(message)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        writeln!(file, "{json}")?;
        Ok(())
    }

    /// Remove the last message from a session's JSONL file.
    /// Rewrite approach: load all messages, drop the last, rewrite. This is
    /// O(n) but rollbacks are rare.
    pub fn remove_last(&self, session_key: &str) -> std::io::Result<bool> {
        let _guard = self.mutation_guard()?;
        self.remove_last_unlocked(session_key)
    }

    fn remove_last_unlocked(&self, session_key: &str) -> std::io::Result<bool> {
        let mut messages = self.load(session_key);
        if messages.is_empty() {
            return Ok(false);
        }
        messages.pop();
        self.rewrite(session_key, &messages)?;
        Ok(true)
    }

    /// Replace the last message without exposing an intermediate truncated session.
    pub fn update_last(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<bool> {
        self.update_last_with(session_key, message, publish_staged_rewrite)
    }

    fn update_last_with<F>(
        &self,
        session_key: &str,
        message: &ChatMessage,
        persist: F,
    ) -> std::io::Result<bool>
    where
        F: FnOnce(tempfile::NamedTempFile, &Path) -> std::io::Result<()>,
    {
        let _guard = self.mutation_guard()?;
        let mut messages = self.load(session_key);
        let Some(last) = messages.last_mut() else {
            return Ok(false);
        };
        *last = message.clone();
        self.rewrite_with(session_key, &messages, persist)?;
        Ok(true)
    }

    /// Compact a session file by rewriting only valid messages (removes corrupt lines).
    pub fn compact(&self, session_key: &str) -> std::io::Result<()> {
        let _guard = self.mutation_guard()?;
        validate_jsonl_session_file_path(&self.session_path(session_key))?;
        let messages = self.load(session_key);
        self.rewrite(session_key, &messages)
    }

    fn rewrite(&self, session_key: &str, messages: &[ChatMessage]) -> std::io::Result<()> {
        self.rewrite_with(session_key, messages, publish_staged_rewrite)
    }

    /// Transcript+sidecar replacement assuming the caller already holds the
    /// mutation guard. Split out so the existence-guarded
    /// `replace_conversation_state_if_exists` can probe-then-write under one
    /// guard acquisition (`parking_lot` mutexes are not reentrant, so the
    /// trait methods cannot call each other while holding it).
    fn replace_locked(
        &self,
        _guard: &parking_lot::MutexGuard<'_, MutationState>,
        session_key: &str,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<()> {
        let previous_messages = self.load(session_key);
        self.rewrite(session_key, messages)?;
        let breadcrumb_write = std::fs::write(
            self.trim_breadcrumb_path(session_key),
            if breadcrumb_present {
                b"1" as &[u8]
            } else {
                b"0"
            },
        );
        if let Err(e) = breadcrumb_write {
            // Best-effort: if this rewrite also fails, the transcript is left
            // at the new value with the stale flag, and the caller must
            // reconcile by reloading both files rather than trusting either
            // write succeeded.
            let _ = self.rewrite(session_key, &previous_messages);
            return Err(e);
        }
        Ok(())
    }

    fn rewrite_with<F>(
        &self,
        session_key: &str,
        messages: &[ChatMessage],
        persist: F,
    ) -> std::io::Result<()>
    where
        F: FnOnce(tempfile::NamedTempFile, &Path) -> std::io::Result<()>,
    {
        let path = self.session_path(session_key);
        let mut temp = tempfile::Builder::new().make_in(&self.sessions_dir, create_staging_file)?;
        for msg in messages {
            serde_json::to_writer(&mut temp, msg)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            temp.write_all(b"\n")?;
        }

        temp.as_file().sync_all()?;
        persist(temp, &path)
    }

    /// Clear all messages from a session by truncating its JSONL file.
    /// The file is preserved (empty) so the session key remains in `list_sessions`.
    /// Also removes the breadcrumb sidecar: a reset session has no synthetic
    /// marker, so a stale recorded `true` must not survive into the next
    /// first message and be mistaken for a real trim. The sidecar is removed
    /// even when the transcript is absent or not a regular JSONL file: it is
    /// independently creatable by `set_trim_breadcrumb`, so a sidecar-only
    /// state (e.g. after a transcript write failure or a prior cleanup that
    /// removed the transcript but not its provenance file) must not survive
    /// a `clear_messages` call and be misread by a later restore.
    pub fn clear_messages(&self, session_key: &str) -> std::io::Result<usize> {
        let _guard = self.mutation_guard()?;
        self.clear_messages_unlocked(session_key)
    }

    fn clear_messages_unlocked(&self, session_key: &str) -> std::io::Result<usize> {
        let _ = std::fs::remove_file(self.trim_breadcrumb_path(session_key));
        if !is_regular_jsonl_session_file(&self.session_path(session_key)) {
            return Ok(0);
        }
        let count = self.load(session_key).len();
        if count > 0 {
            self.rewrite(session_key, &[])?;
        }
        Ok(count)
    }

    /// Delete a session's JSONL file and its breadcrumb sidecar. Returns
    /// `true` if either file existed. The sidecar is removed even when the
    /// transcript file is already absent (or not a regular JSONL session
    /// file) so stale provenance cannot affect a later session that reuses
    /// the same key.
    pub fn delete_session(&self, session_key: &str) -> std::io::Result<bool> {
        let mut guard = self.mutation_guard()?;
        self.delete_session_unlocked(&mut guard, session_key)
    }

    fn delete_session_unlocked(
        &self,
        guard: &mut MutationState,
        session_key: &str,
    ) -> std::io::Result<bool> {
        let path = self.session_path(session_key);
        // Refuse to act through a non-regular session path (symlink, directory,
        // wrong extension). An absent file is not a refusal: attribution may
        // still be on disk and has to be cleaned up below.
        let metadata_path = self.metadata_path(session_key);
        let crumb_path = self.trim_breadcrumb_path(session_key);
        if validate_jsonl_session_file_path(&path).is_err() {
            // Not a regular transcript: still clear any stale sidecars so
            // provenance and breadcrumb state cannot outlive the key.
            let existed = metadata_path.exists() || crumb_path.exists();
            let _ = std::fs::remove_file(&metadata_path);
            let _ = std::fs::remove_file(&crumb_path);
            return Ok(existed);
        }
        let existed = path.exists() || metadata_path.exists() || crumb_path.exists();
        // Remove the transcript before its attribution. A transcript without
        // a sidecar reads as unattributed, and a sole enabled agent adopts
        // unattributed transcripts, so a transcript that survives a failed
        // unlink must keep its sidecar and stay its owner's.
        let append_paths = append_observation_paths(guard, &path);
        if path.exists() {
            remove_session_file(&path)?;
        }
        invalidate_transcript_observations(guard, &path, append_paths);
        // The breadcrumb describes the transcript just removed. Drop it before
        // the sidecar, so a sidecar left by a failed unlink below carries no
        // stale trim flag into a later conversation on this key.
        let _ = remove_session_file(&crumb_path);
        if metadata_path.exists() {
            // If this unlink fails, the sidecar alone reads as its owner's
            // claim on an empty session: `list_sessions` doesn't list it,
            // another agent's claim is refused, and a later delete removes it.
            remove_session_file(&metadata_path)?;
        }
        Ok(existed)
    }

    /// Return the modification time of a regular session JSONL file.
    pub fn session_mtime(&self, session_key: &str) -> Option<std::time::SystemTime> {
        let path = self.session_path(session_key);
        if !is_regular_jsonl_session_file(&path) {
            return None;
        }
        std::fs::symlink_metadata(path)
            .and_then(|m| m.modified())
            .ok()
    }

    /// List all session keys that have regular JSONL files on disk.
    pub fn list_sessions(&self) -> Vec<String> {
        let entries = match std::fs::read_dir(&self.sessions_dir) {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };

        entries
            .filter_map(|entry| {
                let entry = entry.ok()?;
                if !is_regular_jsonl_session_file(&entry.path()) {
                    return None;
                }
                let name = entry.file_name().into_string().ok()?;
                name.strip_suffix(SESSION_FILE_SUFFIX)
                    .or_else(|| name.strip_suffix(METADATA_FILE_SUFFIX))
                    .map(String::from)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// Rename a staged rewrite over the live session file.
///
/// Readers take no lock, so one may hold the session file open at this
/// moment, and that must not stop the replace on any platform. On Windows
/// `persist` is a bare `MoveFileExW`, which cannot replace a file that any
/// reader holds open. `std::fs::rename` retries that refusal with POSIX
/// semantics, which swap the name while open readers keep the old contents,
/// as long as they opened it with delete sharing (std's own opens do). On Unix
/// both are rename(2).
fn publish_staged_rewrite(temp: tempfile::NamedTempFile, path: &Path) -> std::io::Result<()> {
    let mut staged = temp.into_temp_path();
    std::fs::rename(&staged, path)?;
    // The staging name no longer exists, so there is nothing left to clean up.
    staged.disable_cleanup(true);
    Ok(())
}

/// Create a staging file the way `NamedTempFile::new_in` does (exclusively,
/// owner-only on Unix) but without the Windows temporary attribute: `persist`
/// would clear that attribute, and the plain rename that publishes the file
/// would carry it onto the session file.
fn create_staging_file(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)
}

#[cfg(test)]
type UnlinkHook = Box<dyn FnMut(&Path) -> std::io::Result<()>>;

#[cfg(test)]
thread_local! {
    /// Consulted on this thread before each unlink in a session delete. An
    /// `Err` stands in for a file the platform refuses to delete.
    static BEFORE_SESSION_UNLINK: std::cell::RefCell<Option<UnlinkHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Remove one of a session's files: `std::fs::remove_file`, which tests can
/// make fail for a chosen path.
fn remove_session_file(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    BEFORE_SESSION_UNLINK.with(|hook| match hook.borrow_mut().as_mut() {
        Some(hook) => hook(path),
        None => Ok(()),
    })?;
    std::fs::remove_file(path)
}

fn is_regular_jsonl_session_file(path: &Path) -> bool {
    matches!(validate_jsonl_session_file_path(path), Ok(true))
}

/// Validate that a JSONL session path is absent or an existing regular file.
/// Returns whether the regular file already exists.
fn validate_jsonl_session_file_path(path: &Path) -> std::io::Result<bool> {
    if path
        .extension()
        .is_none_or(|extension| extension != "jsonl")
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "session path must have a .jsonl extension",
        ));
    }

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => Ok(true),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "session path must be a regular file",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) fn mutation_lock_for(sessions_dir: &Path) -> std::io::Result<Arc<MutationLock>> {
    let key = sessions_dir.canonicalize()?;
    let registry = MUTATION_LOCKS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()));
    let mut locks = registry.lock();
    locks.retain(|_, record| record.migrated || record.lock.strong_count() > 0);

    if let Some(lock) = locks.get(&key).and_then(|record| record.lock.upgrade()) {
        return Ok(lock);
    }

    let migrated = locks.get(&key).is_some_and(|record| record.migrated);
    let lock = Arc::new(MutationLock::new(MutationState {
        migrated,
        ..MutationState::default()
    }));
    locks.insert(
        key,
        MutationLockRecord {
            lock: Arc::downgrade(&lock),
            migrated,
        },
    );
    Ok(lock)
}

/// Run `effect` while holding the mutation lock that every [`SessionStore`]
/// on `sessions_dir` takes for appends, claims and ownership writes.
///
/// Session-file maintenance that runs outside a store, such as the memory
/// hygiene archive pass, uses it so that its retention check and its renames
/// see the same files, and so that no claim or read sees a transcript
/// without its ownership sidecar. Like the store's own lock it is
/// in-process. It is taken even after the directory has migrated to SQLite,
/// because migrated transcripts are still archived.
pub fn with_session_directory_lock<R>(
    sessions_dir: &Path,
    effect: impl FnOnce() -> R,
) -> std::io::Result<R> {
    let lock = mutation_lock_for(sessions_dir)?;
    let _guard = lock.lock();
    Ok(effect())
}

pub(crate) fn mark_session_directory_migrated(
    sessions_dir: &Path,
    state: &mut MutationState,
) -> std::io::Result<()> {
    state.migrated = true;
    state.receipt_state_uncertain = false;
    let key = sessions_dir.canonicalize()?;
    let registry = MUTATION_LOCKS.get_or_init(|| parking_lot::Mutex::new(HashMap::new()));
    if let Some(record) = registry.lock().get_mut(&key) {
        record.migrated = true;
    }
    Ok(())
}

pub(crate) fn mark_session_directory_receipt_state_uncertain(state: &mut MutationState) {
    state.receipt_state_uncertain = true;
}

pub(crate) fn clear_session_directory_receipt_state_uncertain(state: &mut MutationState) {
    state.receipt_state_uncertain = false;
}

#[cfg(test)]
pub(crate) fn forget_session_directory_migration_state_for_test(
    sessions_dir: &Path,
) -> std::io::Result<()> {
    let key = sessions_dir.canonicalize()?;
    if let Some(registry) = MUTATION_LOCKS.get() {
        registry.lock().remove(&key);
    }
    Ok(())
}

impl SessionBackend for SessionStore {
    fn admit_existing_append(
        self: Arc<Self>,
        keys: &[&str],
        lookup: crate::session_backend::AppendKeyLookup,
    ) -> std::io::Result<Option<Box<dyn crate::session_backend::ExistingSessionAppend>>> {
        let mut guard = self.mutation_guard()?;
        let listed = matches!(lookup, crate::session_backend::AppendKeyLookup::Listed)
            .then(|| self.list_sessions());
        for &key in keys {
            if listed
                .as_ref()
                .is_some_and(|names| !names.iter().any(|name| name == key))
            {
                continue;
            }
            let path = self.session_path(key);
            if validate_jsonl_session_file_path(&path)? {
                let current = Arc::new(AtomicBool::new(true));
                guard
                    .append_observations
                    .entry(path)
                    .or_default()
                    .push(Arc::downgrade(&current));
                drop(guard);
                return Ok(Some(Box::new(JsonlExistingAppend {
                    store: self,
                    key: key.to_owned(),
                    current,
                })));
            }
        }
        Ok(None)
    }

    fn admit_session_deletion(
        self: Arc<Self>,
        candidate_keys: &[&str],
        authorize: &SessionDeletionAuthorization<'_>,
    ) -> std::io::Result<Box<dyn SessionDeletionAdmission>> {
        let mut candidates = Vec::new();
        for key in candidate_keys {
            if !candidates
                .iter()
                .any(|(existing, _): &(String, PathBuf)| existing.as_str() == *key)
            {
                candidates.push(((*key).to_string(), self.session_path(key)));
            }
        }
        let mut guard = self.mutation_guard()?;
        let present = jsonl_deletion_observation(&candidates)?;
        let _authority = if present.is_empty() {
            None
        } else {
            Some(authorize(&present)?)
        };
        let selected = jsonl_deletion_target(&self.sessions_dir, &candidates, &present)?;
        let current = Arc::new(AtomicBool::new(true));
        if let Some((_, path)) = selected.as_ref() {
            guard
                .deletion_observations
                .entry(path.clone())
                .or_default()
                .push(Arc::downgrade(&current));
        }
        drop(guard);
        Ok(Box::new(JsonlDeletionAdmission {
            store: self,
            candidates,
            selected,
            current,
        }))
    }

    fn load(&self, session_key: &str) -> Vec<ChatMessage> {
        self.load(session_key)
    }

    fn try_load(&self, session_key: &str) -> std::io::Result<Vec<ChatMessage>> {
        self.try_load(session_key)
    }

    fn append(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<()> {
        self.append(session_key, message)
    }

    fn load_if_owned(
        &self,
        session_key: &str,
        agent_alias: &str,
        channel_ids: &BTreeSet<String>,
    ) -> std::io::Result<ScopedSessionAccess<Vec<ChatMessage>>> {
        let channel_ids = channel_ids.clone();
        self.load_with_authority(session_key, agent_alias, &move |effect| {
            effect(&channel_ids)
        })
    }

    fn load_with_authority(
        &self,
        session_key: &str,
        agent_alias: &str,
        authority: &crate::session_backend::ChannelAuthority,
    ) -> std::io::Result<ScopedSessionAccess<Vec<ChatMessage>>> {
        let _guard = self.mutation_lock.lock();
        let mut result = Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "channel authority unavailable",
        ));
        authority(&mut |channel_ids| {
            result = (|| {
                let Some((owner_agent, owner_channel)) = self.ownership_for_session(session_key)
                else {
                    return Ok(ScopedSessionAccess::Missing);
                };
                if let Err(denial) = check_session_ownership(
                    owner_agent.as_deref(),
                    owner_channel.as_deref(),
                    agent_alias,
                    channel_ids,
                ) {
                    return Ok(ScopedSessionAccess::Denied(denial));
                }
                Ok(ScopedSessionAccess::Granted(self.load(session_key)))
            })();
        });
        result
    }

    fn append_if_owned(
        &self,
        session_key: &str,
        message: &ChatMessage,
        agent_alias: &str,
        channel_ids: &BTreeSet<String>,
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        let channel_ids = channel_ids.clone();
        self.append_with_authority(session_key, message, agent_alias, &move |effect| {
            effect(&channel_ids)
        })
    }

    fn append_with_authority(
        &self,
        session_key: &str,
        message: &ChatMessage,
        agent_alias: &str,
        authority: &crate::session_backend::ChannelAuthority,
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        let _guard = self.mutation_guard()?;
        let mut result = Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "channel authority unavailable",
        ));
        authority(&mut |channel_ids| {
            result = (|| {
                let Some((owner_agent, owner_channel)) = self.ownership_for_session(session_key)
                else {
                    return Ok(ScopedSessionAccess::Missing);
                };
                if let Err(denial) = check_session_ownership(
                    owner_agent.as_deref(),
                    owner_channel.as_deref(),
                    agent_alias,
                    channel_ids,
                ) {
                    return Ok(ScopedSessionAccess::Denied(denial));
                }
                self.append_unlocked(session_key, message)?;
                Ok(ScopedSessionAccess::Granted(()))
            })();
        });
        result
    }

    fn append_exchange_as_owner(
        &self,
        session_key: &str,
        agent_alias: &str,
        messages: &[ChatMessage],
    ) -> std::io::Result<ScopedSessionAccess<()>> {
        let _guard = self.mutation_guard()?;
        match self.admit_claimed_owner_unlocked(session_key, agent_alias, true)? {
            ScopedSessionAccess::Granted(()) => {}
            ScopedSessionAccess::Missing => return Ok(ScopedSessionAccess::Missing),
            ScopedSessionAccess::Denied(denial) => return Ok(ScopedSessionAccess::Denied(denial)),
        }
        let mut written = 0;
        for message in messages {
            if let Err(error) = self.append_unlocked(session_key, message) {
                while written > 0 && matches!(self.remove_last_unlocked(session_key), Ok(true)) {
                    written -= 1;
                }
                return Err(error);
            }
            written += 1;
        }
        Ok(ScopedSessionAccess::Granted(()))
    }

    fn write_as_owner(
        &self,
        session_key: &str,
        agent_alias: &str,
        write: OwnedSessionWrite<'_>,
    ) -> std::io::Result<ScopedSessionAccess<bool>> {
        let guard = self.mutation_guard()?;
        let reestablish = !matches!(write, OwnedSessionWrite::RemoveLast);
        match self.admit_claimed_owner_unlocked(session_key, agent_alias, reestablish)? {
            ScopedSessionAccess::Granted(()) => {}
            ScopedSessionAccess::Missing => return Ok(ScopedSessionAccess::Missing),
            ScopedSessionAccess::Denied(denial) => return Ok(ScopedSessionAccess::Denied(denial)),
        }
        let changed = match write {
            OwnedSessionWrite::Append(message) => {
                self.append_unlocked(session_key, message)?;
                true
            }
            OwnedSessionWrite::RemoveLast => self.remove_last_unlocked(session_key)?,
            OwnedSessionWrite::ReplaceConversationState {
                messages,
                breadcrumb_present,
            } => {
                self.replace_locked(&guard, session_key, messages, breadcrumb_present)?;
                true
            }
            OwnedSessionWrite::SetTrimBreadcrumb(present) => {
                self.set_trim_breadcrumb_unlocked(session_key, present)?;
                true
            }
            OwnedSessionWrite::SetContext(context) => {
                self.set_session_context_unlocked(session_key, &context)?;
                true
            }
        };
        Ok(ScopedSessionAccess::Granted(changed))
    }

    fn try_load_as_owner(
        &self,
        session_key: &str,
        agent_alias: &str,
    ) -> std::io::Result<ScopedSessionAccess<Vec<ChatMessage>>> {
        let _guard = self.mutation_lock.lock();
        Ok(
            match self.admit_claimed_owner_unlocked(session_key, agent_alias, false)? {
                ScopedSessionAccess::Granted(()) => {
                    ScopedSessionAccess::Granted(self.try_load(session_key)?)
                }
                ScopedSessionAccess::Missing => ScopedSessionAccess::Missing,
                ScopedSessionAccess::Denied(denial) => ScopedSessionAccess::Denied(denial),
            },
        )
    }

    fn append_authorized(
        &self,
        session_key: &str,
        message: &ChatMessage,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
        committed: &mut dyn FnMut(),
    ) -> std::io::Result<usize> {
        let _guard = self.mutation_guard()?;
        if !is_regular_jsonl_session_file(&self.session_path(session_key)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Session not found",
            ));
        }
        let _authority = authorize(None)?;
        let count = self.try_load(session_key)?.len() + 1;
        self.append_unlocked(session_key, message)?;
        committed();
        Ok(count)
    }

    fn remove_last(&self, session_key: &str) -> std::io::Result<bool> {
        self.remove_last(session_key)
    }

    fn rewrite_messages(&self, session_key: &str, messages: &[ChatMessage]) -> std::io::Result<()> {
        let _guard = self.mutation_guard()?;
        self.rewrite(session_key, messages)
    }

    fn set_session_trim_breadcrumb(&self, session_key: &str, present: bool) -> std::io::Result<()> {
        self.set_trim_breadcrumb(session_key, present)
    }

    fn replace_conversation_state(
        &self,
        session_key: &str,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<()> {
        // Hold the migration fence across both writes so a concurrent
        // migration cannot interleave, and the transcript+flag pair is not
        // observed partially. Two separate files still can't be made
        // crash-atomic, so on a breadcrumb-write failure this rolls the
        // transcript back to its pre-replace content instead of leaving a
        // new transcript paired with a stale flag — a process that dies
        // between the writes can still leave the pair split, but an
        // in-process failure converges back to the last known-good state.
        let guard = self.mutation_guard()?;
        self.replace_locked(&guard, session_key, messages, breadcrumb_present)
    }

    fn replace_conversation_state_if_exists(
        &self,
        session_key: &str,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<bool> {
        // Hold the mutation guard across the existence probe and both file
        // writes. `delete_session` holds the same guard, so a deleter cannot
        // commit between the probe and the writes: once deletion wins, the
        // post-turn write is a no-op instead of recreating the transcript
        // and sidecar files the delete just removed.
        let guard = self.mutation_guard()?;
        if !is_regular_jsonl_session_file(&self.session_path(session_key)) {
            return Ok(false);
        }
        self.replace_locked(&guard, session_key, messages, breadcrumb_present)?;
        Ok(true)
    }

    fn append_if_exists(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<bool> {
        // The same probe under the same guard as
        // `replace_conversation_state_if_exists`. Hygiene's archive and
        // `delete_session` hold that guard too, so once either has removed
        // the transcript, the append writes nothing.
        let _guard = self.mutation_guard()?;
        if !is_regular_jsonl_session_file(&self.session_path(session_key)) {
            return Ok(false);
        }
        self.append_unlocked(session_key, message)?;
        Ok(true)
    }

    fn set_session_trim_breadcrumb_if_exists(
        &self,
        session_key: &str,
        present: bool,
    ) -> std::io::Result<bool> {
        // The same probe under the same guard as `append_if_exists`.
        let _guard = self.mutation_guard()?;
        if !is_regular_jsonl_session_file(&self.session_path(session_key)) {
            return Ok(false);
        }
        self.set_trim_breadcrumb_unlocked(session_key, present)?;
        Ok(true)
    }

    fn get_session_trim_breadcrumb(&self, session_key: &str) -> std::io::Result<Option<bool>> {
        self.get_trim_breadcrumb(session_key)
    }

    fn update_last(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<bool> {
        self.update_last(session_key, message)
    }

    fn list_sessions(&self) -> Vec<String> {
        self.list_sessions()
    }

    fn list_with_authority(
        &self,
        agent_alias: &str,
        authority: &crate::session_backend::ChannelAuthority,
    ) -> std::io::Result<Vec<SessionMetadata>> {
        let _guard = self.mutation_lock.lock();
        let mut result = Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "channel authority unavailable",
        ));
        authority(&mut |channels| {
            result = Ok(self
                .list_sessions_with_metadata()
                .into_iter()
                .filter(|meta| {
                    check_session_ownership(
                        meta.agent_alias.as_deref(),
                        meta.channel_id.as_deref(),
                        agent_alias,
                        channels,
                    )
                    .is_ok()
                })
                .collect());
        });
        result
    }

    fn list_sessions_with_metadata(&self) -> Vec<SessionMetadata> {
        self.list_sessions()
            .into_iter()
            .filter_map(|key| self.metadata_for_session(&key))
            .collect()
    }

    fn compact(&self, session_key: &str) -> std::io::Result<()> {
        self.compact(session_key)
    }

    fn clear_messages(&self, session_key: &str) -> std::io::Result<usize> {
        self.clear_messages(session_key)
    }

    fn reset_session(&self, session_key: &str) -> std::io::Result<usize> {
        let mut guard = self.mutation_guard()?;
        let path = self.session_path(session_key);
        if !is_regular_jsonl_session_file(&path) {
            return self.clear_messages_unlocked(session_key);
        }
        let append_paths = append_observation_paths(&guard, &path);
        let count = self.clear_messages_unlocked(session_key)?;
        invalidate_transcript_observations(&mut guard, &path, append_paths);
        Ok(count)
    }

    fn with_session_owner(
        &self,
        _session_key: &str,
        effect: &mut dyn FnMut(Option<&str>) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let _guard = self.mutation_guard()?;
        effect(None)
    }

    fn delete_session_authorized(
        &self,
        session_key: &str,
        expected_owner: Option<&str>,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        let mut guard = self.mutation_guard()?;
        let _authority = authorize(None)?;
        if expected_owner.is_some() {
            return Ok(false);
        }
        self.delete_session_unlocked(&mut guard, session_key)
    }

    fn delete_session_key_set_authorized(
        &self,
        session_keys: &[&str],
        expected_owner: Option<&str>,
        authorize: &crate::session_backend::SessionEffectAuthorization<'_>,
    ) -> std::io::Result<bool> {
        let mut guard = self.mutation_guard()?;
        let _authority = authorize(None)?;
        if expected_owner.is_some() {
            return Ok(false);
        }
        // JSONL has no prompt attachments or transactional alias storage.
        // Preserve its sequential cleanup, but keep current authority and the
        // migration fence for the entire operation rather than per file.
        let mut deleted = false;
        for session_key in session_keys {
            deleted |= self.delete_session_unlocked(&mut guard, session_key)?;
        }
        Ok(deleted)
    }

    fn delete_session(&self, session_key: &str) -> std::io::Result<bool> {
        self.delete_session(session_key)
    }

    fn clear_agent_attribution(&self, agent_alias: &str) -> std::io::Result<usize> {
        let _guard = self.mutation_guard()?;
        let mut updated = 0;
        for key in self.list_sessions() {
            let Some(metadata) = self.read_metadata(&key)? else {
                continue;
            };
            if metadata.agent_alias.as_deref() != Some(agent_alias) {
                continue;
            }
            self.update_metadata_unlocked(&key, |metadata| metadata.agent_alias = None)?;
            updated += 1;
        }
        Ok(updated)
    }

    fn rename_agent_attribution(&self, from: &str, to: &str) -> std::io::Result<usize> {
        let _guard = self.mutation_guard()?;
        let mut updated = 0;
        for key in self.list_sessions() {
            let Some(metadata) = self.read_metadata(&key)? else {
                continue;
            };
            if metadata.agent_alias.as_deref() != Some(from) {
                continue;
            }
            self.update_metadata_unlocked(&key, |metadata| {
                metadata.agent_alias = Some(to.to_string());
            })?;
            updated += 1;
        }
        Ok(updated)
    }

    fn count_agent_attribution(&self, agent_alias: &str) -> std::io::Result<usize> {
        self.list_sessions().into_iter().try_fold(0, |count, key| {
            let owned = self
                .read_metadata(&key)?
                .is_some_and(|metadata| metadata.agent_alias.as_deref() == Some(agent_alias));
            Ok(count + usize::from(owned))
        })
    }

    fn set_session_name(&self, session_key: &str, name: &str) -> std::io::Result<()> {
        self.update_metadata(session_key, |metadata| {
            metadata.name = (!name.is_empty()).then(|| name.to_string());
        })
    }

    fn get_session_name(&self, session_key: &str) -> std::io::Result<Option<String>> {
        Ok(self
            .read_metadata(session_key)?
            .and_then(|metadata| metadata.name))
    }

    fn set_session_agent_alias(&self, session_key: &str, agent_alias: &str) -> std::io::Result<()> {
        self.update_metadata(session_key, |metadata| {
            metadata.agent_alias = (!agent_alias.is_empty()).then(|| agent_alias.to_string());
        })
    }

    fn claim_session_with_authority(
        &self,
        session_key: &str,
        agent_alias: &str,
        authority: &crate::session_backend::SessionClaimAuthority,
    ) -> std::io::Result<crate::session_backend::SessionOwnerClaim> {
        use crate::session_backend::{
            SessionOwnerClaim, SessionOwnershipDenial, decide_session_claim,
        };
        let _guard = self.mutation_guard()?;
        // A transcript without a sidecar is an existing, unattributed
        // session (master wrote every channel transcript this way), not an
        // absent one. Ownership comes from the sidecar; the transcript is
        // not parsed here.
        let ownership = self.ownership_for_session(session_key);
        let mut claim = SessionOwnerClaim::Foreign(SessionOwnershipDenial::AtomicCheckUnavailable);
        let mut result = Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "channel authority unavailable",
        ));
        authority(&mut |grant| {
            result = (|| {
                if agent_alias.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "empty session owner",
                    ));
                }
                let persisted = ownership.as_ref().map(|(owner, channel)| {
                    (
                        owner.as_deref().filter(|value| !value.is_empty()),
                        channel.as_deref().filter(|value| !value.is_empty()),
                    )
                });
                if let Err(denial) = decide_session_claim(persisted, agent_alias, grant) {
                    claim = SessionOwnerClaim::Foreign(denial);
                    return Ok(());
                }
                self.update_metadata_unlocked(session_key, |metadata| {
                    metadata.agent_alias = Some(agent_alias.to_string());
                })?;
                claim = SessionOwnerClaim::Claimed;
                Ok(())
            })();
        });
        result?;
        Ok(claim)
    }

    fn get_session_agent_alias(&self, session_key: &str) -> std::io::Result<Option<String>> {
        Ok(self
            .read_metadata(session_key)?
            .and_then(|metadata| metadata.agent_alias))
    }

    fn set_session_context(
        &self,
        session_key: &str,
        context: SessionContext<'_>,
    ) -> std::io::Result<()> {
        let _guard = self.mutation_guard()?;
        self.set_session_context_unlocked(session_key, &context)
    }

    fn get_session_metadata(&self, session_key: &str) -> Option<SessionMetadata> {
        self.metadata_for_session(session_key)
    }

    /// Quick existence probe mirroring how `delete_session` decides whether the
    /// session is on disk: the same regular-file policy as the other JSONL
    /// session operations, plus the attribution sidecar.
    fn session_exists(&self, session_key: &str) -> bool {
        is_regular_jsonl_session_file(&self.session_path(session_key))
            || self.metadata_path(session_key).exists()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn jsonl_identity_policy_requires_injective_names_and_proved_bytewise_lookup() {
        for key in ["rpc_123", "rpc.123", "gw_clean", "team.alpha"] {
            assert!(!jsonl_key_has_unique_spelling(key, true), "{key}");
        }
        for key in ["alpha", "Ｋ", "123-456"] {
            assert!(jsonl_key_has_unique_spelling(key, true), "{key}");
            assert!(!jsonl_key_has_unique_spelling(key, false), "{key}");
        }
        assert_eq!(
            sanitize_session_key("rpc_123"),
            sanitize_session_key("rpc.123")
        );
    }

    #[test]
    fn admitted_existing_jsonl_append_rejects_replacement_across_handles() {
        use crate::session_backend::{AppendKeyLookup, SessionEffectGuard};

        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let other = SessionStore::new(tmp.path()).unwrap();
        let key = "gw_existing";
        store.append(key, &ChatMessage::user("original")).unwrap();
        let admission = store
            .clone()
            .admit_existing_append(&[key], AppendKeyLookup::Addressed)
            .unwrap()
            .unwrap();
        let authorize =
            |_: Option<&str>| -> std::io::Result<Box<dyn SessionEffectGuard>> { Ok(Box::new(())) };
        other
            .append(key, &ChatMessage::user("intervening"))
            .unwrap();
        assert_eq!(SessionBackend::reset_session(&other, "absent").unwrap(), 0);
        other
            .append("unrelated", &ChatMessage::user("other"))
            .unwrap();
        assert_eq!(
            SessionBackend::reset_session(&other, "unrelated").unwrap(),
            1
        );
        assert_eq!(
            admission
                .append(&ChatMessage::user("accepted"), &authorize, true, &mut || {})
                .unwrap(),
            Some(3)
        );
        assert!(other.delete_session(key).unwrap());
        other.append(key, &ChatMessage::user("successor")).unwrap();
        assert_eq!(
            admission
                .append(
                    &ChatMessage::user("stale"),
                    &authorize,
                    false,
                    &mut || panic!("unexpected append")
                )
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(other.load(key).len(), 1);
        assert_eq!(other.load(key)[0].content, "successor");
    }

    #[test]
    fn admitted_existing_jsonl_append_with_authority_rejects_replacement() {
        use crate::session_backend::AppendKeyLookup;

        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let key = "gw_existing";
        store.append(key, &ChatMessage::user("original")).unwrap();
        store.set_session_agent_alias(key, "agent-a").unwrap();
        let admission = store
            .clone()
            .admit_existing_append(&[key], AppendKeyLookup::Addressed)
            .unwrap()
            .unwrap();
        store.delete_session(key).unwrap();
        store.append(key, &ChatMessage::user("successor")).unwrap();
        store.set_session_agent_alias(key, "agent-a").unwrap();
        let error = admission
            .append_with_authority(&ChatMessage::user("late send"), "agent-a", &|effect| {
                effect(&BTreeSet::new())
            })
            .expect_err("a replacement transcript must not receive the admitted send");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(store.load(key).len(), 1);
        assert_eq!(store.load(key)[0].content, "successor");
    }

    #[test]
    fn admitted_deletion_try_reservation_does_not_wait_for_jsonl_mutation() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let authorize = |_: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        let admission = store
            .clone()
            .admit_session_deletion(&["missing"], &authorize)
            .unwrap();
        let guard = store.mutation_lock.lock();
        assert_eq!(
            admission
                .try_with_current(&authorize, &mut || panic!("effect must not run"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(
            admission.try_delete(&authorize).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        drop(guard);
        admission
            .try_with_current(&authorize, &mut || Ok(()))
            .unwrap();
    }

    #[test]
    fn admitted_deletion_refuses_case_alias_on_non_bytewise_filesystem() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        store
            .append("CaseName", &ChatMessage::user("preserved"))
            .unwrap();
        if !store.session_exists("casename") {
            return;
        }
        let authorize = |_: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        assert!(
            store
                .clone()
                .admit_session_deletion(&["CaseName"], &authorize)
                .is_err()
        );
        assert!(
            store
                .clone()
                .admit_session_deletion(&["casename"], &authorize)
                .is_err()
        );
        assert_eq!(store.try_load("CaseName").unwrap().len(), 1);
    }

    #[test]
    fn admitted_deletion_hides_ambiguity_and_marks_lossy_gateway_keys() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        for key in ["alpha", "rpc_alpha", "gw_team.alpha", "gw_clean"] {
            store.append(key, &ChatMessage::user("saved")).unwrap();
        }
        let deny = |_: &[SessionDeletionCandidate]| -> std::io::Result<Box<dyn crate::session_backend::SessionEffectGuard>> {
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
        };
        let error = match store
            .clone()
            .admit_session_deletion(&["alpha", "rpc_alpha"], &deny)
        {
            Ok(_) => panic!("must deny"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        let allow = |_: &[SessionDeletionCandidate]| -> std::io::Result<Box<dyn crate::session_backend::SessionEffectGuard>> { Ok(Box::new(())) };
        assert!(
            store
                .clone()
                .admit_session_deletion(&["gw_team.alpha", "gw_team_alpha"], &allow)
                .is_err()
        );
        assert!(
            store
                .clone()
                .admit_session_deletion(&["gw_clean"], &allow)
                .is_err()
        );
    }

    // Similar keys cannot prove that distinct files are the same session.
    #[test]
    fn admitted_deletion_refuses_multiple_distinct_jsonl_files() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        for key in ["alpha", "rpc_alpha"] {
            store.append(key, &ChatMessage::user("preserved")).unwrap();
        }
        let authorize = |_: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        assert!(
            store
                .clone()
                .admit_session_deletion(&["alpha", "rpc_alpha"], &authorize)
                .is_err()
        );
        for key in ["alpha", "rpc_alpha"] {
            assert_eq!(store.try_load(key).unwrap().len(), 1);
        }
    }

    #[test]
    fn admitted_deletion_observes_jsonl_reset_across_store_handles() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let other = SessionStore::new(tmp.path()).unwrap();
        store
            .append("alpha", &ChatMessage::user("original"))
            .unwrap();
        let authorize = |_: &[SessionDeletionCandidate]| -> std::io::Result<
            Box<dyn crate::session_backend::SessionEffectGuard>,
        > { Ok(Box::new(())) };
        if !bytewise_directory(&store.sessions_dir).unwrap_or(false) {
            assert!(
                store
                    .clone()
                    .admit_session_deletion(&["alpha"], &authorize)
                    .is_err()
            );
            assert_eq!(store.try_load("alpha").unwrap().len(), 1);
            return;
        }
        let admitted = store
            .clone()
            .admit_session_deletion(&["alpha"], &authorize)
            .unwrap();
        SessionBackend::reset_session(&other, "alpha").unwrap();
        other
            .append("alpha", &ChatMessage::user("successor"))
            .unwrap();
        assert!(admitted.delete(&authorize).is_err());
        assert_eq!(store.try_load("alpha").unwrap()[0].content, "successor");
        drop(admitted);
        let unchanged = store
            .clone()
            .admit_session_deletion(&["alpha"], &authorize)
            .unwrap();
        other
            .append("alpha", &ChatMessage::user("ordinary append"))
            .unwrap();
        assert!(unchanged.delete(&authorize).unwrap());
    }

    #[test]
    fn guarded_alias_delete_preserves_jsonl_cleanup_and_holds_one_lease() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        let keys = ["chat", "rpc_chat", "gw_chat"];
        for key in keys {
            store.append(key, &ChatMessage::user("saved")).unwrap();
            store.set_trim_breadcrumb(key, true).unwrap();
        }
        struct Lease(Vec<PathBuf>);
        impl Drop for Lease {
            fn drop(&mut self) {
                assert!(self.0.iter().all(|path| !path.exists()));
            }
        }
        let calls = std::cell::Cell::new(0);
        assert!(
            backend
                .delete_session_key_set_authorized(&keys, None, &|owner| {
                    assert_eq!(owner, None);
                    calls.set(calls.get() + 1);
                    Ok(Box::new(Lease(
                        keys.iter()
                            .flat_map(|key| {
                                [store.session_path(key), store.trim_breadcrumb_path(key)]
                            })
                            .collect(),
                    )))
                })
                .unwrap()
        );
        assert_eq!(calls.get(), 1);
        assert!(
            keys.iter()
                .all(|key| store.try_load(key).unwrap().is_empty())
        );
    }

    #[test]
    fn guarded_alias_delete_refusal_preserves_every_jsonl_alias() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        let keys = ["chat", "rpc_chat", "gw_chat"];
        for key in keys {
            store.append(key, &ChatMessage::user("saved")).unwrap();
        }
        let error = backend
            .delete_session_key_set_authorized(&keys, None, &|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "revoked",
                ))
            })
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(
            !backend
                .delete_session_key_set_authorized(&keys, Some("user:owner"), &|_| Ok(Box::new(())))
                .unwrap()
        );
        assert!(
            keys.iter()
                .all(|key| store.try_load(key).unwrap().len() == 1)
        );
    }

    #[test]
    fn guarded_alias_delete_rechecks_authority_after_jsonl_storage_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        store.append("chat", &ChatMessage::user("saved")).unwrap();
        let allowed = Arc::new(AtomicBool::new(true));
        let held = store.mutation_guard().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (resolved_tx, resolved_rx) = mpsc::channel();
        let worker_store = Arc::clone(&store);
        let worker_allowed = Arc::clone(&allowed);
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let backend: &dyn SessionBackend = worker_store.as_ref();
            backend.delete_session_key_set_authorized(&["chat"], None, &|_| {
                resolved_tx.send(()).unwrap();
                if worker_allowed.load(Ordering::SeqCst) {
                    Ok(Box::new(()))
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "revoked",
                    ))
                }
            })
        });
        started_rx.recv().unwrap();
        let early = resolved_rx.recv_timeout(Duration::from_millis(100));
        allowed.store(false, Ordering::SeqCst);
        drop(held);
        let error = worker.join().unwrap().unwrap_err();
        assert!(
            early.is_err(),
            "authority must resolve after the storage lock"
        );
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(store.try_load("chat").unwrap().len(), 1);
    }

    #[test]
    fn guarded_jsonl_append_requires_existing_authorized_session() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        store.append("s", &ChatMessage::user("before")).unwrap();
        let called = std::cell::Cell::new(false);
        let denied = backend.append_authorized(
            "s",
            &ChatMessage::assistant("denied"),
            &|owner| {
                assert_eq!(owner, None);
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "revoked",
                ))
            },
            &mut || called.set(true),
        );
        assert_eq!(
            denied.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(!called.get());
        assert_eq!(store.load("s").len(), 1);
        let count = backend
            .append_authorized(
                "s",
                &ChatMessage::assistant("allowed"),
                &|owner| {
                    assert_eq!(owner, None);
                    Ok(Box::new(()))
                },
                &mut || called.set(true),
            )
            .unwrap();
        assert_eq!(count, 2);
        assert!(called.get());
        assert_eq!(store.load("s").len(), 2);
        backend.delete_session("s").unwrap();
        assert_eq!(
            backend
                .append_authorized(
                    "s",
                    &ChatMessage::assistant("recreated"),
                    &|_| panic!("missing row cannot be authorized"),
                    &mut || panic!("missing row cannot publish effects"),
                )
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(!backend.session_exists("s"));
    }

    #[test]
    fn no_state_backend_admits_locked_live_owner_without_persisting_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        // Named admin creators may keep a live owner even though JSONL cannot
        // persist attribution; scoped creation already refuses this backend.
        assert!(backend.set_session_principal("s", "user:alice").is_err());
        let calls = std::cell::Cell::new(0);
        backend
            .set_session_state_authorized(
                "s",
                "running",
                Some("turn"),
                Some("user:alice"),
                &|owner| {
                    assert_eq!(owner, Some("user:alice"));
                    calls.set(calls.get() + 1);
                    Ok(Box::new(()))
                },
            )
            .unwrap();
        assert_eq!(calls.get(), 1);
        assert!(backend.get_session_state("s").unwrap().is_none());
        assert!(
            backend
                .set_session_state_authorized(
                    "s",
                    "running",
                    Some("turn"),
                    Some("user:alice"),
                    &|_| Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "revoked"
                    ))
                )
                .is_err()
        );
    }

    use super::*;
    use std::path::Path;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;
    use tempfile::TempDir;

    #[cfg(unix)]
    fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(original, link)
    }

    #[cfg(windows)]
    fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(original, link)
    }

    #[derive(Debug, PartialEq)]
    struct SessionEntrySnapshot {
        entry_kind: &'static str,
        link_target: Option<PathBuf>,
        entry_contents: Option<Vec<u8>>,
        tracked_target_contents: Option<Option<Vec<u8>>>,
    }

    fn snapshot_session_entry(path: &Path, tracked_target: Option<&Path>) -> SessionEntrySnapshot {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        let file_type = metadata.file_type();
        SessionEntrySnapshot {
            entry_kind: if file_type.is_symlink() {
                "symlink"
            } else if file_type.is_dir() {
                "directory"
            } else if file_type.is_file() {
                "file"
            } else {
                "other"
            },
            link_target: file_type
                .is_symlink()
                .then(|| std::fs::read_link(path).unwrap()),
            entry_contents: file_type.is_file().then(|| std::fs::read(path).unwrap()),
            tracked_target_contents: tracked_target.map(|target| std::fs::read(target).ok()),
        }
    }

    #[test]
    fn round_trip_append_and_load() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        store
            .append("telegram_user123", &ChatMessage::user("hello"))
            .unwrap();
        store
            .append("telegram_user123", &ChatMessage::assistant("hi there"))
            .unwrap();

        let messages = store.load("telegram_user123");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[0].content, "hello");
        assert_eq!(messages[1].role, "assistant");
        assert_eq!(messages[1].content, "hi there");
    }

    /// One line per message with no transaction around them: a failure part
    /// way can leave part of an exchange behind, so the store promises nothing.
    #[test]
    fn append_exchange_is_not_declared_atomic() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        assert!(!store.append_exchange_is_atomic());
    }

    #[test]
    fn multiline_unicode_messages_keep_jsonl_framing_after_reopen_and_compact() {
        let tmp = TempDir::new().unwrap();
        let key = "framing_test";
        let messages = [
            ChatMessage::user("  问题🦀\n{\"role\":\"assistant\",\"content\":\"quoted\"}\r\n"),
            ChatMessage::assistant("回答 e\u{301}\n\n\"quoted\" \\ path\tend  "),
        ];
        {
            let store = SessionStore::new(tmp.path()).unwrap();
            for message in &messages {
                store.append(key, message).unwrap();
            }
            let raw = std::fs::read_to_string(store.session_path(key)).unwrap();
            assert_eq!(raw.lines().count(), messages.len());
        }

        let reopened = SessionStore::new(tmp.path()).unwrap();
        // Both the permissive reader and the fail-closed reader must retain
        // content whitespace and message boundaries through a file rewrite.
        for compact in [false, true] {
            if compact {
                reopened.compact(key).unwrap();
            }
            for loaded in [reopened.load(key), reopened.try_load(key).unwrap()] {
                assert_eq!(loaded.len(), messages.len());
                for (actual, expected) in loaded.iter().zip(&messages) {
                    assert_eq!(actual.role, expected.role);
                    assert_eq!(actual.content, expected.content);
                }
            }
            let raw = std::fs::read_to_string(reopened.session_path(key)).unwrap();
            assert_eq!(raw.lines().count(), messages.len());
        }
    }

    #[test]
    fn trim_breadcrumb_round_trips_and_survives_reopen() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        assert_eq!(store.get_trim_breadcrumb("chan_user").unwrap(), None);

        store.set_trim_breadcrumb("chan_user", true).unwrap();
        assert_eq!(store.get_trim_breadcrumb("chan_user").unwrap(), Some(true));

        // A fresh store instance simulates a process restart: the flag must
        // be a durable fact, not held only in an in-process cache.
        let reopened = SessionStore::new(tmp.path()).unwrap();
        assert_eq!(
            reopened.get_trim_breadcrumb("chan_user").unwrap(),
            Some(true)
        );

        store.set_trim_breadcrumb("chan_user", false).unwrap();
        assert_eq!(store.get_trim_breadcrumb("chan_user").unwrap(), Some(false));
    }

    #[test]
    fn get_trim_breadcrumb_rejects_an_empty_sidecar() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        std::fs::write(store.trim_breadcrumb_path("chan_user"), b"").unwrap();

        let err = store.get_trim_breadcrumb("chan_user").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn get_trim_breadcrumb_rejects_an_unrecognized_byte() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        std::fs::write(store.trim_breadcrumb_path("chan_user"), b"2").unwrap();

        let err = store.get_trim_breadcrumb("chan_user").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn get_trim_breadcrumb_rejects_trailing_garbage() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        std::fs::write(store.trim_breadcrumb_path("chan_user"), b"10").unwrap();

        let err = store.get_trim_breadcrumb("chan_user").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn deleting_a_session_removes_its_breadcrumb_flag() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        store.append("chan_user", &ChatMessage::user("hi")).unwrap();
        store.set_trim_breadcrumb("chan_user", true).unwrap();

        store.delete_session("chan_user").unwrap();

        assert_eq!(store.get_trim_breadcrumb("chan_user").unwrap(), None);
    }

    #[test]
    fn load_nonexistent_session_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        let messages = store.load("nonexistent");
        assert!(messages.is_empty());
    }

    #[test]
    fn key_sanitization() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        store
            .append("slack/thread:123/user", &ChatMessage::user("test"))
            .unwrap();

        let messages = store.load("slack/thread:123/user");
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn sanitize_session_key_is_idempotent() {
        let raw = "slack_C123_1.2_user one";
        let once = sanitize_session_key(raw);
        let twice = sanitize_session_key(&once);
        assert_eq!(once, "slack_C123_1_2_user_one");
        assert_eq!(once, twice);
    }

    #[test]
    fn restart_simulation_matches_when_caller_pre_sanitizes() {
        let tmp = TempDir::new().unwrap();
        let runtime_key = sanitize_session_key("slack_C123_1.2_user one");

        {
            let store = SessionStore::new(tmp.path()).unwrap();
            store
                .append(&runtime_key, &ChatMessage::user("first"))
                .unwrap();
            store
                .append(&runtime_key, &ChatMessage::assistant("ack"))
                .unwrap();
        }

        let store = SessionStore::new(tmp.path()).unwrap();
        let listed = store.list_sessions();
        assert_eq!(listed, vec![runtime_key.clone()]);

        let msgs = store.load(&listed[0]);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].content, "first");
        assert_eq!(msgs[1].content, "ack");
    }

    #[test]
    fn list_sessions_returns_keys() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        store
            .append("telegram_alice", &ChatMessage::user("hi"))
            .unwrap();
        store
            .append("discord_bob", &ChatMessage::user("hey"))
            .unwrap();

        let mut sessions = store.list_sessions();
        sessions.sort();
        assert_eq!(sessions.len(), 2);
        assert!(sessions.contains(&"discord_bob".to_string()));
        assert!(sessions.contains(&"telegram_alice".to_string()));
    }

    #[test]
    fn session_operations_accept_only_regular_jsonl_files() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        let sessions_dir = tmp.path().join("sessions");

        backend
            .append("valid", &ChatMessage::user("persisted message"))
            .unwrap();
        std::fs::create_dir(sessions_dir.join("directory.jsonl")).unwrap();
        std::fs::write(sessions_dir.join("notes.txt"), "not a session").unwrap();

        let mut invalid_entries = vec![("directory", None)];

        #[cfg(any(unix, windows))]
        {
            let linked = sessions_dir.join("linked.jsonl");
            match symlink_file(&store.session_path("valid"), &linked) {
                Ok(()) => {
                    symlink_file(
                        &sessions_dir.join("missing.jsonl"),
                        &sessions_dir.join("dangling.jsonl"),
                    )
                    .unwrap();
                    invalid_entries.extend([
                        ("linked", Some(store.session_path("valid"))),
                        ("dangling", Some(sessions_dir.join("missing.jsonl"))),
                    ]);
                }
                #[cfg(windows)]
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(error) => panic!("failed to create session symlink fixture: {error}"),
            }
        }

        assert_eq!(store.list_sessions(), vec!["valid".to_string()]);
        assert!(backend.session_exists("valid"));
        assert_eq!(backend.load("valid").len(), 1);
        assert!(store.session_mtime("valid").is_some());

        for (key, _) in &invalid_entries {
            assert!(!backend.session_exists(key), "{key} must not exist");
            assert!(backend.load(key).is_empty(), "{key} must not load");
            assert!(
                store.session_mtime(key).is_none(),
                "{key} must not expose an mtime"
            );
            assert_eq!(
                backend.clear_messages(key).unwrap(),
                0,
                "{key} must not be cleared"
            );
            assert!(
                !backend.delete_session(key).unwrap(),
                "{key} must not be deleted"
            );
            assert!(
                std::fs::symlink_metadata(store.session_path(key)).is_ok(),
                "{key} filesystem entry must remain untouched"
            );
        }

        let rejected_message = ChatMessage::user("must not be persisted");
        let mut mutation_failures = Vec::new();
        for (key, tracked_target) in &invalid_entries {
            let path = store.session_path(key);
            let before = snapshot_session_entry(&path, tracked_target.as_deref());
            let append_result = backend.append(key, &rejected_message);
            let compact_result = backend.compact(key);
            let after = snapshot_session_entry(&path, tracked_target.as_deref());

            if append_result.is_ok() || compact_result.is_ok() || after != before {
                mutation_failures.push(format!(
                    "{key}: append={append_result:?}, compact={compact_result:?}, before={before:?}, after={after:?}"
                ));
            }
        }

        backend
            .append("new-session", &ChatMessage::user("new session works"))
            .unwrap();
        assert_eq!(backend.load("new-session").len(), 1);

        assert!(
            mutation_failures.is_empty(),
            "append/compact must reject invalid entries without modifying entries or targets:\n{}",
            mutation_failures.join("\n")
        );

        assert_eq!(backend.clear_messages("valid").unwrap(), 1);
        assert!(backend.session_exists("valid"));
        assert!(backend.delete_session("valid").unwrap());
        assert!(!backend.session_exists("valid"));
        assert!(sessions_dir.join("notes.txt").is_file());
    }

    #[test]
    fn append_is_truly_append_only() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "test_session";

        store.append(key, &ChatMessage::user("msg1")).unwrap();
        store.append(key, &ChatMessage::user("msg2")).unwrap();

        // Read raw file to verify append-only format
        let path = store.session_path(key);
        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.trim().lines().collect();
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn remove_last_drops_final_message() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        store
            .append("rm_test", &ChatMessage::user("first"))
            .unwrap();
        store
            .append("rm_test", &ChatMessage::user("second"))
            .unwrap();

        assert!(store.remove_last("rm_test").unwrap());
        let messages = store.load("rm_test");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "first");
    }

    #[test]
    fn remove_last_empty_returns_false() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        assert!(!store.remove_last("nonexistent").unwrap());
    }

    #[test]
    fn update_last_via_trait_replaces_final_message() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        let key = "update_test";

        backend.append(key, &ChatMessage::user("first")).unwrap();
        backend.append(key, &ChatMessage::assistant("old")).unwrap();

        assert!(
            backend
                .update_last(key, &ChatMessage::assistant("new"))
                .unwrap()
        );

        let messages = backend.load(key);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "first");
        assert_eq!(messages[1].content, "new");
    }

    #[test]
    fn failed_rewrite_preserves_original_file() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "rewrite_failure";

        store.append(key, &ChatMessage::user("first")).unwrap();
        store
            .append(key, &ChatMessage::assistant("second"))
            .unwrap();
        let path = store.session_path(key);
        let original = std::fs::read(&path).unwrap();

        let mut temp_path = None;
        let result = store.rewrite_with(key, &[ChatMessage::user("replacement")], |temp, _path| {
            temp_path = Some(temp.path().to_path_buf());
            Err(std::io::Error::other("injected persist failure"))
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(!temp_path.unwrap().exists());
    }

    /// Readers take no lock, so one can hold a session file open while a
    /// writer replaces it. That must not stop the replace, and the reader
    /// keeps the transcript it opened. Windows refuses a plain replace of an
    /// open file, so this pins the replace itself rather than leaving it to a
    /// race.
    #[test]
    fn a_rewrite_replaces_a_session_file_a_reader_holds_open() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        let key = "held_open";
        backend.append(key, &ChatMessage::user("first")).unwrap();
        backend.append(key, &ChatMessage::assistant("old")).unwrap();
        let mut held = std::fs::File::open(store.session_path(key)).unwrap();

        backend
            .replace_conversation_state(
                key,
                &[ChatMessage::user("first"), ChatMessage::assistant("new")],
                false,
            )
            .expect("an open reader must not stop the rewrite");

        let held_transcript = std::io::read_to_string(&mut held).unwrap();
        assert!(held_transcript.contains("old"), "{held_transcript}");
        let messages = backend.load(key);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].content, "new");
    }

    #[test]
    fn concurrent_append_waits_for_update_last_commit() {
        let tmp = TempDir::new().unwrap();
        let update_store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let append_store = Arc::new(SessionStore::new(tmp.path()).unwrap());
        let key = "concurrent_update";
        update_store
            .append(key, &ChatMessage::user("first"))
            .unwrap();
        update_store
            .append(key, &ChatMessage::assistant("old"))
            .unwrap();

        let (staged_tx, staged_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let update_worker = Arc::clone(&update_store);
        let updater = std::thread::spawn(move || {
            update_worker.update_last_with(key, &ChatMessage::assistant("new"), |temp, path| {
                staged_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                publish_staged_rewrite(temp, path)
            })
        });

        staged_rx.recv().unwrap();
        let (append_started_tx, append_started_rx) = mpsc::channel();
        let (append_done_tx, append_done_rx) = mpsc::channel();
        let append_store = Arc::clone(&append_store);
        let appender = std::thread::spawn(move || {
            append_started_tx.send(()).unwrap();
            let result = append_store.append(key, &ChatMessage::user("concurrent"));
            append_done_tx.send(()).unwrap();
            result
        });

        append_started_rx.recv().unwrap();
        assert!(
            append_done_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );

        release_tx.send(()).unwrap();
        assert!(updater.join().unwrap().unwrap());
        appender.join().unwrap().unwrap();

        let messages = update_store.load(key);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].content, "first");
        assert_eq!(messages[1].content, "new");
        assert_eq!(messages[2].content, "concurrent");
    }

    #[test]
    fn compact_removes_corrupt_lines() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "compact_test";

        let path = store.session_path(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, r#"{{"role":"user","content":"ok"}}"#).unwrap();
        writeln!(file, "corrupt line").unwrap();
        writeln!(file, r#"{{"role":"assistant","content":"hi"}}"#).unwrap();
        drop(file);

        store.compact(key).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert_eq!(raw.trim().lines().count(), 2);
    }

    #[test]
    fn session_backend_trait_works_via_dyn() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;

        backend
            .append("trait_test", &ChatMessage::user("hello"))
            .unwrap();
        let msgs = backend.load("trait_test");
        assert_eq!(msgs.len(), 1);
    }

    #[test]
    fn handles_corrupt_lines_gracefully() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "corrupt_test";

        // Write valid message + corrupt line + valid message
        let path = store.session_path(key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = std::fs::File::create(&path).unwrap();
        writeln!(file, r#"{{"role":"user","content":"hello"}}"#).unwrap();
        writeln!(file, "this is not valid json").unwrap();
        writeln!(file, r#"{{"role":"assistant","content":"world"}}"#).unwrap();

        let messages = store.load(key);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "hello");
        assert_eq!(messages[1].content, "world");
    }

    #[test]
    fn clear_messages_truncates_file() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "clear_test";

        store.append(key, &ChatMessage::user("hello")).unwrap();
        store.append(key, &ChatMessage::assistant("world")).unwrap();

        let cleared = store.clear_messages(key).unwrap();
        assert_eq!(cleared, 2);
        assert!(store.load(key).is_empty());
        // File still exists — session key remains in list_sessions
        assert!(store.session_path(key).exists());
    }

    #[test]
    fn clear_messages_empty_returns_zero() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        assert_eq!(store.clear_messages("nonexistent").unwrap(), 0);
    }

    #[test]
    fn clear_messages_does_not_affect_other_sessions() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        store
            .append("alice", &ChatMessage::user("alice msg"))
            .unwrap();
        store.append("bob", &ChatMessage::user("bob msg")).unwrap();

        store.clear_messages("alice").unwrap();
        assert!(store.load("alice").is_empty());
        assert_eq!(store.load("bob").len(), 1);
    }

    #[test]
    fn clear_messages_then_append_works() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "reuse_test";

        store.append(key, &ChatMessage::user("old")).unwrap();
        store.clear_messages(key).unwrap();
        store.append(key, &ChatMessage::user("new")).unwrap();

        let messages = store.load(key);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "new");
    }

    #[test]
    fn clear_messages_removes_trim_breadcrumb_sidecar() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "crumb_reset_test";

        store.append(key, &ChatMessage::user("hello")).unwrap();
        store.set_trim_breadcrumb(key, true).unwrap();
        assert_eq!(store.get_trim_breadcrumb(key).unwrap(), Some(true));

        store.clear_messages(key).unwrap();

        // A reset session has no synthetic marker; the recorded flag must
        // not survive as a stale `true` for the next first message.
        assert_eq!(store.get_trim_breadcrumb(key).unwrap(), None);
    }

    #[test]
    fn clear_messages_removes_stale_sidecar_even_when_already_empty() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "already_empty_crumb_test";

        store.append(key, &ChatMessage::user("hello")).unwrap();
        store.set_trim_breadcrumb(key, true).unwrap();
        store.clear_messages(key).unwrap();
        assert_eq!(store.get_trim_breadcrumb(key).unwrap(), None);

        // Clearing an already-empty session must not leave a stale flag
        // behind either.
        store.set_trim_breadcrumb(key, true).unwrap();
        assert_eq!(store.clear_messages(key).unwrap(), 0);
        assert_eq!(store.get_trim_breadcrumb(key).unwrap(), None);
    }

    #[test]
    fn clear_messages_removes_sidecar_only_breadcrumb_with_no_transcript_file() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "sidecar_only_crumb_test";

        // No transcript file exists at all for this key (e.g. after a prior
        // cleanup removed the transcript but not its sidecar), yet the
        // sidecar is independently creatable.
        store.set_trim_breadcrumb(key, true).unwrap();
        assert!(!is_regular_jsonl_session_file(&store.session_path(key)));
        assert_eq!(store.get_trim_breadcrumb(key).unwrap(), Some(true));

        assert_eq!(store.clear_messages(key).unwrap(), 0);
        assert_eq!(
            store.get_trim_breadcrumb(key).unwrap(),
            None,
            "a sidecar-only breadcrumb must not survive clear_messages just because \
             there was no transcript file to early-return past"
        );

        // A session that later receives its first message must not inherit
        // the stale flag and misclassify that message as post-trim.
        store
            .append(key, &ChatMessage::user("first message"))
            .unwrap();
        assert_eq!(store.get_trim_breadcrumb(key).unwrap(), None);
    }

    #[test]
    fn delete_session_removes_jsonl_file() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let key = "delete_test";

        store.append(key, &ChatMessage::user("hello")).unwrap();
        assert_eq!(store.load(key).len(), 1);

        let deleted = store.delete_session(key).unwrap();
        assert!(deleted);
        assert!(store.load(key).is_empty());
        assert!(!store.session_path(key).exists());
    }

    #[test]
    fn delete_session_nonexistent_returns_false() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        let deleted = store.delete_session("nonexistent").unwrap();
        assert!(!deleted);
    }

    #[test]
    fn delete_session_via_trait() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;

        backend
            .append("trait_delete", &ChatMessage::user("hello"))
            .unwrap();
        assert_eq!(backend.load("trait_delete").len(), 1);

        let deleted = backend.delete_session("trait_delete").unwrap();
        assert!(deleted);
        assert!(backend.load("trait_delete").is_empty());
    }

    // ── session_exists─────────────────────────────────────
    #[test]
    fn session_exists_tracks_lifecycle() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;

        assert!(!backend.session_exists("ghost"));

        backend
            .append("ghost", &ChatMessage::user("first"))
            .unwrap();
        assert!(backend.session_exists("ghost"));

        backend.delete_session("ghost").unwrap();
        assert!(!backend.session_exists("ghost"));
    }

    #[test]
    fn replace_conversation_state_if_exists_is_a_no_op_once_deletion_wins() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;

        backend.append("gone", &ChatMessage::user("turn")).unwrap();
        assert!(backend.delete_session("gone").unwrap());

        // Deterministic delete-versus-completion ordering: the deleter (which
        // holds the same mutation guard) commits first, then the post-turn
        // write arrives. It must become a no-op instead of recreating the
        // transcript and sidecar files the delete just removed.
        let written = backend
            .replace_conversation_state_if_exists("gone", &[ChatMessage::user("late turn")], false)
            .unwrap();
        assert!(
            !written,
            "post-turn write must be a no-op once deletion wins"
        );
        assert!(!backend.session_exists("gone"));
        assert!(backend.load("gone").is_empty());

        // The live path still writes transcript and flag together.
        backend.append("live", &ChatMessage::user("turn")).unwrap();
        let written = backend
            .replace_conversation_state_if_exists("live", &[ChatMessage::user("new")], true)
            .unwrap();
        assert!(written);
        assert_eq!(backend.load("live").len(), 1);
        assert_eq!(
            backend.get_session_trim_breadcrumb("live").unwrap(),
            Some(true)
        );
    }

    // ── get_session_metadata (trait default) tests ──────────────────

    #[test]
    fn get_session_metadata_returns_none_for_missing() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        assert!(backend.get_session_metadata("nonexistent").is_none());
    }

    #[test]
    fn get_session_metadata_returns_correct_count() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;

        backend
            .append("test_session", &ChatMessage::user("hello"))
            .unwrap();
        backend
            .append("test_session", &ChatMessage::assistant("hi"))
            .unwrap();

        let meta = backend.get_session_metadata("test_session").unwrap();
        assert_eq!(meta.key, "test_session");
        assert_eq!(meta.message_count, 2);
        assert!(meta.name.is_none());
    }

    #[test]
    fn ownership_lookup_does_not_need_the_transcript_body() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        store
            .append("owned", &ChatMessage::user("private"))
            .unwrap();
        store.set_session_agent_alias("owned", "agent-a").unwrap();
        assert_eq!(
            store.ownership_for_session("owned"),
            Some((Some("agent-a".to_string()), None))
        );
        std::fs::write(store.session_path("owned"), b"not-json\n").unwrap();
        assert_eq!(
            store.ownership_for_session("owned"),
            Some((Some("agent-a".to_string()), None)),
            "authorization reads the sidecar even when the transcript cannot be parsed"
        );
        assert!(store.ownership_for_session("missing").is_none());
    }

    #[test]
    fn ownership_metadata_survives_restart_and_precedes_first_message() {
        let tmp = TempDir::new().unwrap();
        let key = "discord_room_42";

        {
            let store = SessionStore::new(tmp.path()).unwrap();
            let backend: &dyn SessionBackend = &store;
            backend.set_session_name(key, "Operations").unwrap();
            backend.set_session_agent_alias(key, "rowan").unwrap();
            backend
                .set_session_context(
                    key,
                    SessionContext {
                        channel_id: Some("discord.primary"),
                        room_id: Some("42"),
                        sender_id: Some("operator"),
                    },
                )
                .unwrap();

            assert!(backend.session_exists(key));
            assert_eq!(backend.list_sessions(), vec![key.to_string()]);
            backend
                .append(key, &ChatMessage::user("restart-safe"))
                .unwrap();
        }

        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        let metadata = backend.get_session_metadata(key).unwrap();
        assert_eq!(metadata.name.as_deref(), Some("Operations"));
        assert_eq!(metadata.agent_alias.as_deref(), Some("rowan"));
        assert_eq!(metadata.channel_id.as_deref(), Some("discord.primary"));
        assert_eq!(metadata.room_id.as_deref(), Some("42"));
        assert_eq!(metadata.sender_id.as_deref(), Some("operator"));
        assert_eq!(metadata.message_count, 1);
    }

    #[test]
    fn legacy_message_file_remains_unattributed() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        store
            .append("legacy", &ChatMessage::user("pre-metadata"))
            .unwrap();

        let metadata = (&store as &dyn SessionBackend)
            .get_session_metadata("legacy")
            .unwrap();
        assert!(metadata.agent_alias.is_none());
        assert!(metadata.channel_id.is_none());
    }

    #[test]
    fn agent_attribution_lifecycle_updates_sidecars() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        for key in ["one", "two"] {
            backend.append(key, &ChatMessage::user(key)).unwrap();
            backend.set_session_agent_alias(key, "rowan").unwrap();
        }

        assert_eq!(backend.count_agent_attribution("rowan").unwrap(), 2);
        assert_eq!(
            backend.rename_agent_attribution("rowan", "sable").unwrap(),
            2
        );
        assert_eq!(backend.count_agent_attribution("rowan").unwrap(), 0);
        assert_eq!(backend.count_agent_attribution("sable").unwrap(), 2);
        assert_eq!(backend.clear_agent_attribution("sable").unwrap(), 2);
        assert_eq!(backend.count_agent_attribution("sable").unwrap(), 0);
    }

    #[test]
    fn ownership_claim_materializes_an_empty_transcript() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;

        backend
            .set_session_agent_alias("claimed-before-first-message", "rowan")
            .unwrap();

        let transcript = store.session_path("claimed-before-first-message");
        assert!(transcript.exists());
        assert_eq!(std::fs::metadata(transcript).unwrap().len(), 0);
        let metadata = backend
            .get_session_metadata("claimed-before-first-message")
            .unwrap();
        assert_eq!(metadata.agent_alias.as_deref(), Some("rowan"));
        assert_eq!(metadata.message_count, 0);
    }

    #[test]
    fn delete_session_removes_ownership_sidecar() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        backend
            .append("owned", &ChatMessage::user("private"))
            .unwrap();
        backend.set_session_agent_alias("owned", "rowan").unwrap();
        let metadata_path = store.metadata_path("owned");
        assert!(metadata_path.exists());

        assert!(backend.delete_session("owned").unwrap());
        assert!(!metadata_path.exists());
        assert!(!backend.session_exists("owned"));
    }

    /// While alive, the platform refuses to unlink `refused`, the way an
    /// immutable file or a Windows sharing restriction refuses a delete.
    struct UnlinkRefusal;

    impl UnlinkRefusal {
        fn of(refused: PathBuf) -> Self {
            BEFORE_SESSION_UNLINK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |path| {
                    if path == refused {
                        Err(std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "unlink refused by the test",
                        ))
                    } else {
                        Ok(())
                    }
                }));
            });
            Self
        }
    }

    impl Drop for UnlinkRefusal {
        fn drop(&mut self) {
            BEFORE_SESSION_UNLINK.with(|hook| *hook.borrow_mut() = None);
        }
    }

    /// Agent A's transcript on `discord.ops`, explicitly owned.
    fn session_owned_by_a(store: &SessionStore) {
        use crate::session_backend::SessionContext;
        store
            .append("owned", &ChatMessage::user("agent A's private history"))
            .unwrap();
        store.set_session_agent_alias("owned", "agent-a").unwrap();
        store
            .set_session_context(
                "owned",
                SessionContext {
                    channel_id: Some("discord.ops"),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    /// Agent B's inbound turn after A is disabled: B is the sole enabled agent
    /// and owns `discord.ops`, so it adopts unattributed transcripts. It must
    /// neither claim the key nor read anything through it.
    fn assert_sole_agent_b_is_refused(store: &SessionStore) {
        use crate::session_backend::{
            SessionClaimGrant, SessionOwnerClaim, SessionOwnershipDenial,
        };
        let foreign = SessionOwnershipDenial::ForeignAgent("agent-a".into());
        let channels = BTreeSet::from(["discord.ops".to_string()]);
        let grant = SessionClaimGrant {
            channels: channels.clone(),
            adopt_unattributed: true,
        };
        let claim = store
            .claim_session_with_authority("owned", "agent-b", &move |effect| effect(&grant))
            .unwrap();
        assert_eq!(claim, SessionOwnerClaim::Foreign(foreign.clone()));
        match store
            .load_with_authority("owned", "agent-b", &move |effect| effect(&channels))
            .unwrap()
        {
            ScopedSessionAccess::Denied(denial) => assert_eq!(denial, foreign),
            ScopedSessionAccess::Granted(history) => {
                panic!("agent B hydrated the key: {history:?}")
            }
            ScopedSessionAccess::Missing => panic!("the key lost its owner's claim"),
        }
        assert_eq!(
            store.get_session_agent_alias("owned").unwrap().as_deref(),
            Some("agent-a"),
            "the refused claim must not rewrite the owner"
        );
    }

    #[test]
    fn a_transcript_that_survives_a_failed_delete_keeps_its_owner() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        session_owned_by_a(&store);

        {
            let _refusal = UnlinkRefusal::of(store.session_path("owned"));
            assert!(store.delete_session("owned").is_err());
        }

        // The refusal has cleared. The transcript survived, and so did its owner.
        assert_eq!(store.load("owned")[0].content, "agent A's private history");
        assert_eq!(
            store.get_session_agent_alias("owned").unwrap().as_deref(),
            Some("agent-a")
        );
        assert_sole_agent_b_is_refused(&store);

        // A retried delete removes the pair.
        assert!(store.delete_session("owned").unwrap());
        assert!(!store.session_exists("owned"));
    }

    #[test]
    fn a_sidecar_that_survives_a_failed_delete_stays_an_unlisted_claim() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        session_owned_by_a(&store);
        store.set_trim_breadcrumb("owned", true).unwrap();

        {
            let _refusal = UnlinkRefusal::of(store.metadata_path("owned"));
            assert!(store.delete_session("owned").is_err());
        }

        // The transcript and its breadcrumb are gone; only A's sidecar is left.
        assert!(!store.session_path("owned").exists());
        assert!(!store.trim_breadcrumb_path("owned").exists());
        assert!(!store.list_sessions().contains(&"owned".to_string()));
        assert!(store.list_sessions_with_metadata().is_empty());
        assert_sole_agent_b_is_refused(&store);
        assert!(
            !store.session_path("owned").exists(),
            "the refused claim must not materialize a transcript"
        );

        // A retried delete removes the sidecar.
        assert!(store.delete_session("owned").unwrap());
        assert!(!store.session_exists("owned"));
    }

    #[test]
    fn blocked_sidecar_rename_leaves_no_live_metadata_behind() {
        // The migrated marker path is occupied by a directory, so the rename
        // cannot succeed. The transcript is already archived at that point,
        // so the sidecar must not survive as a metadata-only session.
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;
        backend
            .append("owned", &ChatMessage::user("private"))
            .unwrap();
        backend.set_session_agent_alias("owned", "rowan").unwrap();
        let sessions_dir = tmp.path().join("sessions");
        let sidecar = metadata_sidecar_path(&sessions_dir, "owned");
        assert!(sidecar.exists());
        std::fs::create_dir_all(sessions_dir.join(format!(
            "{}{}",
            sanitize_session_key("owned"),
            JSONL_SESSION_MIGRATED_METADATA_FILE_SUFFIX
        )))
        .unwrap();

        mark_metadata_sidecar_migrated(&sessions_dir, "owned").unwrap();

        assert!(!sidecar.exists());
        assert!(
            read_metadata_sidecar(&sessions_dir, "owned")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn replace_conversation_state_rolls_back_transcript_when_breadcrumb_write_fails() {
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let backend: &dyn SessionBackend = &store;

        backend
            .append("s1", &ChatMessage::user("pre-replace turn"))
            .unwrap();
        backend.set_session_trim_breadcrumb("s1", false).unwrap();

        // Force the breadcrumb half of the write to fail by occupying its
        // path with a directory: `fs::write` errors instead of replacing it.
        let breadcrumb_path = store.trim_breadcrumb_path("s1");
        std::fs::remove_file(&breadcrumb_path).unwrap();
        std::fs::create_dir(&breadcrumb_path).unwrap();

        let result = backend.replace_conversation_state(
            "s1",
            &[ChatMessage::user(
                "replacement turn that must not land alone",
            )],
            true,
        );
        assert!(
            result.is_err(),
            "the poisoned breadcrumb path must fail the call"
        );

        // The transcript must have rolled back to its pre-replace content,
        // not the replacement that could never be paired with a committed
        // flag.
        let messages = backend.load("s1");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].content, "pre-replace turn");
    }
    #[test]
    fn live_authority_resolves_after_actual_storage_wait() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;
        for operation in ["load", "append", "list", "claim"] {
            let tmp = tempfile::tempdir().unwrap();
            let store = Arc::new(SessionStore::new(tmp.path()).unwrap());
            store
                .append("legacy", &ChatMessage::user("private bytes"))
                .unwrap();
            store
                .set_session_context(
                    "legacy",
                    crate::session_backend::SessionContext {
                        channel_id: Some("discord.owner"),
                        ..Default::default()
                    },
                )
                .unwrap();
            let policy = Arc::new(parking_lot::RwLock::new(BTreeSet::from([
                "discord.owner".to_string()
            ])));
            let blocked = store.mutation_lock.lock();
            let (entered_tx, entered_rx) = mpsc::channel();
            let worker_store = Arc::clone(&store);
            let worker_policy = Arc::clone(&policy);
            let worker = std::thread::spawn(move || {
                let claim_policy = Arc::clone(&worker_policy);
                let claim_entered_tx = entered_tx.clone();
                let claim_authority =
                    move |effect: &mut dyn FnMut(&crate::session_backend::SessionClaimGrant)| {
                        let channels = claim_policy.read().clone();
                        claim_entered_tx.send(()).unwrap();
                        effect(&crate::session_backend::SessionClaimGrant {
                            channels,
                            adopt_unattributed: false,
                        });
                    };
                let authority = move |effect: &mut dyn FnMut(&BTreeSet<String>)| {
                    let grant = worker_policy.read();
                    entered_tx.send(()).unwrap();
                    effect(&grant);
                };
                match operation {
                    "load" => assert!(matches!(
                        worker_store
                            .load_with_authority("legacy", "owner", &authority)
                            .unwrap(),
                        ScopedSessionAccess::Denied(_)
                    )),
                    "append" => assert!(matches!(
                        worker_store
                            .append_with_authority(
                                "legacy",
                                &ChatMessage::user("forbidden"),
                                "owner",
                                &authority
                            )
                            .unwrap(),
                        ScopedSessionAccess::Denied(_)
                    )),
                    "list" => assert!(
                        worker_store
                            .list_with_authority("owner", &authority)
                            .unwrap()
                            .is_empty()
                    ),
                    "claim" => assert!(matches!(
                        worker_store
                            .claim_session_with_authority("legacy", "owner", &claim_authority)
                            .unwrap(),
                        crate::session_backend::SessionOwnerClaim::Foreign(_)
                    )),
                    _ => unreachable!(),
                }
            });
            assert!(
                entered_rx.recv_timeout(Duration::from_millis(50)).is_err(),
                "policy must not be captured ahead of storage"
            );
            policy.write().clear();
            drop(blocked);
            worker.join().unwrap();
            assert_eq!(store.load("legacy").len(), 1);
            assert_eq!(store.get_session_agent_alias("legacy").unwrap(), None);
            let grant = BTreeSet::from(["discord.owner".to_string()]);
            assert!(matches!(
                store.load_if_owned("legacy", "owner", &grant).unwrap(),
                ScopedSessionAccess::Granted(_)
            ));
            assert!(matches!(
                store
                    .append_if_owned("legacy", &ChatMessage::user("allowed"), "owner", &grant)
                    .unwrap(),
                ScopedSessionAccess::Granted(())
            ));
        }
    }

    /// A transcript master wrote on the channel path has no ownership sidecar
    /// at all. After the upgrade the sole enabled agent adopts it inside the
    /// claim, which materializes the sidecar; with several enabled agents the
    /// claim refuses with the unattributed denial and writes nothing.
    #[test]
    fn claim_adopts_sidecar_less_transcript_only_for_the_sole_agent() {
        use crate::session_backend::{
            SessionClaimGrant, SessionContext, SessionOwnerClaim, SessionOwnershipDenial,
        };
        let tmp = TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        store
            .append("legacy", &ChatMessage::user("pre-upgrade turn"))
            .unwrap();
        assert!(store.session_path("legacy").exists());
        assert!(
            !store.metadata_path("legacy").exists(),
            "master-shaped: no ownership sidecar"
        );

        let refusing = |effect: &mut dyn FnMut(&SessionClaimGrant)| {
            effect(&SessionClaimGrant::default());
        };
        assert_eq!(
            store
                .claim_session_with_authority("legacy", "solo", &refusing)
                .unwrap(),
            SessionOwnerClaim::Foreign(SessionOwnershipDenial::Unattributed)
        );
        assert!(!store.metadata_path("legacy").exists());
        assert_eq!(store.load("legacy").len(), 1);

        let adopting = |effect: &mut dyn FnMut(&SessionClaimGrant)| {
            effect(&SessionClaimGrant {
                adopt_unattributed: true,
                ..SessionClaimGrant::default()
            });
        };
        assert_eq!(
            store
                .claim_session_with_authority("legacy", "solo", &adopting)
                .unwrap(),
            SessionOwnerClaim::Claimed
        );
        assert!(store.metadata_path("legacy").exists());
        assert_eq!(
            store.get_session_agent_alias("legacy").unwrap().as_deref(),
            Some("solo")
        );
        assert_eq!(store.load("legacy")[0].content, "pre-upgrade turn");
        assert_eq!(
            store
                .claim_session_with_authority("legacy", "other", &adopting)
                .unwrap(),
            SessionOwnerClaim::Foreign(SessionOwnershipDenial::ForeignAgent("solo".into()))
        );
        store
            .append("channel-legacy", &ChatMessage::user("ops turn"))
            .unwrap();
        store
            .set_session_context(
                "channel-legacy",
                SessionContext {
                    channel_id: Some("discord.ops"),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            store
                .claim_session_with_authority("channel-legacy", "solo", &adopting)
                .unwrap(),
            SessionOwnerClaim::Foreign(SessionOwnershipDenial::ForeignChannel(
                "discord.ops".into()
            ))
        );
    }
}

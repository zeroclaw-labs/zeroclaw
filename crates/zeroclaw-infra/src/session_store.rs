//! JSONL-based session persistence for channel conversations.

use crate::session_backend::{
    SessionBackend, SessionDeletionAdmission, SessionDeletionAuthorization,
    SessionDeletionCandidate,
};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use zeroclaw_api::model_provider::ChatMessage;
pub use zeroclaw_api::session_keys::sanitize_session_key;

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

/// Deletions, resets and other non-appending changes of each transcript file in
/// this process.
static TRANSCRIPT_RESETS: OnceLock<parking_lot::Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();

fn transcript_resets(path: &Path) -> u64 {
    let resets = TRANSCRIPT_RESETS.get_or_init(Default::default).lock();
    resets.get(path).copied().unwrap_or(0)
}

fn note_transcript_reset(path: PathBuf) {
    let mut resets = TRANSCRIPT_RESETS.get_or_init(Default::default).lock();
    *resets.entry(path).or_insert(0) += 1;
}

/// Call once `next` has replaced `previous` at `path`. A file that no longer
/// starts with what it held before can grow back into bytes a cursor saw.
fn note_unless_extended(path: &Path, previous: std::io::Result<Vec<u8>>, next: &[u8]) {
    let extended = match previous {
        Ok(previous) => next.starts_with(&previous),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    };
    if !extended {
        note_transcript_reset(path.to_path_buf());
    }
}

fn prefix_cursor(bytes: &[u8], resets: u64) -> crate::session_backend::TranscriptCursor {
    use sha2::{Digest, Sha256};
    crate::session_backend::TranscriptCursor(crate::session_backend::CursorKind::Prefix {
        bytes: bytes.len(),
        digest: Sha256::digest(bytes).into(),
        resets,
    })
}

/// What follows the prefix `seen` was taken from, unless the file was reset or
/// no longer starts with those bytes.
fn bytes_after<'a>(
    bytes: &'a [u8],
    seen: &crate::session_backend::TranscriptCursor,
    resets: u64,
) -> Option<&'a [u8]> {
    let crate::session_backend::CursorKind::Prefix { bytes: length, .. } = seen.0 else {
        return None;
    };
    (bytes.len() >= length && prefix_cursor(&bytes[..length], resets) == *seen)
        .then(|| &bytes[length..])
}

fn parse_rows(bytes: &[u8]) -> std::io::Result<Vec<ChatMessage>> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .map(|line| {
            serde_json::from_slice(line)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        })
        .collect()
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

    /// The transcript file as bytes; empty when there is none.
    fn transcript_bytes(&self, session_key: &str) -> std::io::Result<Vec<u8>> {
        let path = self.session_path(session_key);
        if !is_regular_jsonl_session_file(&path) {
            return Ok(Vec::new());
        }
        std::fs::read(path)
    }

    /// Compute the file path for a session key, sanitizing for filesystem safety.
    fn session_path(&self, session_key: &str) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.jsonl", sanitize_session_key(session_key)))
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
        let guard = self.mutation_guard()?;
        self.set_trim_breadcrumb_locked(&guard, session_key, present)
    }

    fn set_trim_breadcrumb_locked(
        &self,
        _guard: &parking_lot::MutexGuard<'_, MutationState>,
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
        let mut next = Vec::new();
        for msg in messages {
            serde_json::to_writer(&mut next, msg)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
            next.push(b'\n');
        }
        let mut temp = tempfile::Builder::new().make_in(&self.sessions_dir, create_staging_file)?;
        temp.write_all(&next)?;

        temp.as_file().sync_all()?;
        let previous = std::fs::read(&path);
        persist(temp, &path)?;
        note_unless_extended(&path, previous, &next);
        Ok(())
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
        note_transcript_reset(self.session_path(session_key));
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
        let crumb_path = self.trim_breadcrumb_path(session_key);
        note_transcript_reset(path.clone());
        if !is_regular_jsonl_session_file(&path) {
            let had_crumb = crumb_path.exists();
            let _ = std::fs::remove_file(&crumb_path);
            return Ok(had_crumb);
        }
        let append_paths = append_observation_paths(guard, &path);
        std::fs::remove_file(&path)?;
        invalidate_transcript_observations(guard, &path, append_paths);
        let _ = std::fs::remove_file(crumb_path);
        Ok(true)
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
                name.strip_suffix(".jsonl").map(String::from)
            })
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

    fn append_identified(
        &self,
        session_key: &str,
        message: &ChatMessage,
    ) -> std::io::Result<Option<crate::session_backend::TranscriptCursor>> {
        let _guard = self.mutation_guard()?;
        self.append_unlocked(session_key, message)?;
        // The row is written: failing to name it must not report it as lost.
        let resets = transcript_resets(&self.session_path(session_key));
        Ok(self
            .transcript_bytes(session_key)
            .ok()
            .map(|bytes| prefix_cursor(&bytes, resets)))
    }

    fn remove_identified(
        &self,
        session_key: &str,
        row: &crate::session_backend::TranscriptCursor,
        message: &ChatMessage,
    ) -> std::io::Result<crate::session_backend::RowRemoval> {
        use crate::session_backend::RowRemoval;
        let _guard = self.mutation_guard()?;
        let path = self.session_path(session_key);
        let bytes = self.transcript_bytes(session_key)?;
        let resets = transcript_resets(&path);
        // The prefix the row ends must be intact, byte for byte.
        let Some(later) = bytes_after(&bytes, row, resets) else {
            return Ok(RowRemoval::Unidentified);
        };
        let through_row = &bytes[..bytes.len() - later.len()];
        let body = through_row.strip_suffix(b"\n").unwrap_or(through_row);
        let start = body
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        let holds = parse_rows(&body[start..])?
            .first()
            .is_some_and(|found| found.role == message.role && found.content == message.content);
        if !holds {
            return Ok(RowRemoval::Unidentified);
        }
        let remaining = [&bytes[..start], later].concat();
        let mut temp = tempfile::Builder::new().make_in(&self.sessions_dir, create_staging_file)?;
        temp.write_all(&remaining)?;
        temp.as_file().sync_all()?;
        publish_staged_rewrite(temp, &path)?;
        note_unless_extended(&path, Ok(bytes.clone()), &remaining);
        Ok(RowRemoval::Removed {
            cursor: later
                .is_empty()
                .then(|| prefix_cursor(&remaining, transcript_resets(&path))),
        })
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

    /// Holds the mutation guard across the read, the decision and the write.
    /// The guard is shared by every store over this directory in this process;
    /// it does not serialize another process.
    fn reconcile_conversation_state(
        &self,
        session_key: &str,
        decide: &mut crate::session_backend::ConversationDecision<'_>,
    ) -> std::io::Result<()> {
        use crate::session_backend::ConversationReconciliation;
        // A first look without the guard: a transcript that needs no
        // correction neither blocks writers nor needs a writable directory.
        let messages = self.try_load(session_key)?;
        if messages.is_empty() {
            return Ok(());
        }
        let breadcrumb = self.get_trim_breadcrumb(session_key)?;
        if matches!(
            decide(messages, breadcrumb),
            ConversationReconciliation::Unchanged
        ) {
            return Ok(());
        }
        let guard = self.mutation_guard()?;
        let messages = self.try_load(session_key)?;
        if messages.is_empty() {
            // Gone since the first look: say so, and write nothing.
            decide(messages, None);
            return Ok(());
        }
        let breadcrumb = self.get_trim_breadcrumb(session_key)?;
        match decide(messages, breadcrumb) {
            ConversationReconciliation::Unchanged => Ok(()),
            ConversationReconciliation::Amend {
                append,
                breadcrumb_present,
            } => {
                if let Some(message) = append {
                    self.append_unlocked(session_key, &message)?;
                }
                match breadcrumb_present {
                    Some(present) => self.set_trim_breadcrumb_locked(&guard, session_key, present),
                    None => Ok(()),
                }
            }
            ConversationReconciliation::Replace {
                messages,
                breadcrumb_present,
            } => self.replace_locked(&guard, session_key, &messages, breadcrumb_present),
        }
    }

    fn read_conversation(
        &self,
        session_key: &str,
    ) -> std::io::Result<crate::session_backend::ConversationView> {
        let _guard = self.mutation_guard()?;
        let messages = self.try_load(session_key)?;
        Ok(crate::session_backend::ConversationView {
            breadcrumb_present: self.get_trim_breadcrumb(session_key)?,
            cursor: prefix_cursor(
                &self.transcript_bytes(session_key)?,
                transcript_resets(&self.session_path(session_key)),
            ),
            messages,
        })
    }

    fn write_conversation_view(
        &self,
        session_key: &str,
        seen: &crate::session_backend::TranscriptCursor,
        messages: &[ChatMessage],
        breadcrumb_present: bool,
    ) -> std::io::Result<crate::session_backend::ViewWrite> {
        use crate::session_backend::ViewWrite;
        let guard = self.mutation_guard()?;
        if !is_regular_jsonl_session_file(&self.session_path(session_key)) {
            return Ok(ViewWrite::Missing);
        }
        let bytes = self.transcript_bytes(session_key)?;
        let resets = transcript_resets(&self.session_path(session_key));
        let Some(later) = bytes_after(&bytes, seen, resets) else {
            return Ok(ViewWrite::Stale);
        };
        let kept = parse_rows(later)?;
        let mut merged = messages.to_vec();
        merged.extend_from_slice(&kept);
        self.replace_locked(&guard, session_key, &merged, breadcrumb_present)?;
        let mut written = self.transcript_bytes(session_key)?;
        // The cursor ends before the rows that were kept.
        let lines: usize = written
            .split_inclusive(|byte| *byte == b'\n')
            .take(messages.len())
            .map(<[u8]>::len)
            .sum();
        written.truncate(lines);
        // Read again: the rewrite above may itself have counted.
        let resets = transcript_resets(&self.session_path(session_key));
        Ok(ViewWrite::Written {
            cursor: prefix_cursor(&written, resets),
            kept,
        })
    }

    fn advance_cursor(
        &self,
        session_key: &str,
        seen: &crate::session_backend::TranscriptCursor,
        written: &[ChatMessage],
    ) -> std::io::Result<Option<crate::session_backend::TranscriptCursor>> {
        let _guard = self.mutation_guard()?;
        let bytes = self.transcript_bytes(session_key)?;
        let resets = transcript_resets(&self.session_path(session_key));
        let Some(later) = bytes_after(&bytes, seen, resets) else {
            return Ok(None);
        };
        Ok(
            crate::session_backend::same_rows(&parse_rows(later)?, written)
                .then(|| prefix_cursor(&bytes, resets)),
        )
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

    fn get_session_trim_breadcrumb(&self, session_key: &str) -> std::io::Result<Option<bool>> {
        self.get_trim_breadcrumb(session_key)
    }

    fn update_last(&self, session_key: &str, message: &ChatMessage) -> std::io::Result<bool> {
        self.update_last(session_key, message)
    }

    fn list_sessions(&self) -> Vec<String> {
        self.list_sessions()
    }

    fn list_sessions_with_metadata(&self) -> Vec<crate::session_backend::SessionMetadata> {
        use chrono::{DateTime, Utc};
        self.list_sessions()
            .into_iter()
            .map(|key| {
                let last_activity: DateTime<Utc> = self
                    .session_mtime(&key)
                    .map(DateTime::<Utc>::from)
                    .unwrap_or_else(Utc::now);
                crate::session_backend::SessionMetadata {
                    name: None,
                    title: None,
                    created_at: last_activity,
                    last_activity,
                    message_count: 0,
                    key,
                    agent_alias: None,
                    channel_id: None,
                    room_id: None,
                    sender_id: None,
                    principal_id: None,
                }
            })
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

    /// Quick existence probe using the same regular-file policy as the other
    /// JSONL session operations.
    fn session_exists(&self, session_key: &str) -> bool {
        is_regular_jsonl_session_file(&self.session_path(session_key))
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
    fn reconcile_holds_off_a_second_writer_until_it_has_written() {
        use crate::session_backend::{ConversationReconciliation, SessionBackend};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let other = SessionStore::new(tmp.path()).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("old")).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::assistant("kept")).unwrap();

        let mut calls = 0;
        store
            .reconcile_conversation_state("s", &mut |messages, _| {
                calls += 1;
                if calls == 2 {
                    assert!(
                        other.mutation_lock.try_lock().is_none(),
                        "no writer may get in between the read and the write"
                    );
                }
                ConversationReconciliation::Replace {
                    messages: messages[1..].to_vec(),
                    breadcrumb_present: false,
                }
            })
            .unwrap();

        assert_eq!(calls, 2);
        assert_eq!(SessionBackend::try_load(&store, "s").unwrap().len(), 1);
    }

    #[test]
    fn reconcile_leaves_the_transcript_when_its_write_fails() {
        use crate::session_backend::{ConversationReconciliation, SessionBackend};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("old")).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::assistant("kept")).unwrap();

        let mut calls = 0;
        let outcome = store.reconcile_conversation_state("s", &mut |messages, _| {
            calls += 1;
            if calls == 2 {
                // A directory where the flag file goes makes its write fail.
                std::fs::create_dir(store.trim_breadcrumb_path("s")).unwrap();
            }
            ConversationReconciliation::Replace {
                messages: messages[1..].to_vec(),
                breadcrumb_present: false,
            }
        });

        assert!(outcome.is_err());
        assert_eq!(SessionBackend::try_load(&store, "s").unwrap().len(), 2);
    }

    #[test]
    fn reconcile_reports_a_transcript_deleted_after_its_first_look() {
        use crate::session_backend::{ConversationReconciliation, SessionBackend};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        let other = SessionStore::new(tmp.path()).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("old")).unwrap();

        let mut seen = Vec::new();
        store
            .reconcile_conversation_state("s", &mut |messages, _| {
                if seen.is_empty() {
                    SessionBackend::delete_session(&other, "s").unwrap();
                }
                seen.push(messages.len());
                ConversationReconciliation::Replace {
                    messages,
                    breadcrumb_present: false,
                }
            })
            .unwrap();

        assert_eq!(seen, [1, 0]);
        assert!(SessionBackend::try_load(&store, "s").unwrap().is_empty());
    }

    fn texts(backend: &SessionStore, key: &str) -> Vec<String> {
        crate::session_backend::SessionBackend::try_load(backend, key)
            .unwrap()
            .into_iter()
            .map(|message| message.content)
            .collect()
    }

    #[test]
    fn a_view_write_keeps_the_rows_that_followed_the_view() {
        use crate::session_backend::{SessionBackend, ViewWrite};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        for text in ["old", "same", "same"] {
            SessionBackend::append(&store, "s", &ChatMessage::user(text)).unwrap();
        }
        let view = store.read_conversation("s").unwrap();
        // Identical to the last row seen: content cannot tell them apart.
        SessionBackend::append(&store, "s", &ChatMessage::user("same")).unwrap();

        let outcome = store
            .write_conversation_view("s", &view.cursor, &[ChatMessage::user("same")], false)
            .unwrap();

        let ViewWrite::Written { cursor, kept } = outcome else {
            panic!("expected a write, got {outcome:?}");
        };
        assert_eq!(kept.len(), 1);
        assert_eq!(texts(&store, "s"), ["same", "same"]);
        assert!(store.advance_cursor("s", &cursor, &[]).unwrap().is_none());
        assert!(store.advance_cursor("s", &cursor, &kept).unwrap().is_some());
    }

    #[test]
    fn a_view_of_a_reset_or_deleted_session_writes_nothing() {
        use crate::session_backend::{SessionBackend, ViewWrite};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("before")).unwrap();
        let view = store.read_conversation("s").unwrap();

        SessionBackend::clear_messages(&store, "s").unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("after the reset")).unwrap();
        let outcome = store
            .write_conversation_view("s", &view.cursor, &[ChatMessage::user("before")], false)
            .unwrap();
        assert!(matches!(outcome, ViewWrite::Stale), "{outcome:?}");
        assert_eq!(texts(&store, "s"), ["after the reset"]);

        SessionBackend::delete_session(&store, "s").unwrap();
        let outcome = store
            .write_conversation_view("s", &view.cursor, &[ChatMessage::user("before")], false)
            .unwrap();
        assert!(matches!(outcome, ViewWrite::Missing), "{outcome:?}");
        assert!(SessionBackend::list_sessions(&store).is_empty());
    }

    #[test]
    fn an_empty_view_does_not_outlive_a_reset_or_deletion() {
        use crate::session_backend::{SessionBackend, ViewWrite};
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();
        // Taken before the session exists: still valid once it does.
        let before = store.read_conversation("s").unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("first")).unwrap();
        assert!(
            store
                .advance_cursor("s", &before.cursor, &[ChatMessage::user("first")])
                .unwrap()
                .is_some()
        );

        SessionBackend::clear_messages(&store, "s").unwrap();
        let emptied = store.read_conversation("s").unwrap();
        SessionBackend::append(&store, "s", &ChatMessage::user("second")).unwrap();
        SessionBackend::clear_messages(&store, "s").unwrap();
        let outcome = store
            .write_conversation_view("s", &emptied.cursor, &[ChatMessage::user("old")], false)
            .unwrap();
        assert!(matches!(outcome, ViewWrite::Stale), "{outcome:?}");
        assert!(
            store
                .advance_cursor("s", &emptied.cursor, &[])
                .unwrap()
                .is_none()
        );

        let empty_again = store.read_conversation("s").unwrap();
        SessionBackend::delete_session(&store, "s").unwrap();
        assert!(
            store
                .advance_cursor("s", &empty_again.cursor, &[])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn reconcile_creates_nothing_for_a_missing_session() {
        use crate::session_backend::SessionBackend;
        let tmp = tempfile::TempDir::new().unwrap();
        let store = SessionStore::new(tmp.path()).unwrap();

        store
            .reconcile_conversation_state("absent", &mut |_, _| {
                panic!("there is nothing to decide about")
            })
            .unwrap();

        assert!(SessionBackend::list_sessions(&store).is_empty());
    }
}

//! Operator-only identity file recovery. The writer only knows the public key.
//! Each entry is a durable *before-image*, never an instruction to replay a write.

use crate::helpers::filesystem_boundary::{
    open_absolute_dir_nofollow, open_dir_nofollow, open_file_nofollow, write_file_atomic,
};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, DirBuilder, OpenOptions};
use hpke::{
    Deserializable, Kem, OpModeR, OpModeS, Serializable, aead::ChaCha20Poly1305, kdf::HkdfSha256,
    kem::X25519HkdfSha256,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{ErrorKind, Read},
    path::Path,
};
use zeroclaw_config::policy::{IDENTITY_HISTORY_DIR, SecurityPolicy};
use zeroize::Zeroizing;

type Suite = X25519HkdfSha256;
const MAX_BYTES: usize = 1024 * 1024;
// Leave room for the encrypted envelope and base64 expansion. The next
// version must fit too so it can be saved when undoing this write.
const MAX_TEXT: usize = 750 * 1024;
const LIFETIME: i64 = 30 * 86400;
const JOURNAL: &str = "versions.json";
const INFO: &[u8] = b"zeroclaw identity history v1";

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
enum Name {
    Soul,
    Agents,
}

impl Name {
    fn leaf(self) -> &'static str {
        match self {
            Self::Soul => "SOUL.md",
            Self::Agents => "AGENTS.md",
        }
    }

    fn candidate(leaf: &Path) -> Option<Self> {
        [Self::Soul, Self::Agents]
            .into_iter()
            .find(|name| leaf.as_os_str().eq_ignore_ascii_case(name.leaf()))
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    file: Name,
    id: u64,
    time: i64,
    encapsulated: String,
    sealed: String,
}

impl Entry {
    fn context(&self, workspace: &str) -> String {
        format!("{workspace}/{}/{}/{}", self.file.leaf(), self.id, self.time)
    }
}

#[derive(Serialize, Deserialize)]
struct Journal {
    recipient: String,
    enabled: bool,
    next: u64,
    entries: Vec<Entry>,
}

impl Journal {
    fn prune(&mut self, now: i64) -> bool {
        let before = self.entries.len();
        // A clock correction can put a recent entry ahead of wall time.
        // Byte-based eviction still applies in insertion order.
        self.entries
            .retain(|e| e.time > now.saturating_sub(LIFETIME));
        before != self.entries.len()
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn private_child(parent: &Dir, name: &str, create: bool) -> Result<Option<Dir>> {
    if create {
        let builder = DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use cap_std::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        if let Err(e) = parent.create_dir_with(name, &builder)
            && e.kind() != ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
    } else if missing(parent, name)? {
        return Ok(None);
    }
    let child = open_dir_nofollow(parent, Path::new(name))?;
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        let m = child.dir_metadata()?;
        ensure!(m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o077 == 0);
    }
    Ok(Some(child))
}

fn missing(dir: &Dir, name: &str) -> Result<bool> {
    match dir.symlink_metadata(name) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

// Lock a stable sibling, since publishing the journal replaces its inode.
// Never retain the lock while waiting for an operator at the terminal.
struct Store {
    dir: Dir,
    workspace: String,
    _lock: std::fs::File,
}

impl Store {
    fn open(policy: &SecurityPolicy, create: bool) -> Result<Option<Self>> {
        let Some(data) = policy.data_dir.as_deref() else {
            return Ok(None);
        };
        if !create && !data.join(IDENTITY_HISTORY_DIR).try_exists()? {
            return Ok(None);
        }
        let path = policy.workspace_dir.canonicalize()?;
        let canonical_data = data.canonicalize()?;
        ensure!(!canonical_data.join(IDENTITY_HISTORY_DIR).starts_with(&path));
        let parent = open_absolute_dir_nofollow(&canonical_data)?;
        let Some(parent) = private_child(&parent, IDENTITY_HISTORY_DIR, create)? else {
            return Ok(None);
        };
        let workspace = hex::encode(Sha256::digest(path.as_os_str().as_encoded_bytes()));
        Self::bind(&parent, workspace, create)
    }

    fn bind(parent: &Dir, workspace: String, create: bool) -> Result<Option<Self>> {
        let Some(dir) = private_child(parent, &workspace, create)? else {
            return Ok(None);
        };
        let mut opts = OpenOptions::new();
        opts.create(true)
            .read(true)
            .write(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let lock = dir.open_with("lock", &opts)?.into_std();
        ensure!(lock.metadata()?.is_file());
        lock.lock()?;
        // Atomic publication can leave encrypted staging files on process death.
        for entry in dir.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(s) = name.to_str()
                && s.starts_with(".zeroclaw-write-")
                && s.ends_with(".tmp")
            {
                dir.remove_file(name)?;
            }
        }
        Ok(Some(Self {
            dir,
            workspace,
            _lock: lock,
        }))
    }

    fn read(&self) -> Result<Option<Journal>> {
        if missing(&self.dir, JOURNAL)? {
            return Ok(None);
        }
        let mut data = Vec::new();
        open_file_nofollow(&self.dir, Path::new(JOURNAL))?
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut data)?;
        ensure!(data.len() <= MAX_BYTES);
        let mut journal: Journal = serde_json::from_slice(&data)?;
        if journal.prune(now()) {
            self.save(&journal)?;
        }
        Ok(Some(journal))
    }

    fn save(&self, journal: &Journal) -> Result<()> {
        let bytes = serde_json::to_vec(journal)?;
        ensure!(bytes.len() <= MAX_BYTES);
        write_file_atomic(&self.dir, Path::new(JOURNAL), &bytes)?;
        self.sync_directory()
    }

    fn sync_directory(&self) -> Result<()> {
        #[cfg(unix)]
        {
            // A capability may be an O_PATH descriptor on Linux. Acquire
            // a syncable descriptor relative to that same bound directory.
            use rustix::fs::{Mode, OFlags, fsync, openat};
            fsync(openat(
                &self.dir,
                ".",
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?)?;
        }
        Ok(())
    }

    fn preserve(&self, j: &mut Journal, file: Name, previous: &[u8]) -> Result<()> {
        let public = <Suite as Kem>::PublicKey::from_bytes(&STANDARD.decode(&j.recipient)?)?;
        let mut entry = Entry {
            file,
            id: j.next,
            time: now(),
            encapsulated: String::new(),
            sealed: String::new(),
        };
        let (enc, ciphertext) = hpke::single_shot_seal::<ChaCha20Poly1305, HkdfSha256, Suite>(
            &OpModeS::Base,
            &public,
            INFO,
            previous,
            entry.context(&self.workspace).as_bytes(),
        )?;
        entry.encapsulated = STANDARD.encode(enc.to_bytes());
        entry.sealed = STANDARD.encode(ciphertext);
        j.next = j.next.checked_add(1).ok_or_else(unavailable)?;
        j.entries.push(entry);
        // Exact serialized limit includes metadata and both files. Evict a
        // prefix in one pass. An oversized new entry never loses older data.
        let mut size = serde_json::to_vec(&j)?.len();
        let mut remove = 0;
        for old in &j.entries {
            if size <= MAX_BYTES {
                break;
            }
            size -= serde_json::to_vec(old)?.len() + 1;
            remove += 1;
        }
        ensure!(remove < j.entries.len());
        j.entries.drain(..remove);
        self.save(j)
    }
}

fn unavailable() -> anyhow::Error {
    anyhow::Error::msg(crate::i18n::get_required_tool_string(
        "tool-identity-history-unavailable",
    ))
}

/// Run independently of the capture switch, including for retired workspaces.
pub fn prune(data: &Path) -> Result<()> {
    if !data.join(IDENTITY_HISTORY_DIR).try_exists()? {
        return Ok(());
    }
    let data = open_absolute_dir_nofollow(&data.canonicalize()?)?;
    let Some(parent) = private_child(&data, IDENTITY_HISTORY_DIR, false)? else {
        return Ok(());
    };
    let mut failed = false;
    for entry in parent.entries()? {
        let Some(id) = entry?.file_name().into_string().ok() else {
            continue;
        };
        if id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            failed |= Store::bind(&parent, id, false)
                .and_then(|store| {
                    if let Some(store) = store {
                        store.read()?;
                    }
                    Ok(())
                })
                .is_err();
        }
    }
    ensure!(!failed);
    Ok(())
}

fn readable(policy: &SecurityPolicy, path: &Path) -> bool {
    policy.is_tool_allowed("file_read")
        && policy.is_resolved_path_readable(path)
        && policy.is_file_read_pattern_allowed(path)
}

fn current(dir: &Dir, file: Name) -> Result<Vec<u8>> {
    read_current(open_file_nofollow(dir, Path::new(file.leaf()))?)
}

fn read_current(handle: cap_std::fs::File) -> Result<Vec<u8>> {
    use cap_fs_ext::MetadataExt;
    ensure!(handle.metadata()?.nlink() == 1);
    let mut bytes = Vec::new();
    handle.take(MAX_TEXT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_TEXT && std::str::from_utf8(&bytes).is_ok());
    Ok(bytes)
}

// Compare directory entries without reading either file. A missing or
// non-regular entry cannot be an alias of an existing identity file.
fn same_entry(dir: &Dir, requested: &Path, canonical: &Path) -> Result<bool> {
    use cap_fs_ext::MetadataExt;
    let identity = |leaf: &Path| match dir.symlink_metadata(leaf) {
        Ok(m) if m.is_file() => Ok(Some(m)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let (Some(a), Some(b)) = (identity(requested)?, identity(canonical)?) else {
        return Ok(false);
    };
    if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
        return Ok(false);
    }
    // Multiple links can mean either one case-insensitive entry with a
    // link elsewhere, or two distinct entries on a case-sensitive volume.
    // Only the latter is an independent write. Link safety belongs to the
    // capture read, after enrollment and permissions have been checked.
    if a.nlink() > 1 {
        let mut found = false;
        for entry in dir.entries()? {
            if entry?
                .file_name()
                .eq_ignore_ascii_case(canonical.as_os_str())
            {
                if found {
                    return Ok(false);
                }
                found = true;
            }
        }
    }
    Ok(true)
}

/// Keep the lock across read, edit and atomic replacement. No invocation
/// scope, write-only access or outstanding read approval means no capture.
pub(crate) struct Capture<'a> {
    requested: &'a Path,
    store: Store,
    file: Name,
}

impl<'a> Capture<'a> {
    pub(crate) fn begin(
        policy: &SecurityPolicy,
        dir: &Dir,
        target: &'a Path,
        admitted: bool,
    ) -> Result<Option<Self>> {
        let Some(requested) = target.file_name().map(Path::new) else {
            return Ok(None);
        };
        let Some(file) = Name::candidate(requested) else {
            return Ok(None);
        };
        if !admitted
            || policy.data_dir.is_none()
            || !readable(policy, target)
            || target.parent() != policy.workspace_dir.canonicalize().ok().as_deref()
        {
            return Ok(None);
        }
        if requested != Path::new(file.leaf()) {
            let canonical = target.with_file_name(file.leaf());
            // A distinct case variant must never touch the private store or lock.
            if !readable(policy, &canonical)
                || !policy.is_resolved_path_allowed(&canonical)
                || !same_entry(dir, requested, Path::new(file.leaf()))?
            {
                return Ok(None);
            }
        }
        let Some(store) = Store::open(policy, false)? else {
            return Ok(None);
        };
        Ok(Some(Self {
            requested,
            store,
            file,
        }))
    }

    pub(crate) fn before(&mut self, dir: &Dir, expected: Option<&[u8]>, next: &[u8]) -> Result<()> {
        // Either entry may have changed while acquiring the lock. Recheck
        // the no-follow handles and read from the very handle we compared.
        let canonical = Path::new(self.file.leaf());
        let matched = if self.requested != canonical {
            use cap_fs_ext::MetadataExt;
            match dir.symlink_metadata(canonical) {
                Ok(m) if m.is_file() => {}
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.into()),
            }
            let requested = open_file_nofollow(dir, self.requested)?;
            let identity = open_file_nofollow(dir, canonical)?;
            let a = requested.metadata()?;
            let b = identity.metadata()?;
            if (a.dev(), a.ino()) != (b.dev(), b.ino()) {
                return Ok(());
            }
            Some(requested)
        } else {
            None
        };
        let Some(mut journal) = self.store.read()?.filter(|j| j.enabled) else {
            return Ok(());
        };
        ensure!(next.len() <= MAX_TEXT && std::str::from_utf8(next).is_ok());
        let previous = Zeroizing::new(match matched {
            Some(handle) => read_current(handle)?,
            None => current(dir, self.file)?,
        });
        ensure!(expected.is_none_or(|e| e == previous.as_slice()));
        if previous.as_slice() != next {
            self.store.preserve(&mut journal, self.file, &previous)?;
        }
        Ok(())
    }
}

pub(crate) fn admitted() -> bool {
    zeroclaw_api::tool::ToolExecutionContext::current().is_some_and(|ctx| ctx.native_file_read())
}

pub(crate) fn capture_error(_: anyhow::Error) -> anyhow::Error {
    unavailable()
}

/// The local operator keeps this value offline. Only its public counterpart
/// is persisted. Never pass this value in argv, an environment variable or a tool.
pub fn generate_key() -> Zeroizing<String> {
    let (secret, _) = Suite::gen_keypair();
    Zeroizing::new(STANDARD.encode(secret.to_bytes()))
}

fn secret(key: &str) -> Result<<Suite as Kem>::PrivateKey> {
    let bytes = Zeroizing::new(STANDARD.decode(key)?);
    Ok(<Suite as Kem>::PrivateKey::from_bytes(&bytes)?)
}

pub fn enable(policy: &SecurityPolicy, key: &str) -> Result<()> {
    let recipient = STANDARD.encode(Suite::sk_to_pk(&secret(key)?).to_bytes());
    let store = Store::open(policy, true)?.ok_or_else(unavailable)?;
    let mut j = store.read()?.unwrap_or_else(|| Journal {
        recipient: recipient.clone(),
        enabled: false,
        next: 1,
        entries: vec![],
    });
    ensure!(j.recipient == recipient);
    j.enabled = true;
    store.save(&j)
}

pub fn disable(policy: &SecurityPolicy) -> Result<()> {
    if let Some(store) = Store::open(policy, false)?
        && let Some(mut j) = store.read()?
    {
        j.enabled = false;
        store.save(&j)?;
    }
    Ok(())
}

/// Remove even an unreadable journal, including the recipient. Never touch
/// workspace files. The empty lock directory can still be used by other callers.
pub fn purge(policy: &SecurityPolicy) -> Result<()> {
    purge_with_sync(policy, Store::sync_directory)
}

fn purge_with_sync(policy: &SecurityPolicy, sync: impl FnOnce(&Store) -> Result<()>) -> Result<()> {
    if let Some(store) = Store::open(policy, false)? {
        if !missing(&store.dir, JOURNAL)? {
            store.dir.remove_file(JOURNAL)?;
        }
        // A retry after a failed sync can already see the entry as absent.
        sync(&store)?;
    }
    Ok(())
}

pub struct Status {
    pub enabled: bool,
    pub enrolled: bool,
    pub versions: Vec<(u64, &'static str, i64)>,
}

pub fn status(policy: &SecurityPolicy) -> Result<Status> {
    let j = Store::open(policy, false)?
        .map(|s| s.read())
        .transpose()?
        .flatten();
    let mut versions = vec![];
    if let Some(journal) = &j {
        for e in journal.entries.iter().rev() {
            if readable(policy, &policy.workspace_dir.join(e.file.leaf())) {
                versions.push((e.id, e.file.leaf(), e.time));
            }
        }
    }
    Ok(Status {
        enabled: j.as_ref().is_some_and(|j| j.enabled),
        enrolled: j.is_some(),
        versions,
    })
}

fn access(policy: &SecurityPolicy, file: Name) -> Result<Dir> {
    let workspace = policy.workspace_dir.canonicalize()?;
    let target = workspace.join(file.leaf());
    ensure!(
        policy.can_act()
            && policy.is_tool_allowed("file_write")
            && policy.is_path_allowed(file.leaf())
            && policy.is_resolved_path_allowed(&workspace)
            && policy.is_resolved_path_allowed(&target)
            && !policy.is_runtime_config_path(&target)
            && readable(policy, &target)
    );
    open_absolute_dir_nofollow(&workspace).map_err(Into::into)
}

/// Only the local CLI may display a comparison. No Debug or serialization.
pub struct Preview {
    workspace: String,
    file: Name,
    version: u64,
    generation: u64,
    recipient: String,
    sealed: String,
    before: Zeroizing<Vec<u8>>,
    after: Zeroizing<Vec<u8>>,
}

pub fn preview(policy: &SecurityPolicy, version: u64, key: &str) -> Result<Preview> {
    let store = Store::open(policy, false)?.ok_or_else(unavailable)?;
    let j = store.read()?.ok_or_else(unavailable)?;
    ensure!(j.enabled);
    let e = j
        .entries
        .into_iter()
        .find(|e| e.id == version)
        .ok_or_else(unavailable)?;
    let dir = access(policy, e.file)?;
    let before = Zeroizing::new(current(&dir, e.file)?);
    let enc = <Suite as Kem>::EncappedKey::from_bytes(&STANDARD.decode(&e.encapsulated)?)?;
    let sk = secret(key)?;
    ensure!(STANDARD.encode(Suite::sk_to_pk(&sk).to_bytes()) == j.recipient);
    let after = Zeroizing::new(
        hpke::single_shot_open::<ChaCha20Poly1305, HkdfSha256, Suite>(
            &OpModeR::Base,
            &sk,
            &enc,
            INFO,
            &STANDARD.decode(&e.sealed)?,
            e.context(&store.workspace).as_bytes(),
        )?,
    );
    Ok(Preview {
        workspace: store.workspace,
        file: e.file,
        version,
        generation: j.next,
        recipient: j.recipient,
        sealed: e.sealed,
        before,
        after,
    })
}

impl Preview {
    pub fn comparison(&self) -> Result<(&'static str, &str, &str)> {
        Ok((
            self.file.leaf(),
            std::str::from_utf8(&self.before)?,
            std::str::from_utf8(&self.after)?,
        ))
    }

    pub fn restore(self, policy: &SecurityPolicy) -> Result<()> {
        let store = Store::open(policy, false)?.ok_or_else(unavailable)?;
        let mut j = store.read()?.ok_or_else(unavailable)?;
        ensure!(
            store.workspace == self.workspace
                && j.enabled
                && j.recipient == self.recipient
                && j.next == self.generation
                && j.entries.iter().any(|e| e.id == self.version
                    && e.file == self.file
                    && e.sealed == self.sealed)
        );
        let dir = access(policy, self.file)?;
        ensure!(current(&dir, self.file)? == *self.before, "stale preview");
        if self.before != self.after {
            store.preserve(&mut j, self.file, &self.before)?;
            // An external editor does not take our lock. Recheck after the
            // journal sync as well as before it. Never replay a restore.
            ensure!(current(&dir, self.file)? == *self.before, "stale preview");
            write_file_atomic(&dir, Path::new(self.file.leaf()), &self.after)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{file_edit::FileEditTool, file_write::FileWriteTool};
    use serde_json::json;
    use std::{fs, sync::Arc};
    use zeroclaw_api::tool::{Tool, ToolExecutionContext};
    use zeroclaw_config::autonomy::AutonomyLevel;

    fn policy(base: &Path) -> SecurityPolicy {
        let workspace_dir = base.join("workspace");
        fs::create_dir_all(&workspace_dir).unwrap();
        SecurityPolicy {
            workspace_dir,
            data_dir: Some(base.to_owned()),
            autonomy: AutonomyLevel::Supervised,
            // `SOUL.md` is a default write guardrail (RFC #6996); an operator
            // who lets the agent edit it lists it as an exception, which is
            // the only configuration where its history is captured.
            guardrail_exceptions: vec!["SOUL.md".into()],
            ..SecurityPolicy::default()
        }
    }

    async fn write(p: &SecurityPolicy, name: &str, content: &str) -> Result<()> {
        let tool = FileWriteTool::new(Arc::new(p.clone()));
        let result = ToolExecutionContext::default()
            .with_native_file_read(true)
            .run(tool.execute(json!({"path":name,"content":content})))
            .await?;
        ensure!(result.success);
        assert!(!result.output.as_str().contains("private-synthetic"));
        Ok(())
    }

    #[tokio::test]
    async fn both_tools_restart_restore_and_undo() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        let key = generate_key();
        write(&p, "SOUL.md", "before opt-in").await?;
        write(&p, "SOUL.md", "private-synthetic").await?;
        assert!(!tmp.path().join(IDENTITY_HISTORY_DIR).exists());
        enable(&p, &key)?;
        write(&p, "SOUL.md", "private-synthetic").await?;
        write(&p, "nested/SOUL.md", "a").await?;
        write(&p, "nested/SOUL.md", "b").await?;
        write(&p, "AGENTS.md", "private-synthetic alpha").await?;
        assert!(status(&p)?.versions.is_empty());
        write(&p, "SOUL.md", "new").await?;
        let tool = FileEditTool::new(Arc::new(p.clone()));
        let edit = ToolExecutionContext::default()
            .with_native_file_read(true)
            .run(tool.execute(json!({"path":"AGENTS.md","old_string":"alpha","new_string":"beta"})))
            .await?;
        assert!(edit.success && !edit.output.as_str().contains("private-synthetic"));
        let reopened = policy(tmp.path());
        assert_eq!(status(&reopened)?.versions.len(), 2);
        assert!(preview(&p, 1, &generate_key()).is_err());
        let first = preview(&reopened, 1, &key)?;
        assert_eq!(first.comparison()?, ("SOUL.md", "new", "private-synthetic"));
        first.restore(&p)?;
        assert_eq!(
            fs::read_to_string(p.workspace_dir.join("SOUL.md"))?,
            "private-synthetic"
        );
        preview(&p, 3, &key)?.restore(&p)?;
        assert_eq!(fs::read_to_string(p.workspace_dir.join("SOUL.md"))?, "new");
        preview(&p, 2, &key)?.restore(&p)?;
        assert_eq!(
            fs::read_to_string(p.workspace_dir.join("AGENTS.md"))?,
            "private-synthetic alpha"
        );
        Ok(())
    }

    #[tokio::test]
    async fn mixed_case_captures_only_the_same_workspace_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        let key = generate_key();
        enable(&p, &key)?;
        let root = &p.workspace_dir;
        fs::write(root.join("SOUL.md"), "first")?;
        fs::write(root.join("AGENTS.md"), "second")?;
        // Probe the actual filesystem rather than guessing from the OS.
        let folded = root.join("soul.md").try_exists()?;
        if !folded {
            fs::write(root.join("soul.md"), "distinct")?;
            fs::write(root.join("AgEnTs.Md"), "distinct second")?;
        }
        write(&p, "soul.md", "replacement").await?;
        let edit = FileEditTool::new(Arc::new(p.clone()));
        let result =
            ToolExecutionContext::default()
                .with_native_file_read(true)
                .run(edit.execute(
                    json!({"path":"AgEnTs.Md","old_string":"second","new_string":"edited"}),
                ))
                .await?;
        assert!(result.success);
        if folded {
            assert_eq!(status(&p)?.versions.len(), 2);
            assert_eq!(
                preview(&p, 1, &key)?.comparison()?,
                ("SOUL.md", "replacement", "first")
            );
            assert_eq!(
                preview(&p, 2, &key)?.comparison()?,
                ("AGENTS.md", "edited", "second")
            );
        } else {
            assert!(status(&p)?.versions.is_empty());
            assert_eq!(fs::read_to_string(root.join("SOUL.md"))?, "first");
            assert_eq!(fs::read_to_string(root.join("AGENTS.md"))?, "second");
            assert_eq!(fs::read_to_string(root.join("soul.md"))?, "replacement");
            assert_eq!(
                fs::read_to_string(root.join("AgEnTs.Md"))?,
                "distinct edited"
            );
            Store::open(&p, false)?
                .unwrap()
                .dir
                .write(JOURNAL, "malformed")?;
            write(&p, "soul.md", "independent").await?;
            assert_eq!(fs::read_to_string(root.join("soul.md"))?, "independent");
        }
        Ok(())
    }

    #[tokio::test]
    async fn unrelated_case_variants_do_not_require_available_history_storage() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        let root = &p.workspace_dir;
        fs::write(root.join("SOUL.md"), "first")?;
        fs::write(root.join("AGENTS.md"), "second")?;
        let folded = root.join("soul.md").try_exists()?;
        if !folded {
            fs::write(root.join("soul.md"), "separate")?;
            fs::write(root.join("agents.md"), "separate second")?;
        }
        // A file where the private directory belongs fails even as root.
        fs::write(tmp.path().join(IDENTITY_HISTORY_DIR), "unavailable")?;
        assert!(write(&p, "SOUL.md", "blocked").await.is_err());
        let written = write(&p, "soul.md", "replacement").await;
        let edit = FileEditTool::new(Arc::new(p.clone()));
        let edited =
            ToolExecutionContext::default()
                .with_native_file_read(true)
                .run(edit.execute(
                    json!({"path":"agents.md","old_string":"second","new_string":"edited"}),
                ))
                .await;
        if folded {
            assert!(written.is_err() && edited.is_err());
        } else {
            written?;
            assert!(edited?.success);
            assert_eq!(fs::read_to_string(root.join("soul.md"))?, "replacement");
            assert_eq!(
                fs::read_to_string(root.join("agents.md"))?,
                "separate edited"
            );
        }
        assert_eq!(fs::read_to_string(root.join("SOUL.md"))?, "first");
        assert_eq!(fs::read_to_string(root.join("AGENTS.md"))?, "second");
        Ok(())
    }

    #[test]
    fn purge_propagates_sync_failure_and_retries_after_unlink() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        enable(&p, &generate_key())?;
        for _ in 0..2 {
            let error = purge_with_sync(&p, |store| {
                assert!(missing(&store.dir, JOURNAL)?);
                anyhow::bail!("injected directory sync failure")
            })
            .unwrap_err();
            assert_eq!(error.to_string(), "injected directory sync failure");
        }
        purge(&p)?;
        assert!(!status(&p)?.enrolled);
        Ok(())
    }

    #[tokio::test]
    async fn stale_or_purged_preview_cannot_replace_a_file() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        let key = generate_key();
        enable(&p, &key)?;
        write(&p, "SOUL.md", "a").await?;
        write(&p, "SOUL.md", "b").await?;
        let stale = preview(&p, 1, &key)?;
        let path = p.workspace_dir.join("SOUL.md");
        fs::write(&path, "external")?;
        assert!(stale.restore(&p).is_err());
        let stale = preview(&p, 1, &key)?;
        write(&p, "SOUL.md", "c").await?;
        write(&p, "SOUL.md", "external").await?;
        assert!(stale.restore(&p).is_err());
        let stale = preview(&p, 1, &key)?;
        purge(&p)?;
        assert!(stale.restore(&p).is_err());
        assert_eq!(fs::read_to_string(path)?, "external");
        assert!(!status(&p)?.enrolled);
        Ok(())
    }

    #[tokio::test]
    async fn soul_md_stays_guardrailed_without_an_operator_exception() -> Result<()> {
        // Under the default guardrails (RFC #6996) the agent cannot write
        // `SOUL.md`, so there is nothing to capture; `AGENTS.md` is not a
        // guardrail and keeps its history.
        let tmp = tempfile::tempdir()?;
        let mut p = policy(tmp.path());
        p.guardrail_exceptions.clear();
        enable(&p, &generate_key())?;
        assert!(write(&p, "SOUL.md", "first").await.is_err());
        assert!(!p.workspace_dir.join("SOUL.md").exists());
        write(&p, "AGENTS.md", "first").await?;
        write(&p, "AGENTS.md", "second").await?;
        let versions = status(&p)?.versions;
        assert!(!versions.is_empty());
        assert!(versions.iter().all(|(_, file, _)| *file == "AGENTS.md"));
        Ok(())
    }

    #[tokio::test]
    async fn read_admission_and_policy_are_required() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut p = policy(tmp.path());
        let key = generate_key();
        enable(&p, &key)?;
        write(&p, "SOUL.md", "initial").await?;
        let tool = FileWriteTool::new(Arc::new(p.clone()));
        assert!(
            tool.execute(json!({"path":"SOUL.md","content":"unscoped"}))
                .await?
                .success
        );
        p.file_read_allowed_patterns = vec!["*.txt".into()];
        write(&p, "SOUL.md", "filtered").await?;
        p.file_read_allowed_patterns.clear();
        assert!(status(&p)?.versions.is_empty());
        write(&p, "SOUL.md", "current").await?;
        let candidate = preview(&p, 1, &key)?;
        p.excluded_tools = Some(vec!["file_read".into()]);
        assert!(preview(&p, 1, &key).is_err());
        p.excluded_tools = None;
        p.autonomy = AutonomyLevel::ReadOnly;
        assert!(candidate.restore(&p).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn isolated_and_encrypted_even_under_a_broad_root_grant() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut p = policy(tmp.path());
        p.allowed_roots.push(tmp.path().to_owned());
        let key = generate_key();
        enable(&p, &key)?;
        write(&p, "SOUL.md", "private-synthetic").await?;
        write(&p, "SOUL.md", "new").await?;
        let mut other = policy(&tmp.path().join("other"));
        other.data_dir = p.data_dir.clone();
        assert!(!status(&other)?.enrolled);
        assert!(preview(&p, 1, &key)?.restore(&other).is_err());
        let store = Store::open(&p, false)?.unwrap();
        let path = tmp
            .path()
            .join(IDENTITY_HISTORY_DIR)
            .join(store.workspace)
            .join(JOURNAL);
        let bytes = fs::read_to_string(&path)?;
        assert!(!bytes.contains("private-synthetic") && !bytes.contains(key.as_str()));
        assert!(!p.is_path_allowed(path.to_str().unwrap()));
        assert!(!p.is_resolved_path_readable(&path));
        assert!(!p.is_resolved_path_allowed(&path));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata()?.permissions().mode() & 0o077, 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn retention_is_shared_and_expiry_continues_after_disable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        let key = generate_key();
        enable(&p, &key)?;
        for name in ["SOUL.md", "AGENTS.md"] {
            fs::write(p.workspace_dir.join(name), "a".repeat(450_000))?;
            write(&p, name, "new").await?;
        }
        assert_eq!(status(&p)?.versions.len(), 1);
        assert_eq!(status(&p)?.versions[0].1, "AGENTS.md");
        disable(&p)?;
        write(&p, "AGENTS.md", "disabled").await?;
        {
            let store = Store::open(&p, false)?.unwrap();
            let mut j = store.read()?.unwrap();
            assert_eq!(j.entries.len(), 1);
            j.entries[0].time -= LIFETIME;
            store.save(&j)?;
        }
        prune(tmp.path())?;
        let store = Store::open(&p, false)?.unwrap();
        let j: Journal = serde_json::from_slice(&store.dir.read(JOURNAL)?)?;
        assert!(!j.enabled && j.entries.is_empty());
        Ok(())
    }

    #[test]
    fn clock_rollback_keeps_recent_entries_until_normal_expiry() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        enable(&p, &generate_key())?;
        let store = Store::open(&p, false)?.unwrap();
        let mut journal = store.read()?.unwrap();
        store.preserve(&mut journal, Name::Soul, b"original")?;
        let saved = journal.entries[0].time;
        assert!(!journal.prune(saved - 3600));
        assert!(!journal.prune(saved + LIFETIME - 1));
        assert!(journal.prune(saved + LIFETIME));
        assert!(journal.entries.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn hard_linked_identity_requires_safe_capture_for_every_spelling() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        let root = &p.workspace_dir;
        enable(&p, &generate_key())?;
        let original = root.join("SOUL.md");
        fs::write(&original, "original")?;
        fs::hard_link(&original, root.join("other-link"))?;
        let folded = root.join("soul.md").try_exists()?;
        if !folded {
            // Distinct directory entries can share an inode.
            fs::hard_link(&original, root.join("soul.md"))?;
        }
        assert!(write(&p, "SOUL.md", "blocked").await.is_err());
        let result = write(&p, "soul.md", "alternate").await;
        if folded {
            assert!(result.is_err());
        } else {
            result?;
            assert_eq!(fs::read_to_string(root.join("soul.md"))?, "alternate");
        }
        assert_eq!(fs::read_to_string(&original)?, "original");
        assert_eq!(fs::read_to_string(root.join("other-link"))?, "original");
        assert!(status(&p)?.versions.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn cannot_lose_a_version_on_oversize_or_unreadable_journal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        let key = generate_key();
        enable(&p, &key)?;
        let path = p.workspace_dir.join("SOUL.md");
        fs::write(&path, "original")?;
        assert!(
            write(&p, "SOUL.md", &"x".repeat(MAX_TEXT + 1))
                .await
                .is_err()
        );
        assert!(status(&p)?.versions.is_empty());
        {
            let store = Store::open(&p, false)?.unwrap();
            store.dir.write(JOURNAL, "malformed")?;
        }
        assert!(write(&p, "SOUL.md", "replacement").await.is_err());
        assert_eq!(fs::read_to_string(path)?, "original");
        purge(&p)?;
        assert!(!status(&p)?.enrolled);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn links_are_never_a_source_for_private_history() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = policy(tmp.path());
        enable(&p, &generate_key())?;
        let source = tmp.path().join("external");
        fs::write(&source, "outside")?;
        fs::hard_link(&source, p.workspace_dir.join("SOUL.md"))?;
        std::os::unix::fs::symlink(&source, p.workspace_dir.join("AGENTS.md"))?;
        for name in ["SOUL.md", "AGENTS.md"] {
            assert!(write(&p, name, "replacement").await.is_err());
        }
        assert_eq!(fs::read_to_string(source)?, "outside");
        assert!(status(&p)?.versions.is_empty());
        Ok(())
    }

    #[test]
    fn interrupted_before_and_after_replace_never_replay() -> Result<()> {
        const CHILD: &str = "ZC_SYNTHETIC_HISTORY_CHILD";
        if let Some(base) = std::env::var_os(CHILD) {
            let p = policy(Path::new(&base));
            let dir = open_absolute_dir_nofollow(&p.workspace_dir.canonicalize()?)?;
            let path = p.workspace_dir.join("SOUL.md").canonicalize()?;
            let mut capture = Capture::begin(&p, &dir, &path, true)?.unwrap();
            capture.before(&dir, None, b"new")?;
            if std::env::var_os("ZC_SYNTHETIC_PUBLISHED").is_some() {
                write_file_atomic(&dir, Path::new("SOUL.md"), b"new")?;
            }
            std::process::exit(73);
        }
        for published in [false, true] {
            let tmp = tempfile::tempdir()?;
            let p = policy(tmp.path());
            let key = generate_key();
            enable(&p, &key)?;
            let path = p.workspace_dir.join("SOUL.md");
            fs::write(&path, "old")?;
            let mut cmd = std::process::Command::new(std::env::current_exe()?);
            cmd.args([
                "--exact",
                "identity_history::tests::interrupted_before_and_after_replace_never_replay",
            ])
            .env(CHILD, tmp.path())
            .env_remove("ZC_SYNTHETIC_PUBLISHED");
            if published {
                cmd.env("ZC_SYNTHETIC_PUBLISHED", "1");
            }
            assert_eq!(cmd.status()?.code(), Some(73));
            assert_eq!(
                fs::read_to_string(&path)?,
                if published { "new" } else { "old" }
            );
            fs::write(&path, "external")?;
            let reopened = policy(tmp.path());
            let candidate = preview(&reopened, 1, &key)?;
            assert_eq!(candidate.comparison()?, ("SOUL.md", "external", "old"));
            assert_eq!(fs::read_to_string(&path)?, "external");
            candidate.restore(&reopened)?;
            assert_eq!(fs::read_to_string(&path)?, "old");
        }
        Ok(())
    }
}

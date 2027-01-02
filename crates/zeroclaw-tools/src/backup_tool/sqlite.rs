//! Copies SQLite databases through SQLite's online backup.
//!
//! A database in WAL mode spreads its committed state over several files, and
//! other connections of this process keep it open, so copying or replacing the
//! files one by one can lose or corrupt data. Live databases are only ever
//! opened through SQLite: closing any other descriptor on such a file would
//! drop the POSIX locks that this process holds on it.

use super::{WriteTarget, boundary_violation, tool_text_arg};
use crate::helpers::filesystem_boundary::{FilesystemBoundaryError, open_file_nofollow};
use cap_fs_ext::MetadataExt;
use cap_std::fs::{Dir, Metadata, Permissions};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::ffi::OsStr;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HEADER_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// Offset of the file format read version, which is 2 for a WAL database.
const READ_VERSION_OFFSET: usize = 19;
const JOURNAL_MAGIC: [u8; 4] = [0xd9, 0xd5, 0x05, 0xf9];
const WAL_MAGIC: [[u8; 4]; 2] = [[0x37, 0x7f, 0x06, 0x82], [0x37, 0x7f, 0x06, 0x83]];
/// The start of a shared-memory file, which SQLite writes in native byte order.
const SHM_MAGIC: [[u8; 4]; 1] = [3_007_000_u32.to_ne_bytes()];
/// The smallest page size, and so the smallest database.
const MIN_DATABASE_LEN: u64 = 512;
const SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];
const BUSY: &str = "tool-backup-error-database-busy";
const DAMAGED: &str = "tool-backup-error-database-damaged";
const NEIGHBOUR: &str = "tool-backup-error-database-neighbour";
const LOCK_WAIT: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(10)
};
const LOCK_POLL: Duration = Duration::from_millis(50);

/// Whether the file `name` in the source tree of a copy is a SQLite database.
pub(super) fn is_database(
    src: &Dir,
    src_path: &Path,
    name: &OsStr,
    target: WriteTarget,
) -> anyhow::Result<bool> {
    // Opening a shared-memory file would drop the locks on it, see above.
    if is_sidecar(src, src_path, name, target)? || !can_hold_database(src, Path::new(name))? {
        return Ok(false);
    }
    match target {
        WriteTarget::Archive => is_live_database(src, src_path, name),
        WriteTarget::Live => Ok(archived_header(src, name)?.is_some()),
    }
}

/// Whether SQLite uses `name` as a WAL, shared-memory or journal file of the
/// database that lies next to it. Such a file only has meaning together with
/// its database. Another file can have such a name too.
pub(super) fn is_sidecar(
    src: &Dir,
    src_path: &Path,
    name: &OsStr,
    target: WriteTarget,
) -> anyhow::Result<bool> {
    let Some((database, suffix)) = sidecar_owner(name) else {
        return Ok(false);
    };
    let database = OsStr::new(database);
    if !is_database(src, src_path, database, target)? {
        return Ok(false);
    }
    let magic = match (target, suffix) {
        (WriteTarget::Archive, "-shm") => {
            refuse_ordinary_neighbour(src, src_path, database)?;
            return is_in_wal_mode(&src_path.join(database), "NORMAL");
        }
        (WriteTarget::Live, "-shm") => {
            return Ok(archived_header(src, database)?.is_some_and(is_wal_header));
        }
        (_, "-wal") => &WAL_MAGIC[..],
        _ => &[JOURNAL_MAGIC][..],
    };
    match target {
        WriteTarget::Archive => may_be_live_sidecar(src, src_path, Path::new(name), magic),
        WriteTarget::Live => may_be_sidecar(src, Path::new(name), magic),
    }
}

/// Whether `name` is a regular file that is large enough for a database.
fn can_hold_database(dir: &Dir, name: &Path) -> std::io::Result<bool> {
    Ok(metadata_if_present(dir, name)?
        .is_some_and(|metadata| metadata.is_file() && metadata.len() >= MIN_DATABASE_LEN))
}

/// The database that `name` would belong to, and the suffix after its name.
fn sidecar_owner(name: &OsStr) -> Option<(&str, &'static str)> {
    let name = name.to_str()?;
    SIDECAR_SUFFIXES
        .into_iter()
        .find_map(|suffix| Some((name.strip_suffix(suffix)?, suffix)))
}

/// Whether the live database uses a shared-memory file. The file itself cannot
/// be read to find out, because closing it would drop the locks on it. With the
/// locking mode `EXCLUSIVE`, SQLite does not open the shared-memory file, but
/// other connections to a WAL database make it fail.
fn is_in_wal_mode(database: &Path, locking_mode: &str) -> anyhow::Result<bool> {
    let mode = open(database, OpenFlags::SQLITE_OPEN_READ_WRITE).and_then(|connection| {
        connection.busy_timeout(LOCK_WAIT)?;
        connection.pragma_update_and_check(None, "locking_mode", locking_mode, |_| Ok(()))?;
        connection.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
    });
    match mode {
        Ok(mode) => Ok(mode == "wal"),
        Err(error)
            if matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            ) =>
        {
            Err(refusal(BUSY, database))
        }
        Err(error) => Err(error.into()),
    }
}

fn is_wal_header(header: [u8; 20]) -> bool {
    header[READ_VERSION_OFFSET] == 2
}

/// Write a consistent snapshot of the live database `name` into the archive.
/// The snapshot is a single file without a WAL.
pub(super) fn snapshot(
    live: &Dir,
    live_path: &Path,
    archive: &Dir,
    archive_path: &Path,
    name: &OsStr,
    permissions: Permissions,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    refuse_ordinary_neighbour(live, live_path, name)?;
    let source = &live_path.join(name);
    let destination = archive_path.join(name);
    // Overlapping include directories reach the same database twice.
    remove_if_present(archive, Path::new(name))?;
    create_private_file(archive, name)?;
    let from = open(source, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let mut to = open(&destination, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // A restore refuses a damaged database, so an archive must not hold one.
    let damaged = || refusal("tool-backup-error-database-source-damaged", source);
    match copy_pages(&from, &mut to, source, checkpoint) {
        Err(error) if is_unusable(&error) => return Err(damaged()),
        result => result?,
    }
    if !is_intact(&to) {
        return Err(damaged());
    }
    leave_wal_mode(&to)?;
    to.close().map_err(|(_, error)| error)?;
    archive.set_permissions(name, permissions)?;
    Ok(())
}

fn refusal(key: &str, path: &Path) -> anyhow::Error {
    boundary_violation(tool_text_arg(key, "path", &path.display().to_string()))
}

/// Fail unless the archived database is intact.
pub(super) fn check_archived(
    archive: &Dir,
    archive_path: &Path,
    name: &OsStr,
) -> anyhow::Result<()> {
    let database = ArchivedDatabase::open(archive, archive_path, name)?;
    if is_intact(&database.connection) {
        Ok(())
    } else {
        Err(refusal(DAMAGED, &archive_path.join(name)))
    }
}

fn is_intact(database: &Connection) -> bool {
    database
        .query_row("PRAGMA quick_check(1)", [], |row| row.get::<_, String>(0))
        .is_ok_and(|result| result == "ok")
}

/// Fail if the archived file cannot safely go over the live file `name`.
pub(super) fn check_destination(
    archive: &Dir,
    archive_path: &Path,
    name: &OsStr,
    live: &Dir,
    live_path: &Path,
) -> anyhow::Result<()> {
    if is_sidecar(archive, archive_path, name, WriteTarget::Live)? {
        return Ok(());
    }
    refuse_sidecar_in_use(live, live_path, name)?;
    if is_database(archive, archive_path, name, WriteTarget::Live)? {
        refuse_hard_links(live, live_path, name)?;
    } else if is_database(live, live_path, name, WriteTarget::Archive)? {
        return Err(refusal(DAMAGED, &archive_path.join(name)));
    }
    Ok(())
}

/// Fail if SQLite would delete an ordinary live file, because of its name, when
/// it opens the database `name`, and the archive does not put that file back.
pub(super) fn refuse_ordinary_neighbours(
    archive: &Dir,
    archive_path: &Path,
    name: &OsStr,
    live: &Dir,
    live_path: &Path,
) -> anyhow::Result<()> {
    for file in ordinary_neighbours(live, live_path, name)? {
        // A connection can hold a neighbour that is a database itself, so
        // putting that file back does not help.
        let put_back = !has_database_header(live, live_path, &file)?
            && archive.try_exists(&file)?
            && !is_sidecar(archive, archive_path, file.as_os_str(), WriteTarget::Live)?;
        if !put_back {
            return Err(refusal(NEIGHBOUR, &live_path.join(&file)));
        }
    }
    Ok(())
}

/// Fail if SQLite would delete or overwrite an ordinary live file, because of
/// its name, when it opens the live database `name`.
fn refuse_ordinary_neighbour(live: &Dir, live_path: &Path, name: &OsStr) -> anyhow::Result<()> {
    match ordinary_neighbours(live, live_path, name)?.first() {
        Some(file) => Err(refusal(NEIGHBOUR, &live_path.join(file))),
        None => Ok(()),
    }
}

/// The live files that SQLite would take for its own when it opens the database
/// `name`, but that it did not write.
fn ordinary_neighbours(live: &Dir, live_path: &Path, name: &OsStr) -> anyhow::Result<Vec<PathBuf>> {
    let [wal, shm, journal] = sidecar_names(name);
    let mut ordinary = Vec::new();
    for (file, magic) in [(&wal, &WAL_MAGIC[..]), (&journal, &[JOURNAL_MAGIC][..])] {
        if !may_be_live_sidecar(live, live_path, file, magic)? {
            ordinary.push(file.clone());
        }
    }
    // Without a WAL file, no connection uses the shared-memory file, so it can
    // be read. SQLite creates the WAL first and removes it last, so the order
    // of the first two checks matters. Only a database in WAL mode would
    // overwrite the file.
    if ordinary.is_empty()
        && live.try_exists(&shm)?
        && !live.try_exists(&wal)?
        && !may_be_live_sidecar(live, live_path, &shm, &SHM_MAGIC)?
        && has_database_header(live, live_path, Path::new(name))?
        && is_in_wal_mode(&live_path.join(name), "EXCLUSIVE")?
    {
        ordinary.push(shm);
    }
    Ok(ordinary)
}

/// Fail if `name` is a file that a live database uses. An ordinary file must
/// not replace it.
pub(super) fn refuse_sidecar_in_use(
    live: &Dir,
    live_path: &Path,
    name: &OsStr,
) -> anyhow::Result<()> {
    if live.try_exists(name)? && is_sidecar(live, live_path, name, WriteTarget::Archive)? {
        return Err(refusal(
            "tool-backup-error-database-file-in-use",
            &live_path.join(name),
        ));
    }
    Ok(())
}

/// A restore writes into the existing files, so it would reach through a hard
/// link, possibly out of the data directory.
fn refuse_hard_links(live: &Dir, live_path: &Path, name: &OsStr) -> anyhow::Result<()> {
    for file in std::iter::once(PathBuf::from(name)).chain(sidecar_names(name)) {
        if metadata_if_present(live, &file)?.is_some_and(|metadata| metadata.nlink() > 1) {
            return Err(refusal(
                "tool-backup-error-database-linked",
                &live_path.join(file),
            ));
        }
    }
    Ok(())
}

/// Other connections create and delete sidecars at any time.
fn metadata_if_present(dir: &Dir, name: &Path) -> std::io::Result<Option<Metadata>> {
    match dir.symlink_metadata(name) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Change the mode of a live file, if it exists. This goes by path, because
/// closing a descriptor on the file would drop the locks on it.
#[cfg(unix)]
fn change_mode(
    live: &Dir,
    live_path: &Path,
    file: &Path,
    change: impl Fn(u32) -> u32,
) -> std::io::Result<()> {
    use cap_std::fs::PermissionsExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let Some(metadata) = metadata_if_present(live, file)?.filter(Metadata::is_file) else {
        return Ok(());
    };
    let mode = metadata.permissions().mode() & 0o777;
    let changed = change(mode);
    if changed == mode {
        return Ok(());
    }
    match std::fs::set_permissions(
        live_path.join(file),
        std::fs::Permissions::from_mode(changed),
    ) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Replace the content of the live database with the archived one, in one
/// transaction that open connections observe. An existing live file is never
/// replaced, whatever its state, because a connection can still hold it.
pub(super) fn restore(
    archive: &Dir,
    archive_path: &Path,
    name: &OsStr,
    live: &Dir,
    live_path: &Path,
    permissions: Permissions,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let destination = live_path.join(name);
    let from = ArchivedDatabase::open(archive, archive_path, name)?;
    let existed = live.try_exists(name)?;
    if !existed {
        // SQLite would apply these to the new file. It ignores an old `-shm`.
        let [wal, _, journal] = sidecar_names(name);
        remove_if_present(live, &wal)?;
        remove_if_present(live, &journal)?;
        create_private_file(live, name)?;
    }
    // Again, because the files can have changed since `check_destination`.
    refuse_hard_links(live, live_path, name)?;
    #[cfg(unix)]
    let archived_mode = cap_std::fs::PermissionsExt::mode(&permissions) & 0o777;
    #[cfg(unix)]
    let previous_mode =
        cap_std::fs::PermissionsExt::mode(&live.symlink_metadata(name)?.permissions());
    let write = || -> anyhow::Result<()> {
        // Nobody may read the restored content whom the archived mode keeps
        // out. SQLite needs the owner's access.
        #[cfg(unix)]
        for file in std::iter::once(PathBuf::from(name)).chain(sidecar_names(name)) {
            change_mode(live, live_path, &file, |mode| {
                (mode & archived_mode) | 0o600
            })?;
        }
        let mut to = open(&destination, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        refuse_hard_links(live, live_path, name)?;
        replace_content(&from.connection, &mut to, &destination, checkpoint)
    };
    let replaced = write();
    // Also after a failure, because the owner's access can be new.
    #[cfg(unix)]
    let mode_restored = change_mode(live, live_path, Path::new(name), |mode| {
        match (&replaced, existed) {
            (Ok(()), true) => mode & archived_mode,
            (Ok(()), false) => archived_mode,
            (Err(_), _) => mode & previous_mode,
        }
    });
    replaced?;
    #[cfg(unix)]
    mode_restored?;
    #[cfg(not(unix))]
    if !existed {
        live.set_permissions(name, permissions)?;
    }
    Ok(())
}

fn replace_content(
    from: &Connection,
    to: &mut Connection,
    live_path: &Path,
    mut checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    for _ in 0..2 {
        let prepared = match copy_pages(from, to, live_path, checkpoint) {
            Err(error) if is_unusable(&error) => reset(to),
            // SQLite cannot change the page size of a database in WAL mode.
            Err(error) if error_code(&error) == Some(ErrorCode::ReadOnly) => leave_wal_mode(to),
            result => return result,
        };
        prepared.map_err(|error| match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => refusal(BUSY, live_path),
            _ => error.into(),
        })?;
        // The database can be empty now, so a cancellation must wait.
        checkpoint = &|| Ok(());
    }
    copy_pages(from, to, live_path, checkpoint)
}

fn leave_wal_mode(database: &Connection) -> rusqlite::Result<()> {
    database.pragma_update_and_check(None, "journal_mode", "DELETE", |_| Ok(()))
}

/// Empty a database that is too damaged to write to. The file stays the same,
/// so open connections stay valid.
fn reset(database: &Connection) -> rusqlite::Result<()> {
    // Reading the schema first keeps WAL mode; its result does not matter.
    let _ = database.query_row("PRAGMA schema_version", [], |_| Ok(()));
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_RESET_DATABASE, true)?;
    let vacuumed = database.execute_batch("VACUUM");
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_RESET_DATABASE, false)?;
    vacuumed
}

fn is_unusable(error: &anyhow::Error) -> bool {
    matches!(
        error_code(error),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

fn error_code(error: &anyhow::Error) -> Option<ErrorCode> {
    error
        .downcast_ref::<rusqlite::Error>()
        .and_then(rusqlite::Error::sqlite_error_code)
}

fn remove_if_present(dir: &Dir, name: &Path) -> std::io::Result<()> {
    match dir.remove_file(name) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A read-only connection to an archived database.
struct ArchivedDatabase {
    // Declared first, so that it closes before its staging directory goes away.
    connection: Connection,
    _staging: Option<tempfile::TempDir>,
}

impl ArchivedDatabase {
    /// SQLite writes next to a WAL database even to read it. An archive that
    /// holds one, which is any archive made by copying files, is staged so
    /// that the archive still matches its manifest afterwards.
    fn open(archive: &Dir, archive_path: &Path, name: &OsStr) -> anyhow::Result<Self> {
        let [wal, _, journal] = sidecar_names(name);
        let is_wal = archived_header(archive, name)?.is_some_and(is_wal_header);
        if !is_wal && !archive.try_exists(&wal)? && !archive.try_exists(&journal)? {
            return Ok(Self {
                connection: open(&archive_path.join(name), OpenFlags::SQLITE_OPEN_READ_ONLY)?,
                _staging: None,
            });
        }
        #[cfg(unix)]
        let staging = {
            use std::os::unix::fs::PermissionsExt;
            tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir()?
        };
        #[cfg(not(unix))]
        let staging = tempfile::tempdir()?;
        // SQLite refuses a path that contains a symlink.
        let root = staging.path().canonicalize()?;
        for file in [PathBuf::from(name), wal, journal] {
            let mut input = match open_file_nofollow(archive, &file) {
                Ok(input) => input,
                Err(FilesystemBoundaryError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let mut output = std::fs::File::create_new(root.join(&file))?;
            std::io::copy(&mut input, &mut output)?;
        }
        Ok(Self {
            connection: open(&root.join(name), OpenFlags::SQLITE_OPEN_READ_WRITE)?,
            _staging: Some(staging),
        })
    }
}

/// The files that SQLite can write next to the database `name`.
pub(super) fn sidecar_names(name: &OsStr) -> [PathBuf; 3] {
    SIDECAR_SUFFIXES.map(|suffix| {
        let mut sidecar = name.to_os_string();
        sidecar.push(suffix);
        PathBuf::from(sidecar)
    })
}

fn open(path: &Path, access: OpenFlags) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(LOCK_POLL)?;
    Ok(connection)
}

/// Only SQLite's own "not a database" answer counts as no. A database that is
/// locked or damaged is still one.
fn is_live_database(dir: &Dir, dir_path: &Path, name: &OsStr) -> anyhow::Result<bool> {
    // SQLite takes any neighbour with a journal or WAL name for its own, and
    // can delete it, before it looks at the file itself.
    if !ordinary_neighbours(dir, dir_path, name)?.is_empty() {
        return has_database_header(dir, dir_path, Path::new(name));
    }
    let probe = open(&dir_path.join(name), OpenFlags::SQLITE_OPEN_READ_WRITE)
        .and_then(|connection| connection.query_row("PRAGMA schema_version", [], |_| Ok(())));
    Ok(!matches!(probe, Err(error) if error.sqlite_error_code() == Some(ErrorCode::NotADatabase)))
}

/// Whether the live file `name` starts like a database. SQLite reads only this
/// file, not its neighbours, and keeps the locks that this process holds on it.
fn has_database_header(dir: &Dir, dir_path: &Path, name: &Path) -> anyhow::Result<bool> {
    if !can_hold_database(dir, name)? {
        return Ok(false);
    }
    let path = dir_path.join(name);
    let encoded = urlencoding::encode_binary(path.as_os_str().as_encoded_bytes());
    let uri = format!("file:{encoded}?immutable=1");
    let probe = open(
        Path::new(&uri),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .and_then(|connection| connection.query_row("PRAGMA schema_version", [], |_| Ok(())));
    Ok(!matches!(probe, Err(error) if error.sqlite_error_code() == Some(ErrorCode::NotADatabase)))
}

/// `may_be_sidecar` for a live file. That file can be an open database, which
/// must not be read directly.
fn may_be_live_sidecar(
    dir: &Dir,
    dir_path: &Path,
    name: &Path,
    magic: &[[u8; 4]],
) -> anyhow::Result<bool> {
    Ok(!has_database_header(dir, dir_path, name)? && may_be_sidecar(dir, name, magic)?)
}

/// Whether SQLite could have written the file `name`, if it exists. SQLite
/// empties a finished journal or overwrites its start with zeros.
fn may_be_sidecar(dir: &Dir, name: &Path, magic: &[[u8; 4]]) -> anyhow::Result<bool> {
    if !dir.try_exists(name)? {
        return Ok(true);
    }
    let mut start = Vec::new();
    open_file_nofollow(dir, name)?
        .take(4)
        .read_to_end(&mut start)?;
    Ok(start.iter().all(|byte| *byte == 0) || magic.iter().any(|magic| start == magic))
}

/// The start of an archived database's header, or `None` for another file.
/// Nothing holds an archive open, so it can be read directly.
fn archived_header(archive: &Dir, name: &OsStr) -> anyhow::Result<Option<[u8; 20]>> {
    let mut header = [0u8; 20];
    match open_file_nofollow(archive, Path::new(name))?.read_exact(&mut header) {
        Ok(()) => Ok(header.starts_with(HEADER_MAGIC).then_some(header)),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn create_private_file(dir: &Dir, name: &OsStr) -> std::io::Result<()> {
    let mut options = cap_std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    dir.open_with(name, &options).map(drop)
}

/// Copy every page in one step, which reads one consistent state of `from` and
/// commits it to `to` at once.
fn copy_pages(
    from: &Connection,
    to: &mut Connection,
    live_path: &Path,
    checkpoint: &dyn Fn() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + LOCK_WAIT;
    let backup = Backup::new(from, to)?;
    loop {
        checkpoint()?;
        match backup.step(-1)? {
            StepResult::Done => return Ok(()),
            StepResult::Busy | StepResult::Locked if Instant::now() >= deadline => {
                return Err(refusal(BUSY, live_path));
            }
            _ => std::thread::sleep(LOCK_POLL),
        }
    }
}

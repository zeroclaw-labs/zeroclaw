//! Exclusive physical execution ownership. Holding this lease proves that a
//! previous process and all of its escaped observation handles have released
//! the session. It never grants policy or changes the installation format.
use super::*;
use std::fs::File;

pub struct SessionExecutionLease {
    directory: std::path::PathBuf,
    stream_id: String,
    lock: File,
}
impl SessionExecutionLease {
    pub fn acquire(data_dir: &Path, session_id: &str) -> Result<Self, AppendError> {
        Self::try_acquire(data_dir, session_id)?
            .ok_or_else(|| AppendError::StorageUnavailable("session_execution_owner_busy".into()))
    }
    pub fn try_acquire(data_dir: &Path, session_id: &str) -> Result<Option<Self>, AppendError> {
        let stream = SessionStreamId::from_key(session_id.to_owned())?;
        let directory = data_dir.join("sessions");
        filesystem::directory(&directory)?;
        let locks = directory.join("execution-owners");
        filesystem::directory(&locks)?;
        let name = format!("{}.lock", stream);
        let lock = filesystem::file(&locks.join(name), false).map_err(filesystem::storage)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(filesystem::storage(error)),
        }
        Ok(Some(Self {
            directory,
            stream_id: stream.to_string(),
            lock,
        }))
    }
    pub(super) fn matches(&self, data_dir: &Path, session_id: &str) -> bool {
        self.directory == data_dir.join("sessions")
            && SessionStreamId::from_key(session_id.to_owned())
                .is_ok_and(|stream| self.stream_id == stream.to_string())
    }
}
impl Drop for SessionExecutionLease {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn escaped_handles_keep_other_execution_owners_out() {
        let directory = tempfile::TempDir::new().expect("directory");
        let lease =
            Arc::new(SessionExecutionLease::acquire(directory.path(), "fixture").expect("lease"));
        let observer = lease.clone();
        drop(lease);
        assert!(SessionExecutionLease::acquire(directory.path(), "fixture").is_err());
        assert!(SessionExecutionLease::acquire(directory.path(), "another").is_ok());
        drop(observer);
        assert!(SessionExecutionLease::acquire(directory.path(), "fixture").is_ok());
    }
}

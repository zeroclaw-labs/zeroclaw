//! Kernel-enforced memory ceilings for one owned native command.
//!
//! Linux uses a cgroup v2 `memory.max` leaf when a delegated parent can create
//! one. Windows uses a Job Object job-memory limit. These ceilings count
//! committed physical memory, not virtual reservations, and they do not use
//! `RLIMIT_AS`. macOS has no unprivileged tree-wide hard limit, so that
//! platform keeps the sampled watchdog only.

use std::io;
use tokio::process::Command;

#[cfg(any(target_os = "linux", windows))]
const BYTES_PER_MB: u64 = 1024 * 1024;

pub(super) struct MemoryCeiling {
    #[cfg(windows)]
    limit_bytes: u64,
    #[cfg(target_os = "linux")]
    linux: Option<linux::LinuxCgroup>,
    #[cfg(windows)]
    windows: Option<windows::WindowsJobMemory>,
}

impl MemoryCeiling {
    pub(super) fn prepare(memory_mb: u64) -> io::Result<Option<Self>> {
        if memory_mb == 0 {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        {
            let limit_bytes = memory_mb.saturating_mul(BYTES_PER_MB);
            let linux = linux::LinuxCgroup::create(limit_bytes)?;
            Ok(Some(Self { linux }))
        }
        #[cfg(windows)]
        {
            Ok(Some(Self {
                limit_bytes: memory_mb.saturating_mul(BYTES_PER_MB),
                windows: None,
            }))
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = memory_mb;
            Ok(None)
        }
    }

    pub(super) fn attach_pre_exec(&self, command: &mut Command) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            if let Some(cgroup) = self.linux.as_ref() {
                cgroup.attach_pre_exec(command)?;
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (self, command);
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn bind_windows_process(&mut self, pid: u32) -> io::Result<()> {
        self.windows = Some(windows::WindowsJobMemory::assign(pid, self.limit_bytes)?);
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn poll_windows_limit(&self) {
        if let Some(job) = self.windows.as_ref() {
            job.poll_limit_notification();
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn linux_installed(&self) -> bool {
        self.linux.is_some()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn linux_path(&self) -> Option<&std::path::Path> {
        self.linux.as_ref().map(linux::LinuxCgroup::path)
    }

    pub(super) fn exceeded_rss_bytes(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            self.linux
                .as_ref()
                .and_then(linux::LinuxCgroup::oom_rss_bytes)
        }
        #[cfg(windows)]
        {
            self.windows
                .as_ref()
                .and_then(|job| job.exceeded_rss_bytes(self.limit_bytes))
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            None
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::io;
    use std::ffi::CString;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::Duration;
    use tokio::process::Command;

    static CGROUP_SEQ: AtomicU64 = AtomicU64::new(1);
    const CGROUP_REMOVE_ATTEMPTS: u32 = 50;
    const CGROUP_REMOVE_PAUSE: Duration = Duration::from_millis(10);

    pub(super) struct LinuxCgroup {
        path: PathBuf,
        procs_path: CString,
    }

    impl LinuxCgroup {
        pub(super) fn create(limit_bytes: u64) -> io::Result<Option<Self>> {
            let Some(parent) = delegated_memory_parent()? else {
                return Ok(None);
            };
            let seq = CGROUP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("zeroclaw-shell-{}-{}", std::process::id(), seq));
            fs::create_dir(&path)?;
            let cgroup = Self {
                procs_path: cstring_path(&path.join("cgroup.procs"))?,
                path,
            };
            fs::write(cgroup.path.join("memory.max"), limit_bytes.to_string())?;
            let _ = fs::write(cgroup.path.join("memory.oom.group"), "1");
            Ok(Some(cgroup))
        }

        pub(super) fn attach_pre_exec(&self, command: &mut Command) -> io::Result<()> {
            use std::os::unix::process::CommandExt;

            let procs_path = self.procs_path.clone();
            // SAFETY: the child writes its pid to an already-created cgroup.procs
            // path with raw open/write/close and does not allocate after fork.
            // This hook must be registered before any sandbox restrict hook so
            // the join happens while the child can still open that path.
            unsafe {
                command
                    .as_std_mut()
                    .pre_exec(move || write_pid(&procs_path));
            }
            Ok(())
        }

        pub(super) fn oom_rss_bytes(&self) -> Option<u64> {
            let events = fs::read_to_string(self.path.join("memory.events")).ok()?;
            let killed = events.lines().any(|line| {
                line.split_once(' ').is_some_and(|(key, value)| {
                    matches!(key, "oom_kill" | "oom_group_kill") && value.trim() != "0"
                })
            });
            if !killed {
                return None;
            }
            fs::read_to_string(self.path.join("memory.peak"))
                .ok()
                .and_then(|peak| peak.trim().parse().ok())
                .or(Some(1))
        }

        #[cfg(test)]
        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for LinuxCgroup {
        fn drop(&mut self) {
            let _ = fs::write(self.path.join("cgroup.kill"), "1");
            for attempt in 0..CGROUP_REMOVE_ATTEMPTS {
                match fs::remove_dir(&self.path) {
                    Ok(()) => return,
                    Err(error) if cgroup_busy(&error) && attempt + 1 < CGROUP_REMOVE_ATTEMPTS => {
                        thread::sleep(CGROUP_REMOVE_PAUSE);
                    }
                    Err(_) => return,
                }
            }
        }
    }

    fn cgroup_busy(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::ResourceBusy
            || error.raw_os_error() == Some(libc::EBUSY)
            || error.raw_os_error() == Some(libc::ENOTEMPTY)
    }

    fn delegated_memory_parent() -> io::Result<Option<PathBuf>> {
        let Some(dir) = current_cgroup_dir()? else {
            return Ok(None);
        };
        if memory_leaf_supported(&dir) {
            Ok(Some(dir))
        } else {
            Ok(None)
        }
    }

    fn current_cgroup_dir() -> io::Result<Option<PathBuf>> {
        let content = match fs::read_to_string("/proc/self/cgroup") {
            Ok(content) => content,
            Err(_) => return Ok(None),
        };
        Ok(unified_cgroup_dir(&content))
    }

    pub(super) fn unified_cgroup_dir(content: &str) -> Option<PathBuf> {
        for line in content.lines() {
            if let Some(path) = line.strip_prefix("0::") {
                let relative = path.trim_start_matches('/');
                return Some(Path::new("/sys/fs/cgroup").join(relative));
            }
        }
        None
    }

    fn memory_leaf_supported(parent: &Path) -> bool {
        let seq = CGROUP_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = parent.join(format!(
            "zeroclaw-shell-probe-{}-{}",
            std::process::id(),
            seq
        ));
        if fs::create_dir(&probe).is_err() {
            return false;
        }
        let supported = probe.join("memory.max").exists()
            && fs::OpenOptions::new()
                .write(true)
                .open(probe.join("memory.max"))
                .is_ok();
        let _ = fs::remove_dir(&probe);
        supported
    }

    fn cstring_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::other("cgroup path contains an interior NUL"))
    }

    fn write_pid(procs_path: &CString) -> io::Result<()> {
        let fd = unsafe { libc::open(procs_path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = [0_u8; 16];
        let mut pid = unsafe { libc::getpid() } as u32;
        let mut index = buf.len();
        loop {
            index -= 1;
            buf[index] = b'0' + (pid % 10) as u8;
            pid /= 10;
            if pid == 0 {
                break;
            }
        }
        let bytes = &buf[index..];
        let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        let close_result = unsafe { libc::close(fd) };
        if written < 0 {
            return Err(io::Error::last_os_error());
        }
        if written as usize != bytes.len() {
            return Err(io::Error::other("short write to cgroup.procs"));
        }
        if close_result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::unified_cgroup_dir;
        use std::path::Path;

        #[test]
        fn missing_unified_cgroup_line_is_unavailable() {
            assert_eq!(
                unified_cgroup_dir("2:cpu:/legacy\n1:memory:/legacy\n"),
                None
            );
        }

        #[test]
        fn unified_cgroup_line_stays_inside_the_current_subtree() {
            let dir = unified_cgroup_dir("0::/system.slice/zeroclaw.service\n").unwrap();
            assert_eq!(
                dir,
                Path::new("/sys/fs/cgroup/system.slice/zeroclaw.service")
            );
        }
    }
}

#[cfg(windows)]
pub(super) fn resume_suspended_process(pid: u32) -> io::Result<()> {
    windows::resume_suspended_process(pid)
}

#[cfg(windows)]
mod windows {
    use super::io;
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::System::IO::OVERLAPPED;
    use windows::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_ASSOCIATE_COMPLETION_PORT,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    };
    use windows::Win32::System::SystemServices::{
        JOB_OBJECT_MSG_JOB_MEMORY_LIMIT, JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    const COMPLETION_KEY: usize = 1;

    pub(super) fn resume_suspended_process(pid: u32) -> io::Result<()> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }
            .map_err(|error| io::Error::other(format!("CreateToolhelp32Snapshot: {error}")))?;
        // SAFETY: CreateToolhelp32Snapshot returned an owned, valid handle.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot.0) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..THREADENTRY32::default()
        };
        let mut resumed = 0_u32;
        let mut walk = unsafe { Thread32First(handle(&snapshot), &mut entry) };
        while walk.is_ok() {
            if entry.th32OwnerProcessID == pid {
                let thread =
                    unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID) }
                        .map_err(|error| io::Error::other(format!("OpenThread: {error}")))?;
                // SAFETY: OpenThread returned an owned, valid handle.
                let thread = unsafe { OwnedHandle::from_raw_handle(thread.0) };
                if unsafe { ResumeThread(handle(&thread)) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                resumed = resumed.saturating_add(1);
            }
            walk = unsafe { Thread32Next(handle(&snapshot), &mut entry) };
        }
        if resumed == 0 {
            return Err(io::Error::other(
                "suspended process had no resumable threads",
            ));
        }
        Ok(())
    }

    pub(super) struct WindowsJobMemory {
        job: OwnedHandle,
        completion_port: OwnedHandle,
        limit_hit: AtomicBool,
    }

    impl WindowsJobMemory {
        pub(super) fn assign(pid: u32, limit_bytes: u64) -> io::Result<Self> {
            let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) }
                .map_err(|error| io::Error::other(format!("OpenProcess: {error}")))?;
            // SAFETY: OpenProcess returned an owned, valid handle.
            let process = unsafe { OwnedHandle::from_raw_handle(process.0) };
            let job = unsafe { CreateJobObjectW(None, None) }
                .map_err(|error| io::Error::other(format!("CreateJobObjectW: {error}")))?;
            // SAFETY: CreateJobObjectW returned an owned, valid handle.
            let job = unsafe { OwnedHandle::from_raw_handle(job.0) };
            let completion_port =
                unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 1) }.map_err(
                    |error| io::Error::other(format!("CreateIoCompletionPort: {error}")),
                )?;
            // SAFETY: CreateIoCompletionPort returned an owned, valid handle.
            let completion_port = unsafe { OwnedHandle::from_raw_handle(completion_port.0) };
            let associate = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: COMPLETION_KEY as _,
                CompletionPort: handle(&completion_port),
            };
            unsafe {
                SetInformationJobObject(
                    handle(&job),
                    JobObjectAssociateCompletionPortInformation,
                    (&raw const associate).cast(),
                    size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
                )
            }
            .map_err(|error| {
                io::Error::other(format!("SetInformationJobObject completion port: {error}"))
            })?;
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_JOB_MEMORY;
            limits.JobMemoryLimit = limit_bytes as usize;
            unsafe {
                SetInformationJobObject(
                    handle(&job),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            }
            .map_err(|error| io::Error::other(format!("SetInformationJobObject: {error}")))?;
            unsafe { AssignProcessToJobObject(handle(&job), handle(&process)) }
                .map_err(|error| io::Error::other(format!("AssignProcessToJobObject: {error}")))?;
            Ok(Self {
                job,
                completion_port,
                limit_hit: AtomicBool::new(false),
            })
        }

        pub(super) fn poll_limit_notification(&self) {
            loop {
                let mut message = 0_u32;
                let mut key = 0_usize;
                let mut overlapped = OVERLAPPED::default();
                let mut overlapped_ptr = &mut overlapped as *mut OVERLAPPED;
                let result = unsafe {
                    GetQueuedCompletionStatus(
                        handle(&self.completion_port),
                        &mut message,
                        &mut key,
                        &mut overlapped_ptr,
                        0,
                    )
                };
                if result.is_err() {
                    break;
                }
                if matches!(
                    message,
                    JOB_OBJECT_MSG_JOB_MEMORY_LIMIT | JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT
                ) {
                    self.limit_hit.store(true, Ordering::Release);
                }
            }
        }

        pub(super) fn exceeded_rss_bytes(&self, limit_bytes: u64) -> Option<u64> {
            self.poll_limit_notification();
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            let peak = unsafe {
                QueryInformationJobObject(
                    Some(handle(&self.job)),
                    JobObjectExtendedLimitInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    None,
                )
            }
            .ok()
            .map(|()| info.PeakJobMemoryUsed as u64);
            if self.limit_hit.load(Ordering::Acquire) {
                return Some(peak.unwrap_or(limit_bytes).max(limit_bytes));
            }
            peak.filter(|peak| *peak >= limit_bytes)
        }
    }

    fn handle(owned: &OwnedHandle) -> HANDLE {
        HANDLE(owned.as_raw_handle())
    }
}

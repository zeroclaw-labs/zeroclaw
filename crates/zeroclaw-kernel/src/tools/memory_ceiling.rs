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
    #[cfg(target_os = "linux")]
    linux: linux::LinuxCgroup,
    #[cfg(windows)]
    windows: windows::WindowsJobMemory,
}

impl MemoryCeiling {
    pub(super) fn prepare(memory_mb: u64) -> io::Result<Option<Self>> {
        if memory_mb == 0 {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        {
            let limit_bytes = memory_mb.saturating_mul(BYTES_PER_MB);
            let linux = linux::LinuxCgroup::create(limit_bytes).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cgroup v2 memory delegation required: {error}"),
                )
            })?;
            Ok(Some(Self { linux }))
        }
        #[cfg(windows)]
        {
            Ok(Some(Self {
                windows: windows::WindowsJobMemory::create(memory_mb.saturating_mul(BYTES_PER_MB))?,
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
            self.linux.attach_pre_exec(command)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (self, command);
        }
        Ok(())
    }

    #[cfg(windows)]
    pub(super) fn spawn_windows(&self, command: &mut Command) -> io::Result<tokio::process::Child> {
        windows::spawn_suspended(command, |child| self.windows.assign(child))
    }

    #[cfg(all(test, windows))]
    pub(super) fn post_windows_limit(&self) {
        self.windows.post_limit_notification();
    }

    pub(super) fn exceeded_rss_bytes(&self) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            self.linux.oom_rss_bytes()
        }
        #[cfg(windows)]
        {
            self.windows.exceeded_rss_bytes()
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
        pub(super) fn create(limit_bytes: u64) -> io::Result<Self> {
            let parent = delegated_memory_parent()?;
            let seq = CGROUP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("zeroclaw-shell-{}-{}", std::process::id(), seq));
            let procs_path = cstring_path(&path.join("cgroup.procs"))?;
            fs::create_dir(&path)?;
            // Take ownership before either controller write can fail.
            let cgroup = Self { procs_path, path };
            fs::write(cgroup.path.join("memory.max"), limit_bytes.to_string())?;
            fs::write(cgroup.path.join("memory.oom.group"), "1")?;
            Ok(cgroup)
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

    fn delegated_memory_parent() -> io::Result<PathBuf> {
        // cgroup v2 forbids internal processes in a domain with child
        // controllers. Serialize our one move and remember only the leaf we
        // created. Never infer authority to move up from a directory name.
        static DAEMON_LEAF: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
        let mut owned = DAEMON_LEAF
            .lock()
            .map_err(|_| io::Error::other("cgroup setup lock poisoned"))?;
        let current = unified_cgroup_dir(&fs::read_to_string("/proc/self/cgroup")?)
            .ok_or_else(|| io::Error::other("no usable unified cgroup membership"))?;
        let parent = match owned.as_ref() {
            Some(leaf) if *leaf == current => leaf
                .parent()
                .ok_or_else(|| io::Error::other("missing service cgroup"))?,
            Some(_) => return Err(io::Error::other("daemon cgroup membership changed")),
            None => &current,
        };
        let control = parent.join("cgroup.subtree_control");
        if fs::read_to_string(&control)?
            .split_whitespace()
            .any(|c| c == "memory")
        {
            return Ok(parent.to_owned());
        }
        if !fs::read_to_string(parent.join("cgroup.controllers"))?
            .split_whitespace()
            .any(|c| c == "memory")
        {
            return Err(io::Error::other("memory controller unavailable"));
        }
        let mut subtree = fs::OpenOptions::new().write(true).open(control)?;
        let parent = parent.to_owned();
        if owned.is_none() {
            let pid = std::process::id().to_string();
            if parent == Path::new("/sys/fs/cgroup")
                || fs::read_to_string(parent.join("cgroup.procs"))?.trim() != pid
            {
                return Err(io::Error::other("expected a dedicated service cgroup"));
            }
            let leaf = parent.join(format!("zeroclaw-daemon-{pid}"));
            fs::create_dir(&leaf)?;
            if let Err(error) = fs::write(leaf.join("cgroup.procs"), pid) {
                let _ = fs::remove_dir(&leaf);
                return Err(error);
            }
            // Keep this identity even on a transient +memory failure so a
            // retry cannot recursively nest daemon leaves.
            *owned = Some(leaf);
        }
        std::io::Write::write_all(&mut subtree, b"+memory")?;
        Ok(parent)
    }

    fn unified_cgroup_dir(content: &str) -> Option<PathBuf> {
        let path = content.lines().find_map(|line| line.strip_prefix("0::/"))?;
        // A cgroup namespace can expose paths above its root as "../".
        if !Path::new(path)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return None;
        }
        Some(Path::new("/sys/fs/cgroup").join(path))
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
        fn missing_or_outside_unified_cgroup_is_unavailable() {
            assert!(unified_cgroup_dir("0::/../other.service").is_none());
            assert!(unified_cgroup_dir("0:://other.service").is_none());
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
mod windows {
    use super::io;
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use tokio::process::{Child, Command};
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
    use windows::Win32::System::Threading::{CREATE_SUSPENDED, ResumeThread};

    const COMPLETION_KEY: usize = 1;

    // The process-wrap JobObject wrapper resumes the child inside spawn. Keep
    // one kill-on-close job instead, and never resume if assignment fails.
    pub(super) fn spawn_suspended(
        command: &mut Command,
        assign: impl FnOnce(&Child) -> io::Result<()>,
    ) -> io::Result<Child> {
        let child = command
            .creation_flags(CREATE_SUSPENDED.0)
            .kill_on_drop(true)
            .spawn()?;
        assign(&child)?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("suspended process has no id"))?;
        let thread = primary_thread(pid)?;
        // SAFETY: thread belongs to the suspended child now in our job.
        match unsafe { ResumeThread(handle(&thread)) } {
            1 => Ok(child),
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::other("unexpected child thread suspend count")),
        }
    }

    fn primary_thread(pid: u32) -> io::Result<OwnedHandle> {
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows::Win32::System::Threading::{
            GetProcessIdOfThread, OpenThread, THREAD_QUERY_LIMITED_INFORMATION,
            THREAD_SUSPEND_RESUME,
        };

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }
            .map_err(|error| io::Error::other(format!("CreateToolhelp32Snapshot: {error}")))?;
        // SAFETY: CreateToolhelp32Snapshot returned an owned, valid handle.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot.0) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..THREADENTRY32::default()
        };
        let mut walk = unsafe { Thread32First(handle(&snapshot), &mut entry) };
        while walk.is_ok() {
            if entry.th32OwnerProcessID == pid {
                let thread = unsafe {
                    OpenThread(
                        THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                        false,
                        entry.th32ThreadID,
                    )
                }
                .map_err(|error| io::Error::other(format!("OpenThread: {error}")))?;
                // SAFETY: OpenThread returned an owned, valid handle. Verify the
                // snapshot's thread ID wasn't recycled before opening it.
                let thread = unsafe { OwnedHandle::from_raw_handle(thread.0) };
                if unsafe { GetProcessIdOfThread(handle(&thread)) } == pid {
                    return Ok(thread);
                }
            }
            walk = unsafe { Thread32Next(handle(&snapshot), &mut entry) };
        }
        Err(io::Error::other("suspended process has no primary thread"))
    }

    pub(super) struct WindowsJobMemory {
        job: OwnedHandle,
        completion_port: OwnedHandle,
    }

    impl WindowsJobMemory {
        pub(super) fn create(limit_bytes: u64) -> io::Result<Self> {
            let limit = usize::try_from(limit_bytes)
                .map_err(|_| io::Error::other("job memory limit exceeds platform range"))?;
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
            limits.JobMemoryLimit = limit;
            unsafe {
                SetInformationJobObject(
                    handle(&job),
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            }
            .map_err(|error| io::Error::other(format!("SetInformationJobObject: {error}")))?;
            Ok(Self {
                job,
                completion_port,
            })
        }

        pub(super) fn assign(&self, child: &Child) -> io::Result<()> {
            let process = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("suspended process has no handle"))?;
            // SAFETY: the child and job own both handles for this call.
            unsafe { AssignProcessToJobObject(handle(&self.job), HANDLE(process)) }
                .map_err(|error| io::Error::other(format!("AssignProcessToJobObject: {error}")))
        }

        #[cfg(test)]
        pub(super) fn post_limit_notification(&self) {
            use windows::Win32::System::IO::PostQueuedCompletionStatus;
            unsafe {
                PostQueuedCompletionStatus(
                    handle(&self.completion_port),
                    JOB_OBJECT_MSG_JOB_MEMORY_LIMIT,
                    COMPLETION_KEY,
                    None,
                )
            }
            .unwrap();
        }

        fn poll_limit_notification(&self) -> bool {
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
                    return false;
                }
                if matches!(
                    message,
                    JOB_OBJECT_MSG_JOB_MEMORY_LIMIT | JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT
                ) {
                    return true;
                }
            }
        }

        pub(super) fn exceeded_rss_bytes(&self) -> Option<u64> {
            // A denied commit can leave the peak below the limit. Windows does
            // not guarantee notification delivery, so a missing packet alone
            // cannot distinguish a denied allocation from normal execution.
            if !self.poll_limit_notification() {
                return None;
            }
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
            Some(peak.unwrap_or_default())
        }
    }

    fn handle(owned: &OwnedHandle) -> HANDLE {
        HANDLE(owned.as_raw_handle())
    }

    #[cfg(test)]
    #[tokio::test]
    async fn failed_job_assignment_never_runs_the_payload() {
        use std::os::windows::io::BorrowedHandle;
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::{SuspendThread, WaitForSingleObject};

        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("cmd.exe");
        command
            .current_dir(dir.path())
            .args(["/D", "/C", "echo ran>marker"]);
        let mut process = None;
        let error = spawn_suspended(&mut command, |child| {
            // SAFETY: duplicate the live child's handle to observe its cleanup.
            let raw = unsafe { BorrowedHandle::borrow_raw(child.raw_handle().unwrap()) };
            process = Some(raw.try_clone_to_owned().unwrap());
            let thread = primary_thread(child.id().unwrap()).unwrap();
            // Inspect and restore the previous count at the assignment boundary.
            assert_eq!(unsafe { SuspendThread(handle(&thread)) }, 1);
            assert_eq!(unsafe { ResumeThread(handle(&thread)) }, 2);
            Err(io::Error::other("injected assignment failure"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "injected assignment failure");
        let process = process.unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(handle(&process), 5_000) },
            WAIT_OBJECT_0
        );
        assert!(!dir.path().join("marker").exists());
    }
}

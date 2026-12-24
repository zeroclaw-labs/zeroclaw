//! Kernel-enforced memory ceilings for one owned native command.
//!
//! Linux uses a cgroup v2 `memory.max` leaf when a delegated parent can create
//! one. Windows uses a Job Object job-memory limit. These ceilings count
//! committed physical memory, not virtual reservations, and they do not use
//! `RLIMIT_AS`. When a platform cannot install a ceiling, the resident-memory
//! watchdog remains the enforcement path.

use std::io;
use tokio::process::Command;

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
    pub(super) fn prepare(command: &mut Command, memory_mb: u64) -> io::Result<Option<Self>> {
        if memory_mb == 0 {
            return Ok(None);
        }
        #[cfg(target_os = "linux")]
        {
            let limit_bytes = memory_mb.saturating_mul(BYTES_PER_MB);
            let linux = linux::LinuxCgroup::create(limit_bytes)?;
            if let Some(cgroup) = linux.as_ref() {
                cgroup.attach_pre_exec(command)?;
            }
            Ok(Some(Self { linux }))
        }
        #[cfg(target_os = "macos")]
        {
            macos::attach_pre_exec(command, memory_mb);
            Ok(Some(Self {}))
        }
        #[cfg(windows)]
        {
            let _ = command;
            Ok(Some(Self {
                limit_bytes: memory_mb.saturating_mul(BYTES_PER_MB),
                windows: None,
            }))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (command, memory_mb);
            Ok(None)
        }
    }

    #[cfg(windows)]
    pub(super) fn bind_windows_process(&mut self, pid: u32) {
        self.windows = windows::WindowsJobMemory::assign(pid, self.limit_bytes).ok();
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn linux_installed(&self) -> bool {
        self.linux.is_some()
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
    use tokio::process::Command;

    static CGROUP_SEQ: AtomicU64 = AtomicU64::new(1);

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
            let _ = fs::remove_dir(&self.path);
        }
    }

    fn delegated_memory_parent() -> io::Result<Option<PathBuf>> {
        let mut dir = current_cgroup_dir()?;
        let root = Path::new("/sys/fs/cgroup");
        loop {
            if memory_leaf_supported(&dir) {
                return Ok(Some(dir));
            }
            if dir == root {
                return Ok(None);
            }
            match dir.parent() {
                Some(parent) if parent.starts_with(root) || parent == root => {
                    dir = parent.to_path_buf();
                }
                _ => return Ok(None),
            }
        }
    }

    fn current_cgroup_dir() -> io::Result<PathBuf> {
        let content = fs::read_to_string("/proc/self/cgroup")?;
        for line in content.lines() {
            if let Some(path) = line.strip_prefix("0::") {
                let relative = path.trim_start_matches('/');
                return Ok(Path::new("/sys/fs/cgroup").join(relative));
            }
        }
        Err(io::Error::other("cgroup v2 membership is unavailable"))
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
}

#[cfg(target_os = "macos")]
mod macos {
    use super::io;
    use tokio::process::Command;

    const MEMORYSTATUS_CMD_SET_JETSAM_TASK_LIMIT: u32 = 6;

    pub(super) fn attach_pre_exec(command: &mut Command, memory_mb: u64) {
        use std::os::unix::process::CommandExt;

        let Ok(limit_mb) = i32::try_from(memory_mb) else {
            return;
        };
        // SAFETY: the child applies a best-effort fatal jetsam limit to itself
        // before exec. Failure leaves the resident-memory watchdog in place.
        unsafe {
            command.as_std_mut().pre_exec(move || {
                let _ = set_task_limit(limit_mb);
                Ok(())
            });
        }
    }

    fn set_task_limit(limit_mb: i32) -> io::Result<()> {
        unsafe extern "C" {
            fn memorystatus_control(
                command: u32,
                pid: i32,
                flags: u32,
                buffer: *mut libc::c_void,
                buffersize: libc::size_t,
            ) -> i32;
        }
        let pid = unsafe { libc::getpid() };
        let result = unsafe {
            memorystatus_control(
                MEMORYSTATUS_CMD_SET_JETSAM_TASK_LIMIT,
                pid,
                limit_mb as u32,
                std::ptr::null_mut(),
                0,
            )
        };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::io;
    use std::mem::size_of;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_JOB_MEMORY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    pub(super) struct WindowsJobMemory {
        job: HANDLE,
        process: HANDLE,
    }

    impl WindowsJobMemory {
        pub(super) fn assign(pid: u32, limit_bytes: u64) -> io::Result<Self> {
            let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, false, pid) }
                .map_err(|error| io::Error::other(format!("OpenProcess: {error}")))?;
            let job = unsafe { CreateJobObjectW(None, None) }
                .map_err(|error| io::Error::other(format!("CreateJobObjectW: {error}")))?;
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_JOB_MEMORY;
            limits.JobMemoryLimit = limit_bytes as usize;
            unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            }
            .map_err(|error| io::Error::other(format!("SetInformationJobObject: {error}")))?;
            unsafe { AssignProcessToJobObject(job, process) }.map_err(|error| {
                unsafe {
                    let _ = CloseHandle(job);
                    let _ = CloseHandle(process);
                }
                io::Error::other(format!("AssignProcessToJobObject: {error}"))
            })?;
            Ok(Self { job, process })
        }

        pub(super) fn exceeded_rss_bytes(&self, limit_bytes: u64) -> Option<u64> {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            unsafe {
                QueryInformationJobObject(
                    Some(self.job),
                    JobObjectExtendedLimitInformation,
                    (&raw mut info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    None,
                )
            }
            .ok()?;
            let peak = info.PeakJobMemoryUsed as u64;
            (peak > limit_bytes).then_some(peak)
        }
    }

    impl Drop for WindowsJobMemory {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.job);
                let _ = CloseHandle(self.process);
            }
        }
    }
}

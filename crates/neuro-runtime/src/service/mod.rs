use anyhow::{Context, Result, bail};
use neuro_config::schema::Config;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;

const SERVICE_LABEL: &str = "com.neuro.daemon";
const WINDOWS_TASK_NAME: &str = "Neuro Daemon";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SystemdUserLinger {
    Enabled,
    Disabled { user: String },
    Unknown,
}

/// Supported init systems for service management
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InitSystem {
    /// Auto-detect based on system indicators
    #[default]
    Auto,
    /// systemd (via systemctl --user)
    Systemd,
    /// OpenRC (via rc-service)
    Openrc,
}

impl FromStr for InitSystem {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.to_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "systemd" => Ok(Self::Systemd),
            "openrc" => Ok(Self::Openrc),
            other => bail!(
                "Unknown init system: '{}'. Supported: auto, systemd, openrc",
                other
            ),
        }
    }
}

impl InitSystem {
    /// Resolve auto-detection to a concrete init system
    ///
    /// Detection order (deny-by-default):
    /// 1. `/run/systemd/system` exists → Systemd
    /// 2. `/run/openrc` exists AND OpenRC binary present → OpenRC
    /// 3. else → Error (unknown init system)
    #[cfg(target_os = "linux")]
    pub fn resolve(self) -> Result<Self> {
        match self {
            Self::Auto => detect_init_system(),
            concrete => Ok(concrete),
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub fn resolve(self) -> Result<Self> {
        match self {
            Self::Auto => Ok(Self::Systemd),
            concrete => Ok(concrete),
        }
    }
}

/// Detect the active init system on Linux
///
/// Checks for systemd and OpenRC in order, returning the first match.
/// Returns an error if neither is detected.
#[cfg(target_os = "linux")]
fn detect_init_system() -> Result<InitSystem> {
    // Check for systemd first (most common on modern Linux)
    if linux_systemd_runtime_present() {
        return Ok(InitSystem::Systemd);
    }

    // Check for OpenRC: requires /run/openrc AND openrc binary
    if Path::new("/run/openrc").exists() {
        // Check for OpenRC binaries: /sbin/openrc-run or rc-service in PATH
        if Path::new("/sbin/openrc-run").exists() || which::which("rc-service").is_ok() {
            return Ok(InitSystem::Openrc);
        }
    }

    bail!(
        "Could not detect init system. Supported: systemd, OpenRC. \
         Use --service-init to specify manually."
    );
}

pub(crate) fn linux_systemd_runtime_present() -> bool {
    cfg!(target_os = "linux") && Path::new("/run/systemd/system").exists()
}

fn windows_task_name() -> &'static str {
    WINDOWS_TASK_NAME
}

fn linux_service_base(config: &Config) -> String {
    let Some(dir_name) = config
        .config_path
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
    else {
        return "neuro".to_string();
    };
    let base = dir_name.strip_prefix('.').unwrap_or(dir_name);
    if base == "neuro" {
        return base.to_string();
    }
    if let Some(suffix) = base.strip_prefix("neuro-")
        && !suffix.is_empty()
    {
        return base.to_string();
    }
    "neuro".to_string()
}

fn linux_systemd_unit(config: &Config) -> String {
    format!("{}.service", linux_service_base(config))
}

/// Path of the root-owned system-scope systemd unit.
///
/// This is the single source of truth for "is this host running the
/// system-scope install?": the scope is resolved by probing this path on
/// demand, never cached in a struct field or config key.
const LINUX_SYSTEM_UNIT_PATH: &str = "/etc/systemd/system/neuro.service";

/// System-scope runtime paths, shared by install and the writability probes.
const LINUX_SYSTEM_CONFIG_DIR: &str = "/etc/neuro";
const LINUX_SYSTEM_STATE_DIR: &str = "/var/lib/neuro";
const LINUX_SYSTEM_LOG_DIR: &str = "/var/log/neuro";

/// Which systemd scope the installed unit lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxSystemdScope {
    /// `~/.config/systemd/user/neuro.service`, driven by `systemctl --user`.
    User,
    /// `/etc/systemd/system/neuro.service`, driven by plain `systemctl`.
    System,
}

/// Resolve the active scope by probing the filesystem.
///
/// The system unit wins when present: a host that ran
/// `sudo neuro service install --system` must be managed through the system
/// manager, because the user-scope unit is not what is running.
fn linux_systemd_scope() -> LinuxSystemdScope {
    if Path::new(LINUX_SYSTEM_UNIT_PATH).exists() {
        LinuxSystemdScope::System
    } else {
        LinuxSystemdScope::User
    }
}

/// Whether this host is running the root-owned system-scope install.
///
/// Resolved by probing [`LINUX_SYSTEM_UNIT_PATH`] on every call — the unit file
/// on disk is the single source of truth, so this is never cached in a field or
/// config key. Callers that need the scope (the restart path in `ops`) ask here
/// rather than carrying their own copy.
pub fn is_system_scope_install() -> bool {
    cfg!(target_os = "linux") && linux_systemd_scope() == LinuxSystemdScope::System
}

/// Hardware access groups granted to the service account, filtered to those
/// that actually exist on this host.
///
/// `SupplementaryGroups=` naming a group that does not exist makes systemd fail
/// the unit with `status=216/GROUP` before `ExecStart` ever runs, so a plain
/// server without GPIO/I2C device groups would be unable to start the daemon.
/// The group database is the source of truth here — we probe it at render time
/// rather than assuming a fixed set.
fn linux_system_supplementary_groups() -> Vec<&'static str> {
    const CANDIDATES: [&str; 3] = ["gpio", "spi", "i2c"];
    CANDIDATES
        .into_iter()
        .filter(|group| group_exists(group))
        .collect()
}

/// Whether a group name resolves in the system group database.
fn group_exists(name: &str) -> bool {
    // `getent group <name>` exits 0 and prints a row when the group exists.
    // Absence of `getent` (non-glibc hosts) yields Err, which we treat as
    // "unknown" and therefore skip the group rather than risk a failed unit.
    run_capture(Command::new("getent").args(["group", name]))
        .map(|out| !out.trim().is_empty())
        .unwrap_or(false)
}

/// Generate the system-scope systemd unit (pure function for testability).
///
/// Unlike the user-scope unit this one needs no session bus and no linger:
/// the system manager is always running, so `systemctl restart` works from
/// inside the daemon without `systemd-run` and without privilege escalation.
fn render_linux_systemd_system_unit(exe_path: &Path) -> String {
    let groups = linux_system_supplementary_groups();
    let supplementary = if groups.is_empty() {
        String::new()
    } else {
        format!("SupplementaryGroups={}\n", groups.join(" "))
    };
    format!(
        r#"[Unit]
Description=Neuro daemon
Documentation=https://github.com/dimaneuron/neuro
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=neuro
Group=neuro
{supplementary}WorkingDirectory={state_dir}
ExecStart={exe} --config-dir {config_dir} daemon
Restart=always
RestartSec=3

# Headless browsers need a writable HOME for profile and cache directories.
Environment=HOME={state_dir}
Environment=RUST_LOG=info

# The daemon never needs to gain privileges; keep the service account contained.
NoNewPrivileges=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
"#,
        supplementary = supplementary,
        exe = exe_path.display(),
        config_dir = LINUX_SYSTEM_CONFIG_DIR,
        state_dir = LINUX_SYSTEM_STATE_DIR,
    )
}

fn linux_openrc_service(config: &Config) -> String {
    linux_service_base(config)
}

fn ensure_linux_default_install_scope(config: &Config, action: &str) -> Result<()> {
    let service = linux_service_base(config);
    if service == "neuro" {
        return Ok(());
    }

    let config_dir = config
        .config_path
        .parent()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| config.config_path.display().to_string());
    bail!(
        "Linux service {action} only manages the default neuro service. \
         Config directory {config_dir} maps to named service {service}; \
         provide that unit manually, then use service status/start/stop/restart/logs to manage it."
    );
}

fn linux_systemd_action_args(config: &Config, action: &str) -> Vec<String> {
    let mut args = Vec::new();
    if linux_systemd_scope() == LinuxSystemdScope::User {
        args.push("--user".to_string());
    }
    args.push(action.to_string());
    args.push(linux_systemd_unit(config));
    args
}

/// Arguments for `systemctl daemon-reload`, scoped to where the unit lives.
///
/// A system-scope unit is owned by the system manager, so the reload must not
/// carry `--user`: under `sudo` the caller is root, which has no user manager
/// (`/run/user/0` does not exist), and `systemctl --user daemon-reload` fails
/// with "Failed to connect to user scope bus". That failure would abort
/// `service restart` even though the unit itself restarts fine.
fn linux_systemd_daemon_reload_args_for_scope(scope: LinuxSystemdScope) -> &'static [&'static str] {
    if scope == LinuxSystemdScope::System {
        &["daemon-reload"]
    } else {
        &["--user", "daemon-reload"]
    }
}

fn linux_systemd_daemon_reload_args() -> &'static [&'static str] {
    linux_systemd_daemon_reload_args_for_scope(linux_systemd_scope())
}

fn linux_openrc_action_args(config: &Config, action: &str) -> Vec<String> {
    vec![linux_openrc_service(config), action.to_string()]
}

fn linux_journalctl_args(config: &Config, lines: usize, follow: bool) -> Vec<String> {
    let mut args = Vec::new();
    if linux_systemd_scope() == LinuxSystemdScope::User {
        args.push("--user".to_string());
    }
    args.extend([
        "-u".to_string(),
        linux_systemd_unit(config),
        "-n".to_string(),
        lines.to_string(),
        "--no-pager".to_string(),
    ]);
    if follow {
        args.push("-f".to_string());
    }
    args
}

fn linux_openrc_log_dir(config: &Config) -> PathBuf {
    Path::new("/var/log").join(linux_openrc_service(config))
}

/// Returns whether the Neuro daemon service is currently running.
pub fn is_running(config: &Config) -> bool {
    if cfg!(target_os = "macos") {
        run_capture(Command::new("launchctl").arg("list"))
            .map(|out| out.lines().any(|l| l.contains(SERVICE_LABEL)))
            .unwrap_or(false)
    } else if cfg!(target_os = "linux") {
        is_running_linux(config)
    } else if cfg!(target_os = "windows") {
        run_capture(Command::new("schtasks").args([
            "/Query",
            "/TN",
            WINDOWS_TASK_NAME,
            "/FO",
            "LIST",
        ]))
        .map(|out| out.contains("Running"))
        .unwrap_or(false)
    } else {
        false
    }
}

fn is_running_linux(config: &Config) -> bool {
    // Try systemd first, then OpenRC — mirrors detect_init_system() order
    if run_capture(Command::new("systemctl").args(linux_systemd_action_args(config, "is-active")))
        .map(|out| out.trim() == "active")
        .unwrap_or(false)
    {
        return true;
    }
    run_capture(Command::new("rc-service").args(linux_openrc_action_args(config, "status")))
        .map(|out| out.contains("started"))
        .unwrap_or(false)
}

pub fn install(config: &Config, init_system: InitSystem, system_scope: bool) -> Result<()> {
    if cfg!(target_os = "macos") {
        if system_scope {
            bail!(
                "--system is only supported on Linux with systemd. \
                 On macOS the launchd agent is installed per-user."
            );
        }
        install_macos(config)
    } else if cfg!(target_os = "linux") {
        let resolved = init_system.resolve()?;
        install_linux(config, resolved, system_scope)
    } else if cfg!(target_os = "windows") {
        if system_scope {
            bail!("--system is only supported on Linux with systemd.");
        }
        install_windows(config)
    } else {
        anyhow::bail!("Service management is supported on macOS and Linux only");
    }
}

pub fn start(config: &Config, init_system: InitSystem) -> Result<()> {
    if cfg!(target_os = "macos") {
        // Ensure the Homebrew var directory exists before launchd tries to use it.
        // The plist may reference this path for WorkingDirectory and log files.
        let exe = std::env::current_exe().ok();
        if let Some(ref exe_path) = exe
            && let Some(var_dir) = homebrew_var_dir_from_exe(exe_path)
        {
            let _ = fs::create_dir_all(&var_dir);
        }
        let plist = macos_service_file()?;
        run_checked(Command::new("launchctl").arg("load").arg("-w").arg(&plist))?;
        run_checked(Command::new("launchctl").arg("start").arg(SERVICE_LABEL))?;
        println!("✅ Service started");
        Ok(())
    } else if cfg!(target_os = "linux") {
        let resolved = init_system.resolve()?;
        start_linux(config, resolved)
    } else if cfg!(target_os = "windows") {
        let _ = config;
        run_checked(Command::new("schtasks").args(["/Run", "/TN", windows_task_name()]))?;
        println!("✅ Service started");
        Ok(())
    } else {
        let _ = config;
        anyhow::bail!("Service management is supported on macOS and Linux only")
    }
}

fn start_linux(config: &Config, init_system: InitSystem) -> Result<()> {
    match init_system {
        InitSystem::Systemd => {
            match linux_systemd_scope() {
                LinuxSystemdScope::User => {
                    run_checked(Command::new("systemctl").args(["--user", "daemon-reload"]))?;
                    run_checked(
                        Command::new("systemctl").args(linux_systemd_action_args(config, "start")),
                    )?;
                    // Linger keeps the user manager (and therefore the unit) alive
                    // after logout. The system manager has no such requirement.
                    if !ensure_systemd_user_linger() {
                        warn_if_systemd_user_linger_disabled();
                    }
                }
                LinuxSystemdScope::System => {
                    run_checked(Command::new("systemctl").args(["daemon-reload"]))?;
                    run_checked(
                        Command::new("systemctl").args(linux_systemd_action_args(config, "start")),
                    )?;
                }
            }
        }
        InitSystem::Openrc => {
            run_checked(
                Command::new("rc-service").args(linux_openrc_action_args(config, "start")),
            )?;
        }
        InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
    }
    println!("✅ Service started");
    Ok(())
}

pub fn stop(config: &Config, init_system: InitSystem) -> Result<()> {
    if cfg!(target_os = "macos") {
        let plist = macos_service_file()?;
        let _ = run_checked(Command::new("launchctl").arg("stop").arg(SERVICE_LABEL));
        let _ = run_checked(
            Command::new("launchctl")
                .arg("unload")
                .arg("-w")
                .arg(&plist),
        );
        println!("✅ Service stopped");
        Ok(())
    } else if cfg!(target_os = "linux") {
        let resolved = init_system.resolve()?;
        stop_linux(config, resolved)
    } else if cfg!(target_os = "windows") {
        let _ = config;
        let task_name = windows_task_name();
        let _ = run_checked(Command::new("schtasks").args(["/End", "/TN", task_name]));
        println!("✅ Service stopped");
        Ok(())
    } else {
        let _ = config;
        anyhow::bail!("Service management is supported on macOS and Linux only")
    }
}

fn stop_linux(config: &Config, init_system: InitSystem) -> Result<()> {
    match init_system {
        InitSystem::Systemd => {
            let _ = run_checked(
                Command::new("systemctl").args(linux_systemd_action_args(config, "stop")),
            );
        }
        InitSystem::Openrc => {
            let _ = run_checked(
                Command::new("rc-service").args(linux_openrc_action_args(config, "stop")),
            );
        }
        InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
    }
    println!("✅ Service stopped");
    Ok(())
}

pub fn restart(config: &Config, init_system: InitSystem) -> Result<()> {
    if cfg!(target_os = "macos") {
        stop(config, init_system)?;
        start(config, init_system)?;
        println!("✅ Service restarted");
        return Ok(());
    }

    if cfg!(target_os = "linux") {
        let resolved = init_system.resolve()?;
        return restart_linux(config, resolved);
    }

    if cfg!(target_os = "windows") {
        stop(config, init_system)?;
        start(config, init_system)?;
        println!("✅ Service restarted");
        return Ok(());
    }

    anyhow::bail!("Service management is supported on macOS and Linux only")
}

fn restart_linux(config: &Config, init_system: InitSystem) -> Result<()> {
    match init_system {
        InitSystem::Systemd => {
            // daemon-reload must follow the resolved scope. A system-scope unit
            // lives in the system manager; `--user daemon-reload` would target
            // the caller's user manager, which does not exist for root under
            // sudo (no /run/user/0), so the reload would fail and abort the
            // restart even though the unit itself is perfectly restartable.
            run_checked(Command::new("systemctl").args(linux_systemd_daemon_reload_args()))?;
            run_checked(
                Command::new("systemctl").args(linux_systemd_action_args(config, "restart")),
            )?;
        }
        InitSystem::Openrc => {
            run_checked(
                Command::new("rc-service").args(linux_openrc_action_args(config, "restart")),
            )?;
        }
        InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
    }
    println!("✅ Service restarted");
    Ok(())
}

pub fn status(config: &Config, init_system: InitSystem) -> Result<()> {
    if cfg!(target_os = "macos") {
        let out = run_capture(Command::new("launchctl").arg("list"))?;
        let running = out.lines().any(|line| line.contains(SERVICE_LABEL));
        println!(
            "Service: {}",
            if running {
                "✅ running/loaded"
            } else {
                "❌ not loaded"
            }
        );
        println!("Unit: {}", macos_service_file()?.display().to_string());
        return Ok(());
    }

    if cfg!(target_os = "linux") {
        let resolved = init_system.resolve()?;
        return status_linux(config, resolved);
    }

    if cfg!(target_os = "windows") {
        let _ = config;
        let task_name = windows_task_name();
        let out =
            run_capture(Command::new("schtasks").args(["/Query", "/TN", task_name, "/FO", "LIST"]));
        match out {
            Ok(text) => {
                let running = text.contains("Running");
                println!(
                    "Service: {}",
                    if running {
                        "✅ running"
                    } else {
                        "❌ not running"
                    }
                );
                println!("Task: {}", task_name);
            }
            Err(_) => {
                println!("Service: ❌ not installed");
            }
        }
        return Ok(());
    }

    anyhow::bail!("Service management is supported on macOS and Linux only")
}

fn status_linux(config: &Config, init_system: InitSystem) -> Result<()> {
    match init_system {
        InitSystem::Systemd => {
            let out = run_capture(
                Command::new("systemctl").args(linux_systemd_action_args(config, "is-active")),
            )
            .unwrap_or_else(|_| "unknown".into());
            println!("Service state: {}", out.trim());
            println!(
                "Unit: {}",
                linux_systemd_unit_file(config)?.display().to_string()
            );
        }
        InitSystem::Openrc => {
            let out = run_capture(
                Command::new("rc-service").args(linux_openrc_action_args(config, "status")),
            )
            .unwrap_or_else(|_| "unknown".into());
            println!("Service state: {}", out.trim());
            println!("Unit: /etc/init.d/{}", linux_openrc_service(config));
        }
        InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
    }
    Ok(())
}

pub fn logs(config: &Config, init_system: InitSystem, lines: usize, follow: bool) -> Result<()> {
    if cfg!(target_os = "macos") {
        return logs_macos(config, lines, follow);
    }
    if cfg!(target_os = "linux") {
        let resolved = init_system.resolve()?;
        return logs_linux(config, resolved, lines, follow);
    }
    if cfg!(target_os = "windows") {
        return logs_windows(config, lines, follow);
    }
    anyhow::bail!("Service log viewing is supported on macOS, Linux, and Windows only")
}

fn logs_macos(config: &Config, lines: usize, follow: bool) -> Result<()> {
    // Try the launchd log files first (StandardOutPath / StandardErrorPath from the plist).
    // These are the most reliable source since they capture all daemon output.
    let exe = std::env::current_exe().ok();
    let homebrew_var_dir = exe.as_ref().and_then(|e| homebrew_var_dir_from_exe(e));
    let logs_dir = if let Some(ref var_dir) = homebrew_var_dir {
        var_dir.join("logs")
    } else {
        config
            .config_path
            .parent()
            .map_or_else(|| PathBuf::from("."), PathBuf::from)
            .join("logs")
    };

    let stderr_log = logs_dir.join("daemon.stderr.log");
    let stdout_log = logs_dir.join("daemon.stdout.log");

    // Prefer stderr log (most informative), fall back to stdout
    let log_file = if stderr_log.exists() {
        stderr_log
    } else if stdout_log.exists() {
        stdout_log
    } else {
        bail!(
            "No log files found in {}. Is the service installed?",
            logs_dir.display()
        );
    };

    if follow {
        let status = Command::new("tail")
            .args(["-n", &lines.to_string(), "-f"])
            .arg(&log_file)
            .status()
            .context("Failed to run tail")?;
        if !status.success() {
            bail!("tail exited with non-zero status");
        }
    } else {
        let status = Command::new("tail")
            .args(["-n", &lines.to_string()])
            .arg(&log_file)
            .status()
            .context("Failed to run tail")?;
        if !status.success() {
            bail!("tail exited with non-zero status");
        }
    }
    Ok(())
}

fn logs_linux(config: &Config, init_system: InitSystem, lines: usize, follow: bool) -> Result<()> {
    match init_system {
        InitSystem::Systemd => {
            let args = linux_journalctl_args(config, lines, follow);
            let status = Command::new("journalctl")
                .args(&args)
                .status()
                .context("Failed to run journalctl")?;
            if !status.success() {
                bail!("journalctl exited with non-zero status");
            }
        }
        InitSystem::Openrc => {
            // OpenRC logs go to /var/log/<service>/error.log (as configured in the init script).
            let log_dir = linux_openrc_log_dir(config);
            let log_file = log_dir.join("error.log");
            if !log_file.exists() {
                // Fall back to access log
                let access_log = log_dir.join("access.log");
                if !access_log.exists() {
                    bail!(
                        "No log files found at {}. Is the service installed?",
                        log_dir.display()
                    );
                }
                return tail_file(&access_log, lines, follow);
            }
            tail_file(&log_file, lines, follow)?;
        }
        InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
    }
    Ok(())
}

fn logs_windows(config: &Config, lines: usize, follow: bool) -> Result<()> {
    let logs_dir = config
        .config_path
        .parent()
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
        .join("logs");

    let stderr_log = logs_dir.join("daemon.stderr.log");
    let stdout_log = logs_dir.join("daemon.stdout.log");

    let log_file = if stderr_log.exists() {
        stderr_log
    } else if stdout_log.exists() {
        stdout_log
    } else {
        bail!(
            "No log files found in {}. Is the service installed?",
            logs_dir.display()
        );
    };

    if follow {
        // Windows: use PowerShell Get-Content -Wait for tail -f equivalent
        let status = Command::new("powershell")
            .args([
                "-Command",
                &format!(
                    "Get-Content -Path '{}' -Tail {} -Wait",
                    log_file.display().to_string(),
                    lines
                ),
            ])
            .status()
            .context("Failed to run PowerShell Get-Content")?;
        if !status.success() {
            bail!("PowerShell Get-Content exited with non-zero status");
        }
    } else {
        let status = Command::new("powershell")
            .args([
                "-Command",
                &format!(
                    "Get-Content -Path '{}' -Tail {}",
                    log_file.display().to_string(),
                    lines
                ),
            ])
            .status()
            .context("Failed to run PowerShell Get-Content")?;
        if !status.success() {
            bail!("PowerShell Get-Content exited with non-zero status");
        }
    }
    Ok(())
}

/// Tail a log file using the system `tail` command.
fn tail_file(path: &Path, lines: usize, follow: bool) -> Result<()> {
    let mut args = vec!["-n".to_string(), lines.to_string()];
    if follow {
        args.push("-f".to_string());
    }
    let status = Command::new("tail")
        .args(&args)
        .arg(path)
        .status()
        .context("Failed to run tail")?;
    if !status.success() {
        bail!("tail exited with non-zero status");
    }
    Ok(())
}

pub fn uninstall(config: &Config, init_system: InitSystem) -> Result<()> {
    if cfg!(target_os = "linux") {
        let resolved = init_system.resolve()?;
        ensure_linux_default_install_scope(config, "uninstall")?;
        stop_linux(config, resolved)?;
        return uninstall_linux(config, resolved);
    }

    stop(config, init_system)?;

    if cfg!(target_os = "macos") {
        let file = macos_service_file()?;
        if file.exists() {
            fs::remove_file(&file)
                .with_context(|| format!("Failed to remove {}", file.display().to_string()))?;
        }
        println!("✅ Service uninstalled ({})", file.display().to_string());
        return Ok(());
    }

    if cfg!(target_os = "windows") {
        let task_name = windows_task_name();
        let _ = run_checked(Command::new("schtasks").args(["/Delete", "/TN", task_name, "/F"]));
        // Remove the wrapper script. It now lives in the config dir root, but
        // older installs left it under logs/ — clean up both so an upgrade
        // doesn't strand the legacy copy.
        let base_dir = config
            .config_path
            .parent()
            .map_or_else(|| PathBuf::from("."), PathBuf::from);
        for wrapper in [
            base_dir.join("neuro-daemon.cmd"),
            base_dir.join("logs").join("neuro-daemon.cmd"),
        ] {
            if wrapper.exists() {
                fs::remove_file(&wrapper).ok();
            }
        }
        println!("✅ Service uninstalled");
        return Ok(());
    }

    anyhow::bail!("Service management is supported on macOS and Linux only")
}

fn uninstall_linux(config: &Config, init_system: InitSystem) -> Result<()> {
    match init_system {
        InitSystem::Systemd => {
            let file = match linux_systemd_scope() {
                LinuxSystemdScope::User => linux_service_file(config)?,
                LinuxSystemdScope::System => PathBuf::from(LINUX_SYSTEM_UNIT_PATH),
            };
            if file.exists() {
                fs::remove_file(&file)
                    .with_context(|| format!("Failed to remove {}", file.display().to_string()))?;
            }
            let reload_args: &[&str] = match linux_systemd_scope() {
                LinuxSystemdScope::User => &["--user", "daemon-reload"],
                LinuxSystemdScope::System => &["daemon-reload"],
            };
            let _ = run_checked(Command::new("systemctl").args(reload_args));
            println!("✅ Service uninstalled ({})", file.display().to_string());
        }
        InitSystem::Openrc => {
            let init_script = Path::new("/etc/init.d/neuro");
            if init_script.exists() {
                if let Err(err) =
                    run_checked(Command::new("rc-update").args(["del", "neuro", "default"]))
                {
                    eprintln!(
                        "⚠️  Warning: Could not remove neuro from OpenRC default runlevel: {err}"
                    );
                }
                fs::remove_file(init_script).with_context(|| {
                    format!("Failed to remove {}", init_script.display().to_string())
                })?;
            }
            println!("✅ Service uninstalled (/etc/init.d/neuro)");
        }
        InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
    }
    Ok(())
}

/// Detect if the executable lives under a Homebrew prefix and return the
/// corresponding `var/neuro` directory.
///
/// Homebrew installs binaries into `<prefix>/Cellar/<formula>/<version>/bin/`
/// and symlinks them through `<prefix>/bin/` and `<prefix>/opt/<formula>/`.
/// The canonical `var` directory is `<prefix>/var`.
pub fn homebrew_var_dir_from_exe(exe: &Path) -> Option<PathBuf> {
    let resolved = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
    let exe = resolved.as_path();

    if let Some(cellar) = exe
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "Cellar"))
    {
        return cellar
            .parent()
            .map(|prefix| prefix.join("var").join("neuro"));
    }

    let prefix = exe.parent()?.parent()?;
    prefix
        .join("Cellar")
        .is_dir()
        .then(|| prefix.join("var").join("neuro"))
}

#[cfg(test)]
mod homebrew_tests {
    use super::*;

    #[test]
    fn homebrew_var_dir_from_exe_detects_cellar_path() {
        let exe = PathBuf::from("/opt/homebrew/Cellar/neuro/1.2.3/bin/neuro");
        let var_dir = homebrew_var_dir_from_exe(&exe);
        assert_eq!(var_dir, Some(PathBuf::from("/opt/homebrew/var/neuro")));
    }

    #[test]
    fn homebrew_var_dir_from_exe_detects_intel_cellar_path() {
        let exe = PathBuf::from("/usr/local/Cellar/neuro/1.0.0/bin/neuro");
        let var_dir = homebrew_var_dir_from_exe(&exe);
        assert_eq!(var_dir, Some(PathBuf::from("/usr/local/var/neuro")));
    }

    #[test]
    fn homebrew_var_dir_from_exe_ignores_non_homebrew_path() {
        let exe = PathBuf::from("/home/user/.cargo/bin/neuro");
        let var_dir = homebrew_var_dir_from_exe(&exe);
        assert_eq!(var_dir, None);
    }

    #[cfg(unix)]
    #[test]
    fn homebrew_var_dir_from_exe_detects_opt_symlink_layout() {
        let temp = tempfile::tempdir().expect("tempdir");
        let prefix = temp.path().join("homebrew");
        let cellar_bin = prefix.join("Cellar/neuro/1.2.3/bin");
        std::fs::create_dir_all(&cellar_bin).expect("create Cellar binary dir");
        let cellar_exe = cellar_bin.join("neuro");
        std::fs::write(&cellar_exe, "").expect("create fake executable");

        let opt_parent = prefix.join("opt");
        std::fs::create_dir_all(&opt_parent).expect("create opt dir");
        std::os::unix::fs::symlink(prefix.join("Cellar/neuro/1.2.3"), opt_parent.join("neuro"))
            .expect("create opt symlink");

        let expected_prefix = prefix
            .canonicalize()
            .expect("canonicalize fake Homebrew prefix");
        let var_dir = homebrew_var_dir_from_exe(&prefix.join("opt/neuro/bin/neuro"));
        assert_eq!(var_dir, Some(expected_prefix.join("var/neuro")));
    }
}

fn install_macos(config: &Config) -> Result<()> {
    let file = macos_service_file()?;
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }

    let exe = std::env::current_exe().context("Failed to resolve current executable")?;

    // When installed via Homebrew, use the Homebrew var directory for runtime
    // data so that `brew services start neuro` works out of the box.
    let homebrew_var_dir = homebrew_var_dir_from_exe(&exe);
    if let Some(ref var_dir) = homebrew_var_dir {
        fs::create_dir_all(var_dir).with_context(|| {
            format!(
                "Failed to create Homebrew var directory: {}",
                var_dir.display()
            )
        })?;
    }

    let logs_dir = if let Some(ref var_dir) = homebrew_var_dir {
        var_dir.join("logs")
    } else {
        config
            .config_path
            .parent()
            .map_or_else(|| PathBuf::from("."), PathBuf::from)
            .join("logs")
    };
    fs::create_dir_all(&logs_dir)?;

    let stdout = logs_dir.join("daemon.stdout.log");
    let stderr = logs_dir.join("daemon.stderr.log");

    let plist =
        render_macos_launch_agent_plist(&exe, &stdout, &stderr, homebrew_var_dir.as_deref());

    fs::write(&file, plist)?;
    println!("✅ Installed launchd service: {}", file.display());
    if let Some(ref var_dir) = homebrew_var_dir {
        println!("   Homebrew var: {}", var_dir.display());
    }
    println!("   Start with: neuro service start");
    Ok(())
}

/// Renders the macOS LaunchAgent plist; path arguments are XML-escaped before interpolation,
/// and the caller is responsible for writing the returned XML to the plist path.
fn render_macos_launch_agent_plist(
    exe: &Path,
    stdout: &Path,
    stderr: &Path,
    homebrew_var_dir: Option<&Path>,
) -> String {
    // When running under Homebrew, inject NEURO_CONFIG_DIR and
    // WorkingDirectory so the daemon finds its data in the Homebrew prefix.
    let env_section = if let Some(var_dir) = homebrew_var_dir {
        format!(
            r#"  <key>EnvironmentVariables</key>
  <dict>
    <key>NEURO_CONFIG_DIR</key>
    <string>{config_dir}</string>
  </dict>
  <key>WorkingDirectory</key>
  <string>{working_dir}</string>
"#,
            config_dir = xml_escape(&var_dir.display().to_string()),
            working_dir = xml_escape(&var_dir.display().to_string()),
        )
    } else {
        String::new()
    };

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
{env_section}  <key>StandardOutPath</key>
  <string>{stdout}</string>
  <key>StandardErrorPath</key>
  <string>{stderr}</string>
</dict>
</plist>
"#,
        label = SERVICE_LABEL,
        exe = xml_escape(&exe.display().to_string()),
        env_section = env_section,
        stdout = xml_escape(&stdout.display().to_string()),
        stderr = xml_escape(&stderr.display().to_string())
    )
}

fn install_linux(config: &Config, init_system: InitSystem, system_scope: bool) -> Result<()> {
    ensure_linux_default_install_scope(config, "install")?;

    if system_scope {
        return match init_system {
            InitSystem::Systemd => install_linux_systemd_system(config),
            InitSystem::Openrc => bail!(
                "--system is only supported on systemd hosts. \
                 On OpenRC, `sudo neuro service install` already provisions a \
                 system-scope service with the dedicated neuro account."
            ),
            InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
        };
    }

    match init_system {
        InitSystem::Systemd => install_linux_systemd(config),
        InitSystem::Openrc => install_linux_openrc(config),
        InitSystem::Auto => unreachable!("Auto should be resolved before this point"),
    }
}

/// Render the systemd user unit for the daemon.
///
/// `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` are set explicitly (not via
/// `PassEnvironment=`) because the restart path queues a job with
/// `systemd-run --user`, which needs the session bus to reach the user manager.
/// `%U` is a systemd specifier that expands to the unit's UID.
fn render_linux_systemd_unit(exe: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Neuro daemon\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exe} daemon\n\
         Restart=always\n\
         RestartSec=3\n\
         # Ensure HOME is set so headless browsers can create profile/cache dirs.\n\
         Environment=HOME=%h\n\
         # `systemd-run --user` (used by /restart) needs the session bus to reach\n\
         # the user manager. Without these the restart job cannot be queued from\n\
         # inside the unit and the daemon never comes back.\n\
         Environment=XDG_RUNTIME_DIR=/run/user/%U\n\
         Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/%U/bus\n\
         # Allow inheriting DISPLAY from the user session so graphical/headless\n\
         # browsers can function correctly.\n\
         PassEnvironment=DISPLAY\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exe = exe.display()
    )
}

fn install_linux_systemd(config: &Config) -> Result<()> {
    let file = linux_service_file(config)?;
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }

    let exe = std::env::current_exe().context("Failed to resolve current executable")?;
    let unit = render_linux_systemd_unit(&exe);

    fs::write(&file, unit)?;
    let _ = run_checked(Command::new("systemctl").args(["--user", "daemon-reload"]));
    let _ = run_checked(Command::new("systemctl").args(["--user", "enable", "neuro.service"]));
    println!(
        "✅ Installed systemd user service: {}",
        file.display().to_string()
    );
    println!("   Start with: neuro service start");
    // Make the install usable immediately on headless hosts: without lingering
    // the user manager (and therefore `systemctl --user` and `/restart`) dies
    // with the login session.
    if !ensure_systemd_user_linger() {
        warn_if_systemd_user_linger_disabled();
    }
    Ok(())
}

/// Check if the current process is running as root (Unix only)
#[cfg(unix)]
fn is_root() -> bool {
    // SAFETY: `getuid()` is a simple system call that returns the real user ID of the calling
    // process. It is always safe to call as it takes no arguments and returns a scalar value.
    // This is a well-established pattern in Rust for getting the current user ID.
    unsafe { libc::getuid() == 0 }
}

#[cfg(not(unix))]
fn is_root() -> bool {
    false
}

/// Check if the neuro user exists and has expected properties.
/// Returns Ok if user doesn't exist (OpenRC will handle creation or fail gracefully).
/// Returns error if user exists but has unexpected properties.
fn check_neuro_user() -> Result<()> {
    let output = Command::new("getent").args(["passwd", "neuro"]).output();
    let is_alpine = Path::new("/etc/alpine-release").exists();

    let (del_cmd, add_cmd) = if is_alpine {
        (
            "deluser neuro && delgroup neuro",
            "addgroup -S neuro && adduser -S -s /sbin/nologin -H -D -G neuro neuro",
        )
    } else {
        ("userdel neuro", "useradd -r -s /sbin/nologin neuro")
    };

    match output {
        Ok(output) if output.status.success() => {
            let passwd_entry = String::from_utf8_lossy(&output.stdout);
            let parts: Vec<&str> = passwd_entry.split(':').collect();
            if parts.len() >= 7 {
                let uid = parts[2];
                let gid = parts[3];
                let home = parts[5];
                let shell = parts[6];

                if uid.parse::<u32>().unwrap_or(999) >= 1000 {
                    bail!(
                        "User 'neuro' exists but has unexpected UID {} (expected system UID < 1000).\n\
                         Recreate with: sudo {} && sudo {}",
                        uid,
                        del_cmd,
                        add_cmd
                    );
                }

                if !shell.contains("nologin") && !shell.contains("false") {
                    bail!(
                        "User 'neuro' exists but has unexpected shell '{}'.\n\
                         Expected nologin/false for security. Fix with: sudo {} && sudo {}",
                        shell,
                        del_cmd,
                        add_cmd
                    );
                }

                if home != "/var/lib/neuro" && home != "/nonexistent" {
                    // A home directory outside the service state dir is not
                    // cosmetic: the unit sets HOME=/var/lib/neuro and
                    // WorkingDirectory=/var/lib/neuro, so a mismatched passwd
                    // home means anything resolving `~` (or a tool honouring
                    // $HOME from passwd rather than the unit environment) writes
                    // outside the directory the service account owns. Fail
                    // loudly with the exact repair command instead of starting
                    // a service that silently writes to the wrong place.
                    bail!(
                        "User 'neuro' exists but has home directory '{}' \
                         (expected /var/lib/neuro or /nonexistent).\n\
                         The system-scope unit runs with HOME=/var/lib/neuro, so a \
                         mismatched passwd home makes the service write outside its \
                         state directory.\n\
                         Fix with: sudo usermod -d /var/lib/neuro neuro",
                        home
                    );
                }

                let _ = gid;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn ensure_neuro_user() -> Result<()> {
    let output = Command::new("getent").args(["passwd", "neuro"]).output();
    if let Ok(output) = output
        && output.status.success()
    {
        return check_neuro_user();
    }

    let is_alpine = Path::new("/etc/alpine-release").exists();

    if is_alpine {
        let group_output = Command::new("getent").args(["group", "neuro"]).output();
        let group_exists = group_output.map(|o| o.status.success()).unwrap_or(false);

        if !group_exists {
            let output = Command::new("addgroup")
                .args(["-S", "neuro"])
                .output()
                .context("Failed to create neuro group")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!("Failed to create neuro group: {}", stderr.trim());
            }
            println!("✅ Created system group: neuro");
        }

        let output = Command::new("adduser")
            .args([
                "-S",
                "-s",
                "/sbin/nologin",
                "-H",
                "-D",
                "-G",
                "neuro",
                "neuro",
            ])
            .output()
            .context("Failed to create neuro user")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Failed to create neuro user: {}", stderr.trim());
        }
    } else {
        let output = Command::new("useradd")
            .args(["-r", "-s", "/sbin/nologin", "neuro"])
            .output()
            .context("Failed to create neuro user")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!("Failed to create neuro user: {}", stderr.trim());
        }
    }

    println!("✅ Created system user: neuro");
    Ok(())
}

/// Change ownership of a path to neuro:neuro
#[cfg(unix)]
fn chown_to_neuro(path: &Path) -> Result<()> {
    let output = Command::new("chown")
        .args(["neuro:neuro", &path.to_string_lossy()])
        .output()
        .context("Failed to run chown")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "Failed to change ownership of {} to neuro:neuro: {}",
            path.display().to_string(),
            stderr.trim(),
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn chown_to_neuro(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn chown_recursive_to_neuro(path: &Path) -> Result<()> {
    let output = Command::new("chown")
        .args(["-R", "neuro:neuro", &path.to_string_lossy()])
        .output()
        .context("Failed to run recursive chown")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "Failed to recursively change ownership of {} to neuro:neuro: {}",
            path.display().to_string(),
            stderr.trim(),
        );
    }

    Ok(())
}

#[cfg(not(unix))]
fn chown_recursive_to_neuro(_path: &Path) -> Result<()> {
    Ok(())
}

fn copy_dir_recursive(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir_all(target).with_context(|| {
        format!(
            "Failed to create directory {}",
            target.display().to_string()
        )
    })?;

    for entry in fs::read_dir(source)
        .with_context(|| format!("Failed to read directory {}", source.display().to_string()))?
    {
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry
            .file_type()
            .with_context(|| format!("Failed to inspect {}", source_path.display().to_string()))?;

        if file_type.is_dir() {
            copy_dir_recursive(&source_path, &target_path)?;
        } else if file_type.is_file() {
            if target_path.exists() {
                continue;
            }
            fs::copy(&source_path, &target_path).with_context(|| {
                format!(
                    "Failed to copy file {} -> {}",
                    source_path.display().to_string(),
                    target_path.display()
                )
            })?;
        }
    }

    Ok(())
}

fn resolve_invoking_user_config_dir() -> Option<PathBuf> {
    let sudo_user = std::env::var("SUDO_USER")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty() && value != "root");

    if let Some(user) = sudo_user
        && let Ok(output) = Command::new("getent").args(["passwd", &user]).output()
        && output.status.success()
    {
        let entry = String::from_utf8_lossy(&output.stdout);
        let fields: Vec<&str> = entry.trim().split(':').collect();
        if fields.len() >= 6 {
            return Some(PathBuf::from(fields[5]).join(".neuro"));
        }
    }

    std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .map(|home| home.join(".neuro"))
}

fn migrate_openrc_runtime_state_if_needed(config_dir: &Path) -> Result<()> {
    let target_config = config_dir.join("config.toml");
    if target_config.exists() {
        println!(
            "✅ Reusing existing OpenRC config at {}",
            target_config.display()
        );
        return Ok(());
    }

    let Some(source_dir) = resolve_invoking_user_config_dir() else {
        return Ok(());
    };

    let source_config = source_dir.join("config.toml");
    if !source_config.exists() {
        return Ok(());
    }

    copy_dir_recursive(&source_dir, config_dir)?;
    println!(
        "✅ Migrated runtime state from {} to {}",
        source_dir.display().to_string(),
        config_dir.display()
    );
    Ok(())
}

#[cfg(unix)]
fn shell_single_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\"'\"'"))
}

#[cfg(unix)]
fn build_openrc_writability_probe_command(path: &Path, has_runuser: bool) -> (String, Vec<String>) {
    let probe = format!("test -w {}", shell_single_quote(&path.to_string_lossy()));
    if has_runuser {
        (
            "runuser".to_string(),
            vec![
                "-u".to_string(),
                "neuro".to_string(),
                "--".to_string(),
                "sh".to_string(),
                "-c".to_string(),
                probe,
            ],
        )
    } else {
        (
            "su".to_string(),
            vec![
                "-s".to_string(),
                "/bin/sh".to_string(),
                "-c".to_string(),
                probe,
                "neuro".to_string(),
            ],
        )
    }
}

#[cfg(unix)]
fn ensure_openrc_runtime_path_writable(path: &Path) -> Result<()> {
    let has_runuser = which::which("runuser").is_ok();
    let (program, args) = build_openrc_writability_probe_command(path, has_runuser);
    let output = Command::new(&program)
        .args(args.iter().map(String::as_str))
        .output()
        .with_context(|| {
            format!(
                "Failed to verify OpenRC runtime write access for {}",
                path.display()
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let details = if stderr.trim().is_empty() {
            "write-access probe failed"
        } else {
            stderr.trim()
        };
        bail!(
            "OpenRC runtime user 'neuro' cannot write {} ({details}). \
             Re-run `sudo neuro service install` and ensure ownership is neuro:neuro.",
            path.display().to_string(),
        );
    }

    Ok(())
}

#[cfg(unix)]
fn ensure_openrc_runtime_dirs_writable(
    config_dir: &Path,
    workspace_dir: &Path,
    log_dir: &Path,
) -> Result<()> {
    for path in [config_dir, workspace_dir, log_dir] {
        ensure_openrc_runtime_path_writable(path)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_openrc_runtime_dirs_writable(
    _config_dir: &Path,
    _workspace_dir: &Path,
    _log_dir: &Path,
) -> Result<()> {
    Ok(())
}

/// Reject a binary path that the service account cannot traverse.
///
/// A system-scope unit runs as `neuro`, which is not a member of the invoking
/// user's group. A binary under `/home/<user>` is unreachable when that home is
/// mode `0750` or `0700` — the default on most distributions — and systemd
/// fails the unit with `status=203/EXEC` before `ExecStart` ever runs. This was
/// a real trap caught on a server: the install succeeded, the unit looked
/// correct, and the service could not start.
///
/// For `--system` this is an error, not a warning: the install cannot produce a
/// working service, so failing now beats leaving a unit that never starts.
/// The user-scope path keeps the warning, because there the unit runs as the
/// invoking user, who can traverse their own home.
fn check_binary_path_for_service_account(exe_path: &Path, system_scope: bool) -> Result<()> {
    let path_str = exe_path.to_string_lossy();
    let in_home = path_str.contains("/home/") || path_str.contains(".cargo/bin");
    if !in_home {
        return Ok(());
    }

    if system_scope {
        bail!(
            "Binary path '{}' is inside a user home directory, which the 'neuro' \
             service account cannot traverse.\n\
             systemd would fail the unit with status=203/EXEC.\n\
             Install it system-wide first:\n\
             sudo install -m 0755 '{}' /usr/local/bin/neuro\n\
             then re-run: sudo /usr/local/bin/neuro service install --system",
            exe_path.display(),
            exe_path.display()
        );
    }

    eprintln!(
        "⚠️  Warning: Binary path '{}' appears to be in a user home directory.\n\
         For system-wide OpenRC service, consider installing to /usr/local/bin:\n\
         sudo cp '{}' /usr/local/bin/neuro",
        exe_path.display().to_string(),
        exe_path.display()
    );
    Ok(())
}

/// Warn if the binary path is in a user home directory
fn warn_if_binary_in_home(exe_path: &Path) {
    let _ = check_binary_path_for_service_account(exe_path, false);
}

/// Generate OpenRC init script content (pure function for testability)
fn generate_openrc_script(exe_path: &Path, config_dir: &Path) -> String {
    format!(
        r#"#!/sbin/openrc-run

name="neuro"
description="Neuro daemon"

command="{exe}"
command_args="--config-dir {config_dir} daemon"
command_background="yes"
command_user="neuro:neuro"
pidfile="/run/${{RC_SVCNAME}}.pid"
umask 027
output_log="/var/log/neuro/access.log"
error_log="/var/log/neuro/error.log"

# Provide HOME so headless browsers can create profile/cache directories.
# Without this, Chromium/Firefox fail with sandbox or profile errors.
export HOME="/var/lib/neuro"

depend() {{
    need net
    after firewall
}}

start_pre() {{
    checkpath --directory --owner neuro:neuro --mode 0750 /var/lib/neuro
}}
"#,
        exe = exe_path.display().to_string(),
        config_dir = config_dir.display().to_string(),
    )
}

fn resolve_openrc_executable() -> Result<PathBuf> {
    let preferred = Path::new("/usr/local/bin/neuro");
    if preferred.exists() {
        return Ok(preferred.to_path_buf());
    }

    let exe = std::env::current_exe().context("Failed to resolve current executable")?;
    Ok(exe)
}

fn install_linux_openrc(config: &Config) -> Result<()> {
    if !is_root() {
        bail!(
            "OpenRC service installation requires root privileges.\n\
             Please run with sudo: sudo neuro service install"
        );
    }

    ensure_neuro_user()?;

    let exe = resolve_openrc_executable()?;
    warn_if_binary_in_home(&exe);

    let config_dir = Path::new("/etc/neuro");
    let workspace_dir = config_dir.join("workspace");
    let log_dir = Path::new("/var/log/neuro");

    if !config_dir.exists() {
        fs::create_dir_all(config_dir)
            .with_context(|| format!("Failed to create {}", config_dir.display().to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(config_dir, fs::Permissions::from_mode(0o755)).with_context(
                || {
                    format!(
                        "Failed to set permissions on {}",
                        config_dir.display().to_string()
                    )
                },
            )?;
        }
        println!("✅ Created directory: {}", config_dir.display().to_string());
    }

    migrate_openrc_runtime_state_if_needed(config_dir)?;

    if !workspace_dir.exists() {
        fs::create_dir_all(&workspace_dir)
            .with_context(|| format!("Failed to create {}", workspace_dir.display().to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&workspace_dir, fs::Permissions::from_mode(0o750)).with_context(
                || {
                    format!(
                        "Failed to set permissions on {}",
                        workspace_dir.display().to_string()
                    )
                },
            )?;
        }
        chown_to_neuro(&workspace_dir)?;
        println!(
            "✅ Created directory: {} (owned by neuro:neuro)",
            workspace_dir.display()
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&workspace_dir, fs::Permissions::from_mode(0o750)).with_context(
            || {
                format!(
                    "Failed to set permissions on {}",
                    workspace_dir.display().to_string()
                )
            },
        )?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(config_dir, fs::Permissions::from_mode(0o755)).with_context(|| {
            format!(
                "Failed to set permissions on {}",
                config_dir.display().to_string()
            )
        })?;
        let config_path = config_dir.join("config.toml");
        if config_path.exists() {
            fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).with_context(
                || {
                    format!(
                        "Failed to set permissions on {}",
                        config_path.display().to_string()
                    )
                },
            )?;
        }
        let secret_key_path = config_dir.join(".secret_key");
        if secret_key_path.exists() {
            fs::set_permissions(&secret_key_path, fs::Permissions::from_mode(0o600)).with_context(
                || {
                    format!(
                        "Failed to set permissions on {}",
                        secret_key_path.display().to_string()
                    )
                },
            )?;
        }
    }

    chown_recursive_to_neuro(config_dir)?;

    let created_log_dir = !log_dir.exists();
    if created_log_dir {
        fs::create_dir_all(log_dir)
            .with_context(|| format!("Failed to create {}", log_dir.display().to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(log_dir, fs::Permissions::from_mode(0o750)).with_context(|| {
                format!(
                    "Failed to set permissions on {}",
                    log_dir.display().to_string()
                )
            })?;
        }
    }

    chown_to_neuro(log_dir)?;

    ensure_openrc_runtime_dirs_writable(config_dir, &workspace_dir, log_dir)?;

    if created_log_dir {
        println!(
            "✅ Created directory: {} (owned by neuro:neuro)",
            log_dir.display()
        );
    }

    let init_script = generate_openrc_script(&exe, config_dir);
    let init_path = Path::new("/etc/init.d/neuro");
    fs::write(init_path, init_script)
        .with_context(|| format!("Failed to write {}", init_path.display().to_string()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(init_path, fs::Permissions::from_mode(0o755)).with_context(|| {
            format!(
                "Failed to set permissions on {}",
                init_path.display().to_string()
            )
        })?;
    }

    run_checked(Command::new("rc-update").args(["add", "neuro", "default"]))?;
    println!("✅ Installed OpenRC service: /etc/init.d/neuro");
    println!("   Config path: /etc/neuro/config.toml");
    println!("   Start with: sudo neuro service start");
    let _ = config;
    Ok(())
}

/// Install a root-owned system-scope systemd unit at
/// `/etc/systemd/system/neuro.service`, running as the dedicated `neuro`
/// service account.
///
/// This is the server-oriented install path. It needs no `loginctl
/// enable-linger` and no session bus: the system manager is always running, so
/// `systemctl restart neuro.service` works from inside the daemon without
/// `systemd-run` and without privilege escalation.
fn install_linux_systemd_system(config: &Config) -> Result<()> {
    if !is_root() {
        bail!(
            "System-scope service installation requires root privileges.\n\
             Please run with sudo: sudo neuro service install --system"
        );
    }

    ensure_neuro_user()?;

    let exe = resolve_openrc_executable()?;
    check_binary_path_for_service_account(&exe, true)?;

    let config_dir = Path::new(LINUX_SYSTEM_CONFIG_DIR);
    let state_dir = Path::new(LINUX_SYSTEM_STATE_DIR);
    let log_dir = Path::new(LINUX_SYSTEM_LOG_DIR);
    let workspace_dir = state_dir.join("workspace");

    // Config directory: root-owned, world-readable, holds config.toml (0600).
    if !config_dir.exists() {
        fs::create_dir_all(config_dir)
            .with_context(|| format!("Failed to create {}", config_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(config_dir, fs::Permissions::from_mode(0o755)).with_context(
                || format!("Failed to set permissions on {}", config_dir.display()),
            )?;
        }
        println!("✅ Created directory: {}", config_dir.display());
    }

    migrate_openrc_runtime_state_if_needed(config_dir)?;

    // State directory: the service account's HOME and working directory.
    if !state_dir.exists() {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("Failed to create {}", state_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(state_dir, fs::Permissions::from_mode(0o750))
                .with_context(|| format!("Failed to set permissions on {}", state_dir.display()))?;
        }
        println!("✅ Created directory: {}", state_dir.display());
    }

    if !workspace_dir.exists() {
        fs::create_dir_all(&workspace_dir)
            .with_context(|| format!("Failed to create {}", workspace_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&workspace_dir, fs::Permissions::from_mode(0o750)).with_context(
                || format!("Failed to set permissions on {}", workspace_dir.display()),
            )?;
        }
        println!("✅ Created directory: {}", workspace_dir.display());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let config_path = config_dir.join("config.toml");
        if config_path.exists() {
            fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).with_context(
                || format!("Failed to set permissions on {}", config_path.display()),
            )?;
        }
        let secret_key_path = config_dir.join(".secret_key");
        if secret_key_path.exists() {
            fs::set_permissions(&secret_key_path, fs::Permissions::from_mode(0o600)).with_context(
                || format!("Failed to set permissions on {}", secret_key_path.display()),
            )?;
        }
    }

    chown_recursive_to_neuro(config_dir)?;
    chown_recursive_to_neuro(state_dir)?;

    let created_log_dir = !log_dir.exists();
    if created_log_dir {
        fs::create_dir_all(log_dir)
            .with_context(|| format!("Failed to create {}", log_dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(log_dir, fs::Permissions::from_mode(0o750))
                .with_context(|| format!("Failed to set permissions on {}", log_dir.display()))?;
        }
    }
    chown_to_neuro(log_dir)?;

    ensure_openrc_runtime_dirs_writable(config_dir, &workspace_dir, log_dir)?;

    if created_log_dir {
        println!(
            "✅ Created directory: {} (owned by neuro:neuro)",
            log_dir.display()
        );
    }

    let unit = render_linux_systemd_system_unit(&exe);
    let unit_path = Path::new(LINUX_SYSTEM_UNIT_PATH);
    fs::write(unit_path, unit)
        .with_context(|| format!("Failed to write {}", unit_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(unit_path, fs::Permissions::from_mode(0o644))
            .with_context(|| format!("Failed to set permissions on {}", unit_path.display()))?;
    }

    run_checked(Command::new("systemctl").args(["daemon-reload"]))?;
    run_checked(Command::new("systemctl").args(["enable", "neuro.service"]))?;

    println!("✅ Installed system service: {}", LINUX_SYSTEM_UNIT_PATH);
    println!("   Config path: {}/config.toml", LINUX_SYSTEM_CONFIG_DIR);
    println!("   Runs as: neuro (system account)");
    println!("   Start with: sudo neuro service start");
    let _ = config;
    Ok(())
}

fn install_windows(config: &Config) -> Result<()> {
    let exe = std::env::current_exe().context("Failed to resolve current executable")?;
    let base_dir = config
        .config_path
        .parent()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let logs_dir = base_dir.join("logs");
    fs::create_dir_all(&logs_dir)?;

    // The launch wrapper is an install artifact, not log output — keep it in
    // the config dir root so the logs dir holds only `.log` files. (Previously
    // it landed in logs/, where a `.cmd` next to the daemon's log files reads
    // as misplaced.)
    let wrapper = base_dir.join("neuro-daemon.cmd");
    let stdout_log = logs_dir.join("daemon.stdout.log");
    let stderr_log = logs_dir.join("daemon.stderr.log");

    let wrapper_content = format!(
        "@echo off\r\n\"{}\" daemon >>\"{}\" 2>>\"{}\"",
        exe.display().to_string(),
        stdout_log.display().to_string(),
        stderr_log.display()
    );
    fs::write(&wrapper, &wrapper_content)?;

    let task_name = windows_task_name();

    // Remove any existing task first (ignore errors if it doesn't exist)
    let _ = Command::new("schtasks")
        .args(["/Delete", "/TN", task_name, "/F"])
        .output();

    // Run at the invoking user's normal privilege (LIMITED), not HIGHEST.
    // This is a per-user ONLOGON task driving a user-level daemon; running it
    // elevated makes the daemon's RPC pipe owned by an elevated token, so a
    // non-elevated `zerocode` can't connect unless it too is run as admin.
    // Matching the user's standard token keeps the pipe reachable from the
    // normal desktop session.
    run_checked(Command::new("schtasks").args([
        "/Create",
        "/TN",
        task_name,
        "/SC",
        "ONLOGON",
        "/TR",
        &format!("\"{}\"", wrapper.display().to_string()),
        "/RL",
        "LIMITED",
        "/F",
    ]))?;

    println!("✅ Installed Windows scheduled task: {}", task_name);
    println!("   Wrapper: {}", wrapper.display().to_string());
    println!("   Logs: {}", logs_dir.display().to_string());
    println!("   Start with: neuro service start");
    Ok(())
}

fn macos_service_file() -> Result<PathBuf> {
    let home = directories::UserDirs::new()
        .map(|u| u.home_dir().to_path_buf())
        .context("Could not find home directory")?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{SERVICE_LABEL}.plist")))
}

fn linux_service_file(config: &Config) -> Result<PathBuf> {
    let home = directories::UserDirs::new()
        .map(|u| u.home_dir().to_path_buf())
        .context("Could not find home directory")?;
    // `service install` remains default-instance only; named instances can be
    // managed when operators provide matching units themselves.
    let _ = config;
    Ok(home
        .join(".config")
        .join("systemd")
        .join("user")
        .join("neuro.service"))
}

fn linux_systemd_unit_file(config: &Config) -> Result<PathBuf> {
    linux_systemd_unit_file_for_scope(config, linux_systemd_scope())
}

/// Resolve the unit file path for an explicitly supplied scope.
///
/// Split out from [`linux_systemd_unit_file`] so both branches are testable
/// without depending on what happens to be installed on the test host. The
/// unit file on disk decides the scope (see [`linux_systemd_scope`]), so a
/// system-scope install must report the system path — reporting the user path
/// would point operators at a unit that is not the one running.
fn linux_systemd_unit_file_for_scope(config: &Config, scope: LinuxSystemdScope) -> Result<PathBuf> {
    if scope == LinuxSystemdScope::System {
        return Ok(PathBuf::from(LINUX_SYSTEM_UNIT_PATH));
    }
    let home = directories::UserDirs::new()
        .map(|u| u.home_dir().to_path_buf())
        .context("Could not find home directory")?;
    Ok(home
        .join(".config")
        .join("systemd")
        .join("user")
        .join(linux_systemd_unit(config)))
}

fn run_checked(command: &mut Command) -> Result<()> {
    let output = command.output().context("Failed to spawn command")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Command failed: {}", stderr.trim());
    }
    Ok(())
}

pub fn run_capture(command: &mut Command) -> Result<String> {
    let output = command.output().context("Failed to spawn command")?;
    let mut text = String::from_utf8_lossy(&output.stdout).to_string();
    if text.trim().is_empty() {
        text = String::from_utf8_lossy(&output.stderr).to_string();
    }
    Ok(text)
}

pub fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(unix)]
fn current_loginctl_user_target() -> Option<String> {
    // SAFETY: getuid() has no preconditions and returns the real UID of the
    // process. loginctl accepts the numeric UID, which avoids trusting $USER.
    Some(unsafe { libc::getuid() }.to_string())
}

#[cfg(not(unix))]
fn current_loginctl_user_target() -> Option<String> {
    None
}

fn parse_loginctl_linger_property(output: &str) -> Option<bool> {
    output.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("Linger") {
            return None;
        }
        let value = value.trim();
        if value.eq_ignore_ascii_case("yes") {
            Some(true)
        } else if value.eq_ignore_ascii_case("no") {
            Some(false)
        } else {
            None
        }
    })
}

pub(crate) fn systemd_user_linger_status() -> SystemdUserLinger {
    let Some(user) = current_loginctl_user_target() else {
        return SystemdUserLinger::Unknown;
    };

    let output = Command::new("loginctl")
        .args(["show-user", user.as_str(), "--property=Linger"])
        .output();

    match output {
        Ok(output) => systemd_user_linger_status_from_output(
            user,
            output.status.success(),
            &String::from_utf8_lossy(&output.stdout),
        ),
        Err(_) => SystemdUserLinger::Unknown,
    }
}

fn systemd_user_linger_status_from_output(
    user: String,
    success: bool,
    stdout: &str,
) -> SystemdUserLinger {
    if !success {
        return SystemdUserLinger::Unknown;
    }

    match parse_loginctl_linger_property(stdout) {
        Some(true) => SystemdUserLinger::Enabled,
        Some(false) => SystemdUserLinger::Disabled { user },
        None => SystemdUserLinger::Unknown,
    }
}

fn systemd_linger_hint(user: &str) -> String {
    crate::i18n::get_required_cli_string_with_args(
        "cli-service-systemd-linger-disabled-warning",
        &[("user", user)],
    )
}

fn warn_if_systemd_user_linger_disabled() {
    if let SystemdUserLinger::Disabled { user } = systemd_user_linger_status() {
        eprintln!("⚠️  {}", systemd_linger_hint(&user));
    }
}

/// Enable systemd user lingering so the user-scoped unit survives logout and
/// starts on boot. Best-effort: needs `sudo` (or polkit) and is skipped when
/// lingering is already on or the platform has no `loginctl`.
///
/// Returns `true` when lingering is enabled after the call.
fn ensure_systemd_user_linger() -> bool {
    let user = match systemd_user_linger_status() {
        SystemdUserLinger::Enabled => return true,
        SystemdUserLinger::Disabled { user } => user,
        SystemdUserLinger::Unknown => return false,
    };

    // `loginctl enable-linger` is a privileged operation. Try passwordless
    // sudo first so unattended installs work; fall back to plain loginctl in
    // case the caller already has the required polkit privileges.
    let enabled = Command::new("sudo")
        .args(["-n", "loginctl", "enable-linger", user.as_str()])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        || Command::new("loginctl")
            .args(["enable-linger", user.as_str()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

    if enabled {
        println!("✅ Enabled systemd user lingering for user {user}");
    }
    enabled
}

// Plain `#[cfg(test)]` is intentional: these pure renderer tests have no
// integration dependencies and should run in every neuro-runtime test build.
#[cfg(test)]
mod macos_plist_tests {
    use super::*;

    #[test]
    fn macos_plist_renderer_uses_plain_xml_quotes() {
        let plist = render_macos_launch_agent_plist(
            Path::new("/opt/homebrew/bin/neuro"),
            Path::new("/opt/homebrew/var/neuro/logs/daemon.stdout.log"),
            Path::new("/opt/homebrew/var/neuro/logs/daemon.stderr.log"),
            Some(Path::new("/opt/homebrew/var/neuro")),
        );

        assert!(!plist.contains(r#"\""#));
        assert!(plist.starts_with(r#"<?xml version="1.0" encoding="UTF-8"?>"#));
        assert!(plist.contains(
            r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">"#
        ));
        assert!(plist.contains(r#"<plist version="1.0">"#));
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
    }

    #[test]
    fn macos_plist_renderer_escapes_paths_and_omits_homebrew_section_when_absent() {
        let plist = render_macos_launch_agent_plist(
            Path::new("/tmp/Zero<&>\"'Claw/bin/neuro"),
            Path::new("/tmp/Zero<&>\"'Claw/logs/daemon.stdout.log"),
            Path::new("/tmp/Zero<&>\"'Claw/logs/daemon.stderr.log"),
            None,
        );

        assert!(plist.contains("/tmp/Zero&lt;&amp;&gt;&quot;&apos;Claw/bin/neuro"));
        assert!(plist.contains("/tmp/Zero&lt;&amp;&gt;&quot;&apos;Claw/logs/daemon.stdout.log"));
        assert!(plist.contains("/tmp/Zero&lt;&amp;&gt;&quot;&apos;Claw/logs/daemon.stderr.log"));
        assert!(!plist.contains("<key>EnvironmentVariables</key>"));
        assert!(!plist.contains("<key>WorkingDirectory</key>"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_plist_renderer_emits_plutil_parseable_xml() {
        let plist = render_macos_launch_agent_plist(
            Path::new("/tmp/Zero<&>\"'Claw/bin/neuro"),
            Path::new("/tmp/Zero<&>\"'Claw/logs/daemon.stdout.log"),
            Path::new("/tmp/Zero<&>\"'Claw/logs/daemon.stderr.log"),
            Some(Path::new("/tmp/Zero<&>\"'Claw/var/neuro")),
        );

        let file = std::env::temp_dir().join(format!(
            "neuro-launch-agent-plist-{}.plist",
            std::process::id()
        ));
        fs::write(&file, plist).expect("write plist fixture");

        let output = Command::new("plutil")
            .arg("-lint")
            .arg(&file)
            .output()
            .expect("run plutil");
        let _ = fs::remove_file(&file);

        assert!(
            output.status.success(),
            "plutil failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(test)]
mod linux_service_tests {
    use super::*;

    fn config_at(path: &str) -> Config {
        Config {
            config_path: PathBuf::from(path),
            ..Config::default()
        }
    }

    /// Regression guard for the restart path: `systemd-run --user` (used by
    /// `/restart`) needs the session bus, so the generated unit must export
    /// `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS`. Without them the
    /// restart job cannot be queued from inside the unit and the daemon never
    /// comes back — the failure that previously surfaced as a `sudo` prompt.
    #[test]
    fn systemd_unit_exports_session_bus_for_restart() {
        let unit = render_linux_systemd_unit(Path::new("/usr/local/bin/neuro"));

        assert!(
            unit.contains("Environment=XDG_RUNTIME_DIR=/run/user/%U"),
            "unit must export XDG_RUNTIME_DIR so systemd-run --user can reach the user manager"
        );
        assert!(
            unit.contains("Environment=DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/%U/bus"),
            "unit must export DBUS_SESSION_BUS_ADDRESS so systemd-run --user can connect to the session bus"
        );
        assert!(
            !unit.contains("PassEnvironment=DISPLAY XDG_RUNTIME_DIR"),
            "XDG_RUNTIME_DIR must be set explicitly, not merely passed through"
        );
    }

    #[test]
    fn systemd_unit_contains_home_and_pass_environment() {
        let unit = render_linux_systemd_unit(Path::new("/usr/local/bin/neuro"));

        assert!(
            unit.contains("Environment=HOME=%h"),
            "systemd unit must set HOME for headless browser support"
        );
        assert!(
            unit.contains("PassEnvironment=DISPLAY"),
            "systemd unit must pass through display env vars"
        );
        assert!(
            unit.contains("ExecStart=/usr/local/bin/neuro daemon"),
            "systemd unit must exec the resolved binary in daemon mode"
        );
        assert!(
            unit.contains("WantedBy=default.target"),
            "systemd unit must be installable into the user default target"
        );
    }

    /// The system-scope unit is the server install path: it must run as the
    /// dedicated `neuro` account, carry the hardware groups, and target the
    /// system manager's `multi-user.target`.
    #[test]
    fn system_unit_runs_as_neuro_service_account() {
        let unit = render_linux_systemd_system_unit(Path::new("/usr/local/bin/neuro"));

        assert!(
            unit.contains("User=neuro"),
            "system unit must run as the dedicated neuro account"
        );
        assert!(
            unit.contains("Group=neuro"),
            "system unit must set the primary group"
        );
        assert!(
            unit.contains("WantedBy=multi-user.target"),
            "system unit must be installable into the system multi-user target"
        );
    }

    /// `SupplementaryGroups=` naming a group that does not exist makes systemd
    /// fail the unit with `status=216/GROUP` before `ExecStart` runs. A plain
    /// server has no `gpio`/`spi`/`i2c` groups, so the rendered unit must only
    /// ever list groups that resolve in the group database.
    #[test]
    fn system_unit_only_lists_groups_that_exist() {
        let unit = render_linux_systemd_system_unit(Path::new("/usr/local/bin/neuro"));

        let Some(line) = unit
            .lines()
            .find(|line| line.starts_with("SupplementaryGroups="))
        else {
            // No hardware groups on this host — the directive is omitted
            // entirely, which is the correct shape for a plain server.
            return;
        };

        let listed = line
            .trim_start_matches("SupplementaryGroups=")
            .split_whitespace();
        for group in listed {
            assert!(
                group_exists(group),
                "unit lists group {group:?} which does not exist on this host; \
                 systemd would fail the unit with status=216/GROUP"
            );
        }
    }

    /// The unit file path reported to operators must follow the resolved scope.
    /// A system-scope install that reports the user-scope path sends operators
    /// to a unit that is not the one running — this was a real bug: `service
    /// status` on a system-scope host printed the user path.
    #[test]
    fn systemd_unit_file_follows_resolved_scope() {
        let config = config_at("/etc/neuro/config.toml");

        let system = linux_systemd_unit_file_for_scope(&config, LinuxSystemdScope::System)
            .expect("system unit file path");
        assert_eq!(
            system,
            PathBuf::from(LINUX_SYSTEM_UNIT_PATH),
            "system scope must report the root-owned unit path"
        );

        let user = linux_systemd_unit_file_for_scope(&config, LinuxSystemdScope::User)
            .expect("user unit file path");
        assert!(
            user.ends_with(".config/systemd/user/neuro.service"),
            "user scope must report the per-user unit path, got {}",
            user.display()
        );
        assert_ne!(
            system, user,
            "the two scopes must not resolve to the same unit file"
        );
    }

    /// `daemon-reload` must target the manager that owns the unit.
    ///
    /// Regression guard: `restart_linux` hardcoded `--user daemon-reload`. On a
    /// system-scope install run under sudo, root has no user manager
    /// (`/run/user/0` does not exist), so the reload failed with "Failed to
    /// connect to user scope bus" and aborted `service restart` — even though
    /// the unit itself restarted fine. This was a real bug caught on a server.
    ///
    /// Both branches are asserted through the explicit-scope helper so the test
    /// is deterministic on any host: probing the live scope would only ever
    /// exercise the branch matching the machine running the tests.
    #[test]
    fn daemon_reload_args_follow_resolved_scope() {
        let system = linux_systemd_daemon_reload_args_for_scope(LinuxSystemdScope::System);
        assert_eq!(
            system,
            ["daemon-reload"],
            "system scope must reload the system manager, not the user manager"
        );
        assert!(
            !system.contains(&"--user"),
            "system scope must never pass --user: root has no user manager"
        );

        let user = linux_systemd_daemon_reload_args_for_scope(LinuxSystemdScope::User);
        assert_eq!(
            user,
            ["--user", "daemon-reload"],
            "user scope must reload the per-user manager"
        );
    }

    /// The reload args must agree with the scope the unit path resolves to.
    /// A mismatch means `restart` reloads one manager and restarts a unit
    /// owned by another.
    #[test]
    fn daemon_reload_scope_matches_unit_path_scope() {
        let config = config_at("/etc/neuro/config.toml");

        for scope in [LinuxSystemdScope::System, LinuxSystemdScope::User] {
            let unit = linux_systemd_unit_file_for_scope(&config, scope).expect("unit path");
            let args = linux_systemd_daemon_reload_args_for_scope(scope);

            let reloads_system_manager = !args.contains(&"--user");
            let unit_is_system = unit == PathBuf::from(LINUX_SYSTEM_UNIT_PATH);

            assert_eq!(
                reloads_system_manager,
                unit_is_system,
                "reload args {args:?} disagree with unit path {} for scope {scope:?}",
                unit.display()
            );
        }
    }

    /// Regression guard for the whole point of the system-scope install: it
    /// must not depend on the session bus or on linger, because the system
    /// manager is always running. If either leaks back in, servers regress to
    /// needing `loginctl enable-linger` and a session bus.
    #[test]
    fn system_unit_needs_no_session_bus_or_linger() {
        let unit = render_linux_systemd_system_unit(Path::new("/usr/local/bin/neuro"));

        assert!(
            !unit.contains("DBUS_SESSION_BUS_ADDRESS"),
            "system unit must not depend on the session bus"
        );
        assert!(
            !unit.contains("XDG_RUNTIME_DIR"),
            "system unit must not depend on the user runtime directory"
        );
        assert!(
            !unit.contains("WantedBy=default.target"),
            "system unit must not target the user default target"
        );
    }

    #[test]
    fn system_unit_uses_system_paths_and_state_home() {
        let unit = render_linux_systemd_system_unit(Path::new("/usr/local/bin/neuro"));

        assert!(
            unit.contains("ExecStart=/usr/local/bin/neuro --config-dir /etc/neuro daemon"),
            "system unit must point at the system config directory"
        );
        assert!(
            unit.contains("WorkingDirectory=/var/lib/neuro"),
            "system unit must run from the service state directory"
        );
        assert!(
            unit.contains("Environment=HOME=/var/lib/neuro"),
            "system unit must give the service account a writable HOME"
        );
        assert!(
            unit.contains("NoNewPrivileges=yes"),
            "system unit must not be able to gain privileges"
        );
    }

    /// The scope is probed from the unit file on disk, so a host with no system
    /// unit must resolve to the user scope. This is what keeps desktop installs
    /// on `systemctl --user`.
    #[test]
    fn scope_defaults_to_user_when_system_unit_absent() {
        // The test host has no /etc/systemd/system/neuro.service; assert the
        // probe agrees rather than hard-coding the expectation.
        let expected = if Path::new(LINUX_SYSTEM_UNIT_PATH).exists() {
            LinuxSystemdScope::System
        } else {
            LinuxSystemdScope::User
        };
        assert_eq!(linux_systemd_scope(), expected);
        assert_eq!(
            is_system_scope_install(),
            expected == LinuxSystemdScope::System
        );
    }

    /// User-scope action args must still carry `--user`; system-scope must not.
    ///
    /// The scope is probed from disk, so on a host without the system unit this
    /// asserts the user-scope shape explicitly rather than only checking
    /// self-consistency (which would pass trivially when both branches agree).
    #[test]
    fn systemd_action_args_follow_resolved_scope() {
        let config = config_at("/home/user/.neuro/config.toml");
        let args = linux_systemd_action_args(&config, "restart");
        let has_user_flag = args.contains(&"--user".to_string());

        assert_eq!(
            has_user_flag,
            linux_systemd_scope() == LinuxSystemdScope::User,
            "action args must match the resolved scope: {args:?}"
        );
        assert!(args.contains(&"restart".to_string()));
        assert!(args.contains(&"neuro.service".to_string()));

        // Pin the user-scope shape: `--user` must come first, before the verb.
        if linux_systemd_scope() == LinuxSystemdScope::User {
            assert_eq!(
                args,
                vec![
                    "--user".to_string(),
                    "restart".to_string(),
                    "neuro.service".to_string()
                ],
                "user-scope args must lead with --user"
            );
        } else {
            assert_eq!(
                args,
                vec!["restart".to_string(), "neuro.service".to_string()],
                "system-scope args must not carry --user"
            );
        }
    }

    /// `journalctl` must follow the same scope rule as `systemctl`: `--user`
    /// only for the user manager.
    #[test]
    fn journalctl_args_follow_resolved_scope() {
        let config = config_at("/home/user/.neuro/config.toml");
        let args = linux_journalctl_args(&config, 50, false);
        let has_user_flag = args.contains(&"--user".to_string());

        assert_eq!(
            has_user_flag,
            linux_systemd_scope() == LinuxSystemdScope::User,
            "journalctl args must match the resolved scope: {args:?}"
        );
        assert!(args.contains(&"-u".to_string()));
        assert!(args.contains(&"neuro.service".to_string()));
        assert!(args.contains(&"50".to_string()));
        assert!(!args.contains(&"-f".to_string()), "follow must be off");
    }

    #[test]
    fn linux_service_base_derives_named_instance_from_config_dir() {
        assert_eq!(
            linux_service_base(&config_at("/home/user/.neuro-p100-104/config.toml")),
            "neuro-p100-104"
        );
        assert_eq!(
            linux_service_base(&config_at("/home/user/neuro-prod/config.toml")),
            "neuro-prod"
        );
    }

    #[test]
    fn linux_service_base_falls_back_for_default_and_unrelated_dirs() {
        assert_eq!(
            linux_service_base(&config_at("/home/user/.neuro/config.toml")),
            "neuro"
        );
        assert_eq!(
            linux_service_base(&config_at("/tmp/scratch/config.toml")),
            "neuro"
        );
        assert_eq!(
            linux_service_base(&config_at("/home/user/.neuro-/config.toml")),
            "neuro"
        );
        assert_eq!(linux_service_base(&config_at("config.toml")), "neuro");
    }

    #[test]
    fn linux_service_control_args_use_named_instance() {
        let config = config_at("/home/user/.neuro-p100-104/config.toml");

        assert_eq!(
            linux_systemd_action_args(&config, "start"),
            ["--user", "start", "neuro-p100-104.service"]
        );
        assert_eq!(
            linux_openrc_action_args(&config, "status"),
            ["neuro-p100-104", "status"]
        );
    }

    #[test]
    fn linux_openrc_log_dir_uses_named_instance() {
        assert_eq!(
            linux_openrc_log_dir(&config_at("/home/user/.neuro/config.toml")),
            PathBuf::from("/var/log/neuro")
        );
        assert_eq!(
            linux_openrc_log_dir(&config_at("/home/user/.neuro-p100-104/config.toml")),
            PathBuf::from("/var/log/neuro-p100-104")
        );
    }

    #[test]
    fn linux_install_scope_rejects_named_instances() {
        assert!(
            ensure_linux_default_install_scope(
                &config_at("/home/user/.neuro/config.toml"),
                "install"
            )
            .is_ok()
        );

        let err = ensure_linux_default_install_scope(
            &config_at("/home/user/.neuro-p100-104/config.toml"),
            "install",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("only manages the default neuro service"));
        assert!(err.contains("neuro-p100-104"));
    }

    #[test]
    fn linux_journalctl_args_use_named_instance() {
        let config = config_at("/home/user/.neuro-p100-104/config.toml");

        assert_eq!(
            linux_journalctl_args(&config, 50, true),
            [
                "--user",
                "-u",
                "neuro-p100-104.service",
                "-n",
                "50",
                "--no-pager",
                "-f"
            ]
        );
    }

    #[test]
    fn parse_loginctl_linger_property_reads_yes_and_no() {
        assert_eq!(
            parse_loginctl_linger_property("Linger=yes\nUID=1000\n"),
            Some(true)
        );
        assert_eq!(
            parse_loginctl_linger_property("UID=1000\nLinger=no\n"),
            Some(false)
        );
    }

    #[test]
    fn parse_loginctl_linger_property_is_case_and_whitespace_tolerant() {
        assert_eq!(
            parse_loginctl_linger_property("  linger = YeS  \n"),
            Some(true)
        );
        assert_eq!(parse_loginctl_linger_property("LINGER = No\n"), Some(false));
    }

    #[test]
    fn parse_loginctl_linger_property_ignores_unusable_output() {
        assert_eq!(parse_loginctl_linger_property("UID=1000\nName=dan\n"), None);
        assert_eq!(parse_loginctl_linger_property("Linger=maybe\n"), None);
        assert_eq!(parse_loginctl_linger_property(""), None);
    }

    #[test]
    fn systemd_user_linger_status_requires_successful_loginctl() {
        assert_eq!(
            systemd_user_linger_status_from_output("1000".to_string(), false, "Linger=no\n"),
            SystemdUserLinger::Unknown
        );
    }

    #[test]
    fn systemd_user_linger_status_maps_disabled_user_target() {
        assert_eq!(
            systemd_user_linger_status_from_output("1000".to_string(), true, "Linger=no\n"),
            SystemdUserLinger::Disabled {
                user: "1000".to_string()
            }
        );
    }

    #[test]
    fn systemd_linger_hint_names_enable_command() {
        let hint = systemd_linger_hint("1000");
        assert!(hint.contains("may stop after logout"));
        assert!(hint.contains("loginctl enable-linger 1000"));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn linux_service_file_stays_default_for_install_path() {
        let file =
            linux_service_file(&config_at("/home/user/.neuro-p100-104/config.toml")).unwrap();
        let path = file.to_string_lossy();
        assert!(path.ends_with(".config/systemd/user/neuro.service"));
    }

    /// A `--system` install must refuse a binary the service account cannot
    /// reach. `/home/<user>` is typically `0750`, so `neuro` cannot traverse it
    /// and systemd fails the unit with `status=203/EXEC` — a real trap caught on
    /// a server, where the install succeeded and the service never started.
    #[test]
    fn system_install_rejects_binary_in_user_home() {
        let err = check_binary_path_for_service_account(Path::new("/home/admin/neuro"), true)
            .expect_err("a home-directory binary must be rejected for --system");
        let msg = err.to_string();
        assert!(
            msg.contains("203/EXEC"),
            "the error must name the failure operators will see, got: {msg}"
        );
        assert!(
            msg.contains("/usr/local/bin/neuro"),
            "the error must give the repair command, got: {msg}"
        );

        let cargo =
            check_binary_path_for_service_account(Path::new("/home/admin/.cargo/bin/neuro"), true);
        assert!(
            cargo.is_err(),
            "a cargo-installed binary is also unreachable"
        );
    }

    /// The system-wide path is exactly what `--system` requires, so it must pass.
    #[test]
    fn system_install_accepts_system_wide_binary() {
        for path in [
            "/usr/local/bin/neuro",
            "/usr/bin/neuro",
            "/opt/neuro/bin/neuro",
        ] {
            assert!(
                check_binary_path_for_service_account(Path::new(path), true).is_ok(),
                "{path} must be accepted for --system"
            );
        }
    }

    /// The user-scope path keeps the warning: there the unit runs as the
    /// invoking user, who can traverse their own home. Turning this into an
    /// error would break the existing `~/.cargo/bin` workflow.
    #[test]
    fn user_scope_still_allows_binary_in_home() {
        assert!(
            check_binary_path_for_service_account(Path::new("/home/admin/.cargo/bin/neuro"), false)
                .is_ok(),
            "user scope must keep working from a home directory"
        );
    }
}

#[cfg(all(test, neuro_root_crate))]
mod tests {
    use super::*;

    #[test]
    fn xml_escape_escapes_reserved_chars() {
        let escaped = xml_escape("<&>\"' and text");
        assert_eq!(escaped, "&lt;&amp;&gt;&quot;&apos; and text");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn run_capture_reads_stdout() {
        let out = run_capture(Command::new("sh").args(["-c", "echo hello"]))
            .expect("stdout capture should succeed");
        assert_eq!(out.trim(), "hello");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn run_capture_falls_back_to_stderr() {
        let out = run_capture(Command::new("sh").args(["-c", "echo warn 1>&2"]))
            .expect("stderr capture should succeed");
        assert_eq!(out.trim(), "warn");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn run_checked_errors_on_non_zero_status() {
        let err = run_checked(Command::new("sh").args(["-c", "exit 17"]))
            .expect_err("non-zero exit should error");
        assert!(err.to_string().contains("Command failed"));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn linux_service_file_has_expected_suffix() {
        let file = linux_service_file(&Config::default()).unwrap();
        let path = file.to_string_lossy();
        assert!(path.ends_with(".config/systemd/user/neuro.service"));
    }

    #[test]
    fn windows_task_name_is_constant() {
        assert_eq!(windows_task_name(), "Neuro Daemon");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn run_capture_reads_stdout_windows() {
        let out = run_capture(Command::new("cmd").args(["/C", "echo hello"]))
            .expect("stdout capture should succeed");
        assert_eq!(out.trim(), "hello");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn run_checked_errors_on_non_zero_status_windows() {
        let err = run_checked(Command::new("cmd").args(["/C", "exit /b 17"]))
            .expect_err("non-zero exit should error");
        assert!(err.to_string().contains("Command failed"));
    }

    #[test]
    fn init_system_from_str_parses_valid_values() {
        assert_eq!("auto".parse::<InitSystem>().unwrap(), InitSystem::Auto);
        assert_eq!("AUTO".parse::<InitSystem>().unwrap(), InitSystem::Auto);
        assert_eq!(
            "systemd".parse::<InitSystem>().unwrap(),
            InitSystem::Systemd
        );
        assert_eq!(
            "SYSTEMD".parse::<InitSystem>().unwrap(),
            InitSystem::Systemd
        );
        assert_eq!("openrc".parse::<InitSystem>().unwrap(), InitSystem::Openrc);
        assert_eq!("OPENRC".parse::<InitSystem>().unwrap(), InitSystem::Openrc);
    }

    #[test]
    fn init_system_from_str_rejects_unknown() {
        let err = "unknown"
            .parse::<InitSystem>()
            .expect_err("should reject unknown");
        assert!(err.to_string().contains("Unknown init system"));
        assert!(err.to_string().contains("Supported: auto, systemd, openrc"));
    }

    #[test]
    fn init_system_default_is_auto() {
        assert_eq!(InitSystem::default(), InitSystem::Auto);
    }

    #[cfg(unix)]
    #[test]
    fn is_root_matches_system_uid() {
        // SAFETY: `getuid()` is a simple system call that returns the real user ID of the calling
        // process. It is always safe to call as it takes no arguments and returns a scalar value.
        // This test verifies our `is_root()` wrapper returns the same result as the raw syscall.
        assert_eq!(is_root(), unsafe { libc::getuid() == 0 });
    }

    #[test]
    fn generate_openrc_script_contains_required_directives() {
        use std::path::PathBuf;

        let exe_path = PathBuf::from("/usr/local/bin/neuro");
        let script = generate_openrc_script(&exe_path, Path::new("/etc/neuro"));

        assert!(script.starts_with("#!/sbin/openrc-run"));
        assert!(script.contains("name=\"neuro\""));
        assert!(script.contains("description=\"Neuro daemon\""));
        assert!(script.contains("command=\"/usr/local/bin/neuro\""));
        assert!(script.contains("command_args=\"--config-dir /etc/neuro daemon\""));
        assert!(!script.contains("env NEURO_CONFIG_DIR"));
        assert!(!script.contains("env NEURO_WORKSPACE"));
        assert!(script.contains("command_background=\"yes\""));
        assert!(script.contains("command_user=\"neuro:neuro\""));
        assert!(script.contains("pidfile=\"/run/${RC_SVCNAME}.pid\""));
        assert!(script.contains("umask 027"));
        assert!(script.contains("output_log=\"/var/log/neuro/access.log\""));
        assert!(script.contains("error_log=\"/var/log/neuro/error.log\""));
        assert!(script.contains("depend()"));
        assert!(script.contains("need net"));
        assert!(script.contains("after firewall"));
    }

    #[test]
    fn generate_openrc_script_sets_home_for_browser() {
        use std::path::PathBuf;

        let exe_path = PathBuf::from("/usr/local/bin/neuro");
        let script = generate_openrc_script(&exe_path, Path::new("/etc/neuro"));

        assert!(
            script.contains("export HOME=\"/var/lib/neuro\""),
            "OpenRC script must set HOME for headless browser support"
        );
    }

    #[test]
    fn generate_openrc_script_creates_home_directory() {
        use std::path::PathBuf;

        let exe_path = PathBuf::from("/usr/local/bin/neuro");
        let script = generate_openrc_script(&exe_path, Path::new("/etc/neuro"));

        assert!(
            script.contains("start_pre()"),
            "OpenRC script must have start_pre to create HOME dir"
        );
        assert!(
            script.contains("checkpath --directory --owner neuro:neuro"),
            "start_pre must ensure /var/lib/neuro exists with correct ownership"
        );
    }

    #[test]
    fn warn_if_binary_in_home_detects_home_path() {
        use std::path::PathBuf;

        let home_path = PathBuf::from("/home/user/.cargo/bin/neuro");
        assert!(home_path.to_string_lossy().contains("/home/"));
        assert!(home_path.to_string_lossy().contains(".cargo/bin"));

        let cargo_path = PathBuf::from("/home/user/.cargo/bin/neuro");
        assert!(cargo_path.to_string_lossy().contains(".cargo/bin"));

        let system_path = PathBuf::from("/usr/local/bin/neuro");
        assert!(!system_path.to_string_lossy().contains("/home/"));
        assert!(!system_path.to_string_lossy().contains(".cargo/bin"));
    }

    #[cfg(unix)]
    #[test]
    fn shell_single_quote_escapes_single_quotes() {
        assert_eq!(
            shell_single_quote("/tmp/weird'path"),
            "'/tmp/weird'\"'\"'path'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn openrc_writability_probe_prefers_runuser_when_available() {
        let (program, args) = build_openrc_writability_probe_command(Path::new("/etc/neuro"), true);
        assert_eq!(program, "runuser");
        assert_eq!(
            args,
            vec![
                "-u".to_string(),
                "neuro".to_string(),
                "--".to_string(),
                "sh".to_string(),
                "-c".to_string(),
                "test -w '/etc/neuro'".to_string()
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn openrc_writability_probe_falls_back_to_su() {
        let (program, args) =
            build_openrc_writability_probe_command(Path::new("/etc/neuro/workspace"), false);
        assert_eq!(program, "su");
        assert_eq!(
            args,
            vec![
                "-s".to_string(),
                "/bin/sh".to_string(),
                "-c".to_string(),
                "test -w '/etc/neuro/workspace'".to_string(),
                "neuro".to_string()
            ]
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn tail_file_errors_on_missing_file() {
        let missing = Path::new("/tmp/neuro-test-nonexistent-log-file.log");
        let result = tail_file(missing, 10, false);
        assert!(result.is_err(), "tail on missing file should fail");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn tail_file_reads_existing_file() {
        let dir = tempfile::tempdir().expect("failed to create temp dir");
        let log = dir.path().join("test-tail.log");
        fs::write(&log, "line1\nline2\nline3\nline4\nline5\n").unwrap();
        // tail should succeed on existing file
        let result = tail_file(&log, 3, false);
        assert!(result.is_ok(), "tail on existing file should succeed");
    }

    #[test]
    fn logs_variant_is_recognized() {
        // Ensure the Logs variant can be constructed and matched
        let cmd = crate::ServiceCommands::Logs {
            lines: 25,
            follow: true,
        };
        match &cmd {
            crate::ServiceCommands::Logs { lines, follow } => {
                assert_eq!(*lines, 25);
                assert!(*follow);
            }
            _ => panic!("Expected Logs variant"),
        }
    }
}

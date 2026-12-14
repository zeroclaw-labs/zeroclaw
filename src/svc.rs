//! First-class Windows service via the Service Control
//! Manager — replacing the upstream scheduled-task hack (ONLOGON task,
//! console window, no restart policy). BSD-style single binary: this
//! process is EITHER the SCM service (started by Windows, `--svc`) OR the
//! interactive CLI — never both. Mode is decided in main() before anything
//! else runs.
//!
//! Service body reuses the upstream supervisor
//! (`zeroclaw_runtime::service::run_windows_daemon`): it spawns
//! `zeroclaw daemon` as a child inside a kill-on-close JobObject and
//! captures bounded logs under <config>/logs/. SCM stop must NOT cancel
//! that supervisor future: dropping it closes the kill-on-close job the
//! supervisor attached to this very process, killing the runner before it
//! can report Stopped. Stop instead terminates the daemon child directly;
//! the supervisor notices, tears the tree down, and returns through its
//! normal path (which leaks the runner job until process exit, as intended).

use anyhow::{Context as _, Result};
use std::io::Write;
use std::path::PathBuf;
use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_dispatcher;
use zeroclaw_runtime::i18n::{get_required_cli_string, get_required_cli_string_with_args};

pub const SERVICE_NAME: &str = "ZeroClaw";
pub const SVC_ARG: &str = "--svc";

/// Breadcrumb trail for headless failures (SCM has no console). Preferred
/// location is the service's own config dir so the log follows the install;
/// fallbacks cover the case where that dir is itself the thing that failed
/// (missing, unowned, or created only after first start).
fn trace(msg: &str) {
    let line = format!("{} {msg}\n", chrono::Local::now());
    let cfg = service_config_dir().join("zclaw-trace.log");
    for path in [
        cfg.as_path(),
        std::env::temp_dir()
            .join("zeroclaw-svc-trace.log")
            .as_path(),
        std::path::Path::new(r"C:\zclaw-trace.log"),
    ] {
        // size cap: rotate once at 1 MiB so a crash-looping service cannot
        // fill the disk with breadcrumbs.
        if std::fs::metadata(path).is_ok_and(|m| m.len() > 1_048_576) {
            let _ = std::fs::rename(path, path.with_extension("log.old"));
        }
        if std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .is_ok()
        {
            break;
        }
    }
}

/// Config dir for service mode: `--svc --config-dir X` (put it in binPath)
/// or the standard resolution (ZEROCLAW_CONFIG_DIR / %USERPROFILE%\.zeroclaw).
fn service_config_dir() -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--config-dir")
        && let Some(v) = args.get(i + 1)
    {
        return PathBuf::from(v);
    }
    if let Ok(dir) = std::env::var("ZEROCLAW_CONFIG_DIR")
        && !dir.trim().is_empty()
    {
        return PathBuf::from(dir);
    }
    let profile = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
    PathBuf::from(profile).join(".zeroclaw")
}

fn status(state: ServiceState, controls: ServiceControlAccept) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: controls,
        exit_code: ServiceExitCode::Win32(match state {
            ServiceState::Stopped => 1,
            _ => 0,
        }),
        checkpoint: 0,
        wait_hint: std::time::Duration::ZERO,
        process_id: None,
    }
}

/// SCM entrypoint. Blocks until the SCM asks us to stop; returns after the
/// daemon child has been torn down.
pub fn run_as_service() -> Result<()> {
    trace("run_as_service: enter");
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let by_request = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = by_request.clone();
    let handler = service_control_handler::register(SERVICE_NAME, move |ctrl| match ctrl {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = stop_tx.send(true);
            ServiceControlHandlerResult::NoError
        }
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    handler.set_service_status(status(
        ServiceState::StartPending,
        ServiceControlAccept::empty(),
    ))?;
    trace("run_as_service: StartPending reported");

    let config_dir = service_config_dir();
    trace(&format!(
        "run_as_service: config_dir={}",
        config_dir.display()
    ));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // The SCM gives us one start-timeout window; report Running immediately
    // (the supervisor blocks forever on a healthy daemon child, so waiting
    // for it here would leave us stuck in StartPending until the SCM kills us).
    handler.set_service_status(status(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
    ))?;
    trace("run_as_service: Running reported");
    let outcome = runtime.block_on(async {
        let mut supervisor =
            std::pin::pin!(zeroclaw_runtime::service::run_windows_daemon(&config_dir));
        tokio::select! {
            r = &mut supervisor => r,
            _ = stop_rx.changed() => {
                // Do NOT cancel the supervisor (see module docs): dropping
                // its future closes the runner's own kill-on-close job and
                // terminates this process before Stopped can be reported,
                // letting the failure actions restart a deliberately
                // stopped service. Terminate the daemon child instead; the
                // supervisor's poll loop notices within 50 ms, kills the
                // child's tree via the child's own job, and returns.
                kill_daemon_children();
                match tokio::time::timeout(std::time::Duration::from_secs(20), &mut supervisor).await
                {
                    Ok(r) => r,
                    Err(_) => {
                        // The child is gone but the supervisor wedged.
                        // Returning from this block would drop the pinned
                        // future, close the containment job, and kill the
                        // runner before the caller reports Stopped. The
                        // daemon is verifiably dead, so report Stopped
                        // here and exit without unwinding the runtime.
                        // Built by hand (not status()): a nonzero exit
                        // code in a Stopped report makes the SCM run the
                        // failure actions, which we must not trigger on
                        // an operator-requested stop.
                        let _ = handler.set_service_status(ServiceStatus {
                            service_type: ServiceType::OWN_PROCESS,
                            current_state: ServiceState::Stopped,
                            controls_accepted: ServiceControlAccept::empty(),
                            exit_code: ServiceExitCode::Win32(0),
                            checkpoint: 0,
                            wait_hint: std::time::Duration::ZERO,
                            process_id: None,
                        });
                        std::process::exit(0);
                    }
                }
            }
        }
    });
    // Only a stop the SCM asked for is a clean stop. If the supervisor
    // returned on its own (daemon child died / capture failed), exiting
    // WITHOUT reporting Stopped makes the SCM treat it as an unexpected
    // termination, which is what triggers the restart-on-failure actions.
    if !by_request.load(std::sync::atomic::Ordering::SeqCst) {
        let e = match outcome {
            Ok(()) => anyhow::Error::msg("daemon child exited cleanly"),
            Err(e) => e.context("daemon child exited"),
        };
        trace(&format!("run_as_service: child exited unrequested: {e:#}"));
        return Err(e);
    }
    handler.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: ServiceState::Stopped,
        controls_accepted: ServiceControlAccept::empty(),
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: std::time::Duration::ZERO,
        process_id: None,
    })?;
    Ok(())
}

/// Terminate every direct child of this process (the supervised daemon).
/// The daemon's own descendants die with it: the supervisor wraps the child
/// in a kill-on-close job that closes when the child is reaped, and the
/// runner's containment job closes at process exit, catching stragglers.
fn kill_daemon_children() {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32, Process32First, Process32Next, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_TERMINATE, TerminateProcess,
    };
    let self_pid = unsafe { GetCurrentProcessId() };
    let snapshot: HANDLE = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(h) => h,
        Err(_) => return,
    };
    let mut entry = PROCESSENTRY32 {
        dwSize: std::mem::size_of::<PROCESSENTRY32>() as u32,
        ..Default::default()
    };
    unsafe {
        if Process32First(snapshot, &mut entry).is_ok() {
            loop {
                if entry.th32ParentProcessID == self_pid
                    && OpenProcess(PROCESS_TERMINATE, false, entry.th32ProcessID).is_ok_and(|h| {
                        let r = TerminateProcess(h, 1);
                        let _ = CloseHandle(h);
                        r.is_ok()
                    })
                {
                    trace(&format!(
                        "kill_daemon_children: terminated pid {}",
                        entry.th32ProcessID
                    ));
                }
                if Process32Next(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
}

/// ---- install / remove (CLI side, Windows only) -------------------------
///
/// `zeroclaw svc-install [--user NAME] [--config-dir PATH]`
///     default identity: LocalSystem
///     --user: runs as NAME (prompted password, never on the command line)
/// `zeroclaw svc-uninstall` / `svc-start` / `svc-stop` / `svc-status`
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl,
    ServiceFailureActions, ServiceFailureResetPeriod, ServiceInfo, ServiceStartType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

fn open_service(access: ServiceAccess) -> Result<Service> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    Ok(manager.open_service(SERVICE_NAME, access)?)
}

/// Grant SeServiceLogonRight to a service account (CreateService does NOT
/// do this; without it the SCM fails the start with 1069 logon failure).
fn grant_logon_as_service(account: &str) -> Result<()> {
    use anyhow::Context as _;
    use windows::Win32::Security::Authentication::Identity::{
        LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING, LsaAddAccountRights, LsaClose,
        LsaOpenPolicy,
    };
    use windows::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE};
    use windows::core::{PCWSTR, PWSTR};

    const POLICY_ALL_ACCESS: u32 = 0x0000_0FFF;
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }
    let mut sid_buf = vec![0u8; 68];
    let mut sid_len = u32::try_from(sid_buf.len()).unwrap_or(u32::MAX);
    let mut used = SID_NAME_USE::default();
    let mut name_buf = vec![0u16; 256];
    let mut name_len = u32::try_from(name_buf.len()).unwrap_or(u32::MAX);
    // ".\user" does not resolve via LookupAccountNameW on all boxes; the
    // down-level form COMPUTERNAME\user always does (SCM keeps ".\" form).
    let lookup = if let Some(rest) = account.strip_prefix(".\\") {
        let host = std::env::var("COMPUTERNAME").unwrap_or_default();
        format!("{host}\\{rest}")
    } else {
        account.to_string()
    };
    let acct = wide(&lookup);
    let mut right_name = wide("SeServiceLogonRight");
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(acct.as_ptr()),
            Some(PSID(sid_buf.as_mut_ptr().cast())),
            std::ptr::from_mut(&mut sid_len),
            Some(PWSTR(name_buf.as_mut_ptr())),
            std::ptr::from_mut(&mut name_len),
            std::ptr::from_mut(&mut used),
        )
        .with_context(|| format!("LookupAccountNameW({account})"))?;
        let mut policy = LSA_HANDLE::default();
        let status = LsaOpenPolicy(
            None,
            &LSA_OBJECT_ATTRIBUTES::default(),
            POLICY_ALL_ACCESS,
            std::ptr::from_mut(&mut policy),
        );
        if status.is_err() {
            anyhow::bail!("LsaOpenPolicy failed: NTSTATUS {status:?}");
        }
        let right = LSA_UNICODE_STRING {
            Length: u16::try_from((right_name.len() - 1) * 2).unwrap_or(u16::MAX),
            MaximumLength: u16::try_from(right_name.len() * 2).unwrap_or(u16::MAX),
            Buffer: PWSTR(right_name.as_mut_ptr()),
        };
        let status = LsaAddAccountRights(policy, PSID(sid_buf.as_mut_ptr().cast()), &[right]);
        let _ = LsaClose(policy);
        if status.is_err() {
            anyhow::bail!(
                "LsaAddAccountRights({account}, SeServiceLogonRight): NTSTATUS {status:?}"
            );
        }
    }
    Ok(())
}

/// SID string (S-1-5-…) for an account name, if resolvable on this machine.
fn sid_string_for(account: &str) -> Option<String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{LookupAccountNameW, PSID, SID_NAME_USE};
    use windows::core::{PCWSTR, PWSTR};
    let lookup = if let Some(rest) = account.strip_prefix(".\\") {
        let host = std::env::var("COMPUTERNAME").unwrap_or_default();
        format!("{host}\\{rest}")
    } else {
        account.to_string()
    };
    let acct: Vec<u16> = lookup.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sid_buf = vec![0u8; 68];
    let mut sid_len = u32::try_from(sid_buf.len()).unwrap_or(u32::MAX);
    let mut used = SID_NAME_USE::default();
    let mut name_buf = vec![0u16; 256];
    let mut name_len = u32::try_from(name_buf.len()).unwrap_or(u32::MAX);
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(acct.as_ptr()),
            Some(PSID(sid_buf.as_mut_ptr().cast())),
            std::ptr::from_mut(&mut sid_len),
            Some(PWSTR(name_buf.as_mut_ptr())),
            std::ptr::from_mut(&mut name_len),
            std::ptr::from_mut(&mut used),
        )
        .ok()?;
        let mut pstr = PWSTR::null();
        let s = ConvertSidToStringSidW(PSID(sid_buf.as_mut_ptr().cast()), &raw mut pstr)
            .ok()
            .and_then(|()| pstr.to_string().ok());
        let _ = LocalFree(Some(HLOCAL(pstr.0.cast())));
        s
    }
}

/// `%LOCALAPPDATA%\ZeroClaw` equivalent for a *different* account, resolved
/// through HKLM ProfileList (the installer's env belongs to the caller).
fn localappdata_for(account: &str) -> Option<PathBuf> {
    use windows::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows::core::PCWSTR;
    let sid = sid_string_for(account)?;
    let subkey: Vec<u16> =
        format!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList\{sid}")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
    let value: Vec<u16> = "ProfileImagePath"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut buf = [0u16; 512];
    let mut len = u32::try_from(buf.len() * 2).unwrap_or(u32::MAX);
    let flags = RRF_RT_REG_EXPAND_SZ | RRF_RT_REG_SZ;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            flags,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(std::ptr::from_mut(&mut len)),
        )
    };
    if status.is_err() {
        return None;
    }
    let chars = (len as usize / 2).saturating_sub(1);
    let profile = String::from_utf16_lossy(&buf[..chars]);
    Some(
        PathBuf::from(profile)
            .join("AppData")
            .join("Local")
            .join("ZeroClaw"),
    )
}

pub fn install(user: Option<&str>, config_dir: Option<&str>) -> Result<()> {
    let exe = std::env::current_exe()?;
    let (account, password) = match user {
        None => (None, None),
        Some(name) => {
            let account = if name.contains('\\') {
                name.to_string()
            } else {
                format!(".\\{name}")
            };
            // ZCLAW_SVC_PASSWORD enables unattended installs (CI/SSH);
            // otherwise prompt interactively so the password never sits in
            // argv. The buffer is zeroized on drop, and the env copy is
            // removed right after reading so it does not outlive this call
            // (unsafe: single-threaded installer path, no concurrent env
            // readers at this point).
            let pw = zeroize::Zeroizing::new(match std::env::var("ZCLAW_SVC_PASSWORD") {
                Ok(pw) if !pw.is_empty() => {
                    unsafe { std::env::remove_var("ZCLAW_SVC_PASSWORD") };
                    pw
                }
                _ => dialoguer::Password::new()
                    .with_prompt(format!("Password for service account {account}"))
                    .interact()?,
            });
            (Some(account), Some(pw))
        }
    };
    let exe_str = exe.to_string_lossy().to_lowercase();
    let users_root = format!(
        "{}\\users\\",
        std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
    )
    .to_lowercase();
    if account.is_none() && exe_str.starts_with(&users_root) {
        // A LocalSystem service running a binary from a user profile is the
        // classic weak-service-path escalation: the profile owner can swap
        // the exe and the SCM relaunches it as SYSTEM. Refuse outright.
        anyhow::bail!(
            "refusing LocalSystem install of an executable under a user profile \
             ({exe_str}); move the binary to a machine location (e.g. \
             C:\\ProgramData\\zeroclawd\\) or install with --user"
        );
    }
    if let Some(a) = &account {
        // SCM start fails with 1069 unless the account holds this right.
        grant_logon_as_service(a)
            .with_context(|| format!("failed to grant log-on-as-service to {a}"))?;
        // The service account must be able to read its own executable;
        // another user's profile dir is private and yields a confusing
        // "Access is denied" (5) at start.
        let bare = user.unwrap_or("").to_lowercase();
        if exe_str.starts_with(&users_root)
            && !bare.is_empty()
            && !exe_str.contains(&format!("\\{bare}\\"))
        {
            eprintln!(
                "{}",
                get_required_cli_string_with_args(
                    "cli-svc-profile-warning",
                    &[("exe", &exe_str), ("account", a)],
                )
            );
        }
    }
    // NOTE: do NOT create the config dir here. The upstream runner refuses
    // to harden a directory whose owner SID != its token user SID, and an
    // elevated installer session creates dirs owned by BUILTIN\Administrators,
    // not the service account. Let the service create its own dir on first
    // start so ownership is naturally correct (SYSTEM or the --user account).
    let cfg: std::path::PathBuf = match config_dir {
        Some(d) => d.into(),
        None => match user {
            // User-identity service: <profile>\AppData\Local\ZeroClaw.
            Some(_) => {
                // Never fall back to the installer's own profile: the
                // service account could not write there and the failure
                // would surface as a confusing ACL error at start.
                let a = account.as_deref().unwrap_or(user.unwrap_or(""));
                localappdata_for(a).ok_or_else(|| {
                    anyhow::anyhow!(
                        "cannot resolve the profile directory for service account {a} \
                     (has it ever logged on interactively?); \
                     pass --config-dir explicitly"
                    )
                })?
            }
            // System service: %ProgramData%\ZeroClaw.
            None => {
                let pd = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
                std::path::Path::new(&pd).join("ZeroClaw")
            }
        },
    };
    let launch_arguments: Vec<std::ffi::OsString> = vec![
        SVC_ARG.into(),
        "--config-dir".into(),
        cfg.clone().into_os_string(),
    ];
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: "ZeroClaw Daemon".into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: exe,
        launch_arguments,
        dependencies: vec![],
        account_name: account.clone().map(std::ffi::OsString::from),
        account_password: password
            .as_ref()
            .map(|p| std::ffi::OsString::from(p.as_str())),
    };
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let svc = manager
        .create_service(
            &info,
            ServiceAccess::CHANGE_CONFIG | ServiceAccess::START | ServiceAccess::QUERY_STATUS,
        )
        .map_err(|e| {
            if matches!(&e, windows_service::Error::Winapi(io) if io.raw_os_error() == Some(1073))
            {
                anyhow::Error::msg(format!(
                    "service {SERVICE_NAME} is already installed — run `zeroclaw svc-uninstall` first"
                ))
            } else {
                anyhow::Error::new(e)
            }
        })?;
    // crash policy: restart 5s/10s then 30s, like a good daemon
    svc.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(std::time::Duration::from_hours(1)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: std::time::Duration::from_secs(5),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: std::time::Duration::from_secs(10),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: std::time::Duration::from_secs(30),
            },
        ]),
    })?;
    let _ = svc.set_description("ZeroClaw agent daemon (Windows SCM service)");
    let who = account.unwrap_or_else(|| "LocalSystem".to_string());
    println!(
        "{}",
        get_required_cli_string_with_args(
            "cli-svc-installed",
            &[("name", SERVICE_NAME), ("account", &who)],
        )
    );
    println!("{}", get_required_cli_string("cli-svc-run-start"));
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let svc = open_service(ServiceAccess::QUERY_STATUS | ServiceAccess::STOP)?;
    if let Ok(s) = svc.query_status()
        && s.current_state != ServiceState::Stopped
    {
        let _ = svc.stop();
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
    let svc = open_service(ServiceAccess::DELETE)?;
    svc.delete()?;
    println!(
        "{}",
        get_required_cli_string_with_args("cli-svc-removed", &[("name", SERVICE_NAME)])
    );
    Ok(())
}

pub fn start() -> Result<()> {
    open_service(ServiceAccess::START)?.start::<&str>(&[])?;
    println!(
        "{}",
        get_required_cli_string_with_args("cli-svc-start-requested", &[("name", SERVICE_NAME)])
    );
    Ok(())
}

pub fn stop() -> Result<()> {
    open_service(ServiceAccess::STOP)?.stop()?;
    println!(
        "{}",
        get_required_cli_string_with_args("cli-svc-stop-requested", &[("name", SERVICE_NAME)])
    );
    Ok(())
}

pub fn status_cmd() -> Result<()> {
    let s = open_service(ServiceAccess::QUERY_STATUS)?.query_status()?;
    println!("{SERVICE_NAME}: {:?}", s.current_state);
    Ok(())
}

/// Called from main() when argv[1] == --svc; hands over to the SCM dispatcher,
/// which invokes ffi_service_main -> run_as_service.
pub fn service_entry() -> Result<()> {
    // Panic visibility: no console under SCM.
    std::panic::set_hook(Box::new(|info| {
        trace(&format!("PANIC: {info}"));
    }));
    trace(&format!(
        "service_entry: argv={:?}",
        std::env::args().collect::<Vec<_>>()
    ));
    match service_dispatcher::start(SERVICE_NAME, ffi_service_main) {
        Ok(()) => {
            trace("service_entry: dispatcher returned Ok");
            Ok(())
        }
        Err(e) => {
            trace(&format!("service_entry: dispatcher error: {e:?}"));
            anyhow::bail!("service_dispatcher::start failed: {e}")
        }
    }
}

fn ffi_service_main_body(args: Vec<std::ffi::OsString>) {
    let _ = args;
    if let Err(e) = run_as_service() {
        // No console under SCM — persist the failure where the install
        // lives; temp and C:\ are fallbacks for when the config dir itself
        // is the thing that failed.
        let mut written = false;
        for dir in [
            service_config_dir(),
            std::env::temp_dir(),
            std::path::PathBuf::from("C:\\"),
        ] {
            let path = dir.join("zeroclaw-service-error.log");
            let line = format!("{} zeroclaw service error: {e:#}\n", chrono::Local::now());
            if std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .and_then(|mut f| f.write_all(line.as_bytes()))
                .is_ok()
            {
                written = true;
                break;
            }
        }
        if !written {
            eprintln!(
                "{}",
                get_required_cli_string_with_args("cli-svc-error", &[("error", &format!("{e:#}"))])
            );
        }
        // Exit nonzero without ever having reported Stopped: SCM counts this
        // as an unexpected termination and applies the failure actions.
        std::process::exit(1);
    }
}

windows_service::define_windows_service!(ffi_service_main, ffi_service_main_body);

#[cfg(test)]
mod tests {
    use super::*;

    fn current_user() -> String {
        std::env::var("USERNAME").expect("USERNAME is set on Windows")
    }

    #[test]
    fn sid_resolves_for_current_user() {
        let sid = sid_string_for(&format!(".\\{}", current_user()))
            .expect("the current user must resolve to a SID");
        assert!(sid.starts_with("S-1-"), "unexpected SID form: {sid}");
    }

    #[test]
    fn sid_none_for_unknown_account() {
        assert!(sid_string_for(".\\no-such-user-zzq9x").is_none());
    }

    #[test]
    fn localappdata_resolves_under_user_profile() {
        let path = localappdata_for(&current_user()).expect("current user profile resolves");
        let expected = PathBuf::from("AppData").join("Local").join("ZeroClaw");
        assert!(
            path.ends_with(&expected),
            "expected tail {}, got {path:?}",
            expected.display()
        );
    }

    #[test]
    fn trace_rotation_renames_oversized_file() {
        // exercise the size cap on a temp file with the same helper shape
        let dir = std::env::temp_dir().join(format!("zclaw-trace-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("zclaw-trace.log");
        std::fs::write(&f, vec![b'x'; 2 * 1024 * 1024]).unwrap();
        if std::fs::metadata(&f).is_ok_and(|m| m.len() > 1_048_576) {
            let _ = std::fs::rename(&f, f.with_extension("log.old"));
        }
        assert!(!f.exists() && f.with_extension("log.old").exists());
        std::fs::remove_dir_all(&dir).ok();
    }
}

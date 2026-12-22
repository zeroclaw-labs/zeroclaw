use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    sync::Mutex,
    task::JoinSet,
    time::{sleep, timeout},
};
use zeroclaw_config::{
    schema::{ScopedCredentialSource, ScopedHttpAuth, ScopedHttpCredential},
    secrets::SecretStore,
};

const SSH: &str = "/usr/bin/ssh";
const FOREGROUND: [&str; 2] = ["-o", "ForkAfterAuthentication=no"];
const FRAME_LIMIT: u64 = 16_384;
const CLIENT_LIMIT: usize = 64;

const STDERR_LIMIT: usize = 8192;

const SAFE_PUBLIC_ERROR_KEYS: &[&str] = &[
    "tool-native-ssh-connection",
    "tool-native-ssh-arguments",
    "tool-native-ssh-credential",
    "tool-native-ssh-authentication",
    "tool-native-ssh-host-key",
    "tool-native-ssh-latched",
    "tool-native-ssh-exit-255",
    "tool-native-ssh-capacity",
    "tool-native-ssh-cleanup",
];

fn public_failure_message(display: &str) -> String {
    SAFE_PUBLIC_ERROR_KEYS
        .iter()
        .map(|key| message(key))
        .find(|text| text == display)
        .unwrap_or_else(|| message("tool-native-ssh-denied"))
}

#[derive(Default)]
struct DiagnosticTail(Vec<u8>);
impl DiagnosticTail {
    fn push(&mut self, bytes: &[u8]) {
        let keep = bytes.len().min(STDERR_LIMIT);
        let retained = STDERR_LIMIT.saturating_sub(keep);
        if self.0.len() > retained {
            self.0.drain(..self.0.len() - retained);
        }
        self.0.extend_from_slice(&bytes[bytes.len() - keep..]);
    }
    // Only fixed categories leave this buffer. Raw OpenSSH text can contain
    // operator secrets and command fragments and is never logged or returned.
    fn failure_key(&self) -> &'static str {
        let text = zeroize::Zeroizing::new(String::from_utf8_lossy(&self.0).to_lowercase());
        if text.contains("host key verification failed")
            || text.contains("remote host identification has changed")
        {
            "tool-native-ssh-host-key"
        } else if text.contains("permission denied") || text.contains("authentication failed") {
            "tool-native-ssh-authentication"
        } else {
            "tool-native-ssh-connection"
        }
    }
}
impl Drop for DiagnosticTail {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.0.zeroize();
    }
}

/// OpenSSH's own log is separate from the remote command's inherited stderr.
/// The pipe is continuously drained into the same bounded, wiped tail as the
/// master. OpenSSH closes extra inherited descriptors, so it opens the write
/// end through this live parent's procfs entry instead.
struct ClientDiagnostics {
    writer: std::os::fd::OwnedFd,
    reader: tokio::net::unix::pipe::Receiver,
}

impl ClientDiagnostics {
    fn new() -> Result<Self> {
        let (writer, reader) = tokio::net::unix::pipe::pipe()?;
        Ok(Self {
            writer: writer.into_blocking_fd()?,
            reader,
        })
    }

    fn path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            self.writer.as_raw_fd()
        )
        .into()
    }

    async fn wait(self, mut child: Child) -> Result<i32> {
        let Self { writer, mut reader } = self;
        let wait = async move {
            let status = child.wait().await;
            drop(writer);
            status
        };
        let drain = async move {
            let mut tail = DiagnosticTail::default();
            let mut buffer = zeroize::Zeroizing::new([0u8; 2048]);
            loop {
                let count = reader.read(&mut buffer[..]).await?;
                if count == 0 {
                    return Ok::<_, std::io::Error>(tail);
                }
                tail.push(&buffer[..count]);
            }
        };
        let (status, diagnostics) = tokio::join!(wait, drain);
        let status = status.context(message("tool-native-ssh-connection"))?;
        let diagnostics = diagnostics.context(message("tool-native-ssh-connection"))?;
        let code = status.code().unwrap_or(255);
        let failure_key = diagnostics.failure_key();
        let failure_key = if failure_key == "tool-native-ssh-connection" {
            "tool-native-ssh-exit-255"
        } else {
            failure_key
        };
        ensure!(code != 255, "{}", message(failure_key));
        Ok(code)
    }
}

fn multiplexed_client(
    options: &[String],
    host: &str,
    command: &[String],
    path: &Path,
    diagnostic_path: &Path,
) -> Result<Command> {
    let mut client = Command::new(SSH);
    client
        .env("PATH", openssh_path()?)
        .arg("-E")
        .arg(diagnostic_path)
        .arg("-S")
        .arg(path)
        .args(FOREGROUND)
        .args([
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPersist=no",
            "-o",
            "ProxyCommand=/usr/bin/false",
            "-o",
            "BatchMode=yes",
            "-o",
            "ForwardAgent=no",
        ])
        .args(options)
        .args(["--", host])
        .args(command)
        .kill_on_drop(true);
    Ok(client)
}

fn validate_state_root(path: &Path) -> Result<()> {
    let info = path.symlink_metadata()?;
    ensure!(
        info.is_dir() && info.uid() == unsafe { libc::geteuid() } && info.mode() & 0o077 == 0,
        "insecure directory"
    );
    Ok(())
}
fn validate_socket_paths(dir: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    // sockaddr_un.sun_path includes the terminating NUL on Linux.
    for name in ["broker", "012345678901234567890123"] {
        ensure!(
            dir.join(name).as_os_str().as_bytes().len() < 108,
            "SSH socket path is too long"
        );
    }
    Ok(())
}

fn openssh_path() -> Result<std::ffi::OsString> {
    let helper = std::env::current_exe()?.canonicalize()?;
    let path = std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
    Ok(std::env::join_paths(std::env::split_paths(&path).filter(
        |directory| directory.join("ssh").canonicalize().ok().as_ref() != Some(&helper),
    ))?)
}

fn message(key: &str) -> String {
    crate::i18n::get_required_tool_string(key)
}

#[derive(Serialize, Deserialize)]
struct Request {
    argv: Vec<String>,
    credential: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Reply {
    path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

fn parse(args: &[String]) -> Result<(&[String], &str, &[String])> {
    let invalid = || anyhow::Error::msg(message("tool-native-ssh-arguments"));
    let mut i = 0;
    while let Some(flag) = args.get(i).filter(|arg| arg.starts_with('-')) {
        if flag == "--" {
            break;
        }
        let value = args.get(i + 1).ok_or_else(invalid)?;
        let allowed = match flag.as_str() {
            "-p" => value.parse::<u16>().is_ok_and(|port| port != 0),
            "-l" => {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            }
            "-o" => value.split_once('=').is_some_and(|(key, value)| {
                !value.is_empty()
                    && !value.chars().any(char::is_control)
                    && matches!(
                        key.to_ascii_lowercase().as_str(),
                        "batchmode" | "connecttimeout" | "loglevel"
                    )
            }),
            _ => false,
        };
        if !allowed {
            return Err(invalid());
        }
        i += 2;
    }
    let options = &args[..i];
    let rest = if args.get(i).is_some_and(|arg| arg == "--") {
        &args[i + 1..]
    } else {
        &args[i..]
    };
    let (host, commands) = rest.split_first().ok_or_else(invalid)?;
    ensure!(
        !commands.is_empty()
            && !host.is_empty()
            && !host.starts_with('-')
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.:@[]-".contains(&b)),
        "{}",
        invalid()
    );
    Ok((options, host, commands))
}

fn directory() -> PathBuf {
    if let Some(root) = std::env::var_os("ZEROCLAW_SSH_STATE_DIR") {
        return root.into();
    }
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    base.join(format!("zeroclaw-ssh-{}", unsafe { libc::geteuid() }))
}

fn valid_task(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn child() -> Command {
    let mut command = Command::new("/usr/bin/setpriv");
    command
        .args(["--pdeathsig", "TERM"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn output(command: &mut Command, limit: u64) -> Result<Vec<u8>> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let out = child.stdout.take().context("missing stdout")?;
    let mut result = Vec::new();
    out.take(limit + 1).read_to_end(&mut result).await?;
    ensure!(
        result.len() as u64 <= limit && child.wait().await?.success(),
        "command failed"
    );
    Ok(result)
}

fn record(alias: &str, effective: &str) -> Result<(String, ScopedCredentialSource, String)> {
    let root = PathBuf::from(
        std::env::var_os("ZEROCLAW_SSH_CREDENTIAL_DIR").context("missing catalog directory")?,
    );
    record_at(&root, alias, effective)
}

fn record_at(
    root: &Path,
    alias: &str,
    effective: &str,
) -> Result<(String, ScopedCredentialSource, String)> {
    ensure!(ScopedHttpCredential::valid_name(alias), "invalid alias");
    let config = crate::config_file::parse_for_credentials(&std::fs::read_to_string(
        root.join("config.toml"),
    )?)?;
    let stored = config
        .http_request
        .scoped_credentials
        .get(alias)
        .filter(|value| config.secrets.encrypt && value.starts_with("enc2:"))
        .context("missing encrypted credential")?;
    let decoded = SecretStore::new(root, true).decrypt(stored)?;
    let record: ScopedHttpCredential = serde_json::from_str(&decoded)?;
    let ScopedHttpAuth::SshKey {
        private_key,
        destinations,
    } = record.auth
    else {
        anyhow::bail!("wrong credential kind");
    };
    let get = |key| ssh_setting(effective, key);
    let port = get("port").and_then(|port| port.parse::<u16>().ok());
    ensure!(
        destinations.iter().any(|entry| get("hostname")
            .is_some_and(|host| entry.host.eq_ignore_ascii_case(host))
            && port == Some(entry.port)
            && get("user") == Some(entry.username.as_str())),
        "destination denied"
    );
    Ok((
        format!("{:x}", Sha256::digest(stored)),
        record.source,
        private_key,
    ))
}

fn ssh_setting<'a>(effective: &'a str, key: &str) -> Option<&'a str> {
    effective
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn signer_loader_args(effective: &str, home: Option<&Path>) -> Result<Vec<std::ffi::OsString>> {
    let host = ssh_setting(effective, "hostname").context("missing effective hostname")?;
    let username = ssh_setting(effective, "user").context("missing effective user")?;
    let port = ssh_setting(effective, "port")
        .context("missing effective port")?
        .parse::<u16>()?;
    let valid = |value: &str, punctuation: &[u8]| {
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b))
    };
    ensure!(
        valid(host, b".-:") && valid(username, b"_-") && port != 0,
        "invalid effective destination"
    );
    let lookup = match ssh_setting(effective, "hostkeyalias").filter(|alias| *alias != "none") {
        Some(alias) => {
            ensure!(valid(alias, b".-:"), "invalid host key alias");
            alias.to_owned()
        }
        None if port != 22 => format!("[{host}]:{port}"),
        None => host.to_owned(),
    };
    let mut args = Vec::<std::ffi::OsString>::new();
    for setting in ["userknownhostsfile", "globalknownhostsfile"] {
        for file in ssh_setting(effective, setting)
            .into_iter()
            .flat_map(str::split_whitespace)
        {
            if file == "none" {
                continue;
            }
            let home_relative = file.strip_prefix("~/").or_else(|| file.strip_prefix("%d/"));
            ensure!(
                !home_relative
                    .unwrap_or(file)
                    .contains(['%', '$', '"', '\'', '\\']),
                "unsupported known-hosts path"
            );
            let path = if let Some(relative) = home_relative {
                home.context("missing home for known-hosts path")?
                    .join(relative)
            } else {
                PathBuf::from(file)
            };
            ensure!(path.is_absolute(), "known-hosts path must be absolute");
            args.push("-H".into());
            args.push(path.into_os_string());
        }
    }
    ensure!(!args.is_empty(), "no configured known-hosts files");
    args.extend([
        "-t".into(),
        "20".into(),
        "-h".into(),
        format!("{username}@{lookup}").into(),
        "-".into(),
    ]);
    Ok(args)
}

// A separate process owns the SSH process group. Its stdin is a lease held
// only by the broker; broker SIGKILL closes it even though Rust Drop cannot run.
// The supervisor deliberately survives that death long enough to kill the group.
async fn supervise_master(
    program: std::ffi::OsString,
    args: Vec<std::ffi::OsString>,
) -> Result<i32> {
    // SAFETY: these getters have no preconditions; refuse group 1 (broadcast).
    let group = unsafe { libc::getpgrp() };
    let pid = unsafe { libc::getpid() };
    ensure!(
        pid > 1 && group == pid,
        "supervisor requires its own process group"
    );
    let mut terminated = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let (end, mut ended) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        let _ = end.send(());
    });
    tokio::select! {
        _ = &mut ended => {},
        _ = terminated.recv() => {},
        _ = child.wait() => {},
    }
    // The registered TERM handler keeps this supervisor alive through grace.
    // Group KILL also terminates the supervisor, even if the SSH leader exited.
    unsafe {
        libc::kill(-group, libc::SIGTERM);
    }
    sleep(Duration::from_millis(150)).await;
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
    anyhow::bail!("supervisor group cleanup failed")
}

fn supervised_master_command(command: &Command) -> Result<Command> {
    let source = command.as_std();
    let mut supervisor = Command::new(std::env::current_exe()?);
    #[cfg(not(test))]
    supervisor
        .arg("--supervise-master")
        .arg(source.get_program())
        .args(source.get_args());
    #[cfg(test)]
    {
        use std::os::unix::ffi::OsStrExt;
        let argv: Vec<Vec<u8>> = std::iter::once(source.get_program())
            .chain(source.get_args())
            .map(|arg| arg.as_bytes().to_vec())
            .collect();
        supervisor
            .args([
                "--exact",
                "task_ssh_broker::tests::supervisor_process_entry",
                "--nocapture",
            ])
            .env(
                "ZEROCLAW_TEST_SSH_SUPERVISOR",
                serde_json::to_string(&argv)?,
            );
    }
    for (key, value) in source.get_envs() {
        match value {
            Some(value) => {
                supervisor.env(key, value);
            }
            None => {
                supervisor.env_remove(key);
            }
        }
    }
    if let Some(directory) = source.get_current_dir() {
        supervisor.current_dir(directory);
    }
    supervisor
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    Ok(supervisor)
}

struct OwnedMaster {
    child: Child,
    input: Option<tokio::process::ChildStdin>,
    group: i32,
    diagnostics: Arc<std::sync::Mutex<DiagnosticTail>>,
    diagnostic_reader: tokio::task::JoinHandle<()>,
}

impl OwnedMaster {
    fn spawn(command: &mut Command) -> Result<Self> {
        let mut child = supervised_master_command(command)?.spawn()?;
        let input = child.stdin.take().context("missing supervisor lease")?;
        let mut stderr = child
            .stderr
            .take()
            .context("missing supervisor diagnostics")?;
        let diagnostics = Arc::new(std::sync::Mutex::new(DiagnosticTail::default()));
        let tail = diagnostics.clone();
        let diagnostic_reader = zeroclaw_spawn::spawn!(async move {
            let mut buffer = zeroize::Zeroizing::new([0u8; 2048]);
            loop {
                match stderr.read(&mut buffer[..]).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if let Ok(mut tail) = tail.lock() {
                            tail.push(&buffer[..count]);
                        }
                    }
                }
            }
        });
        let group = child.id().context("missing SSH supervisor pid")? as i32;
        Ok(Self {
            child,
            input: Some(input),
            group,
            diagnostics,
            diagnostic_reader,
        })
    }

    fn diagnostic_key(&self) -> &'static str {
        self.diagnostics
            .lock()
            .map_or("tool-native-ssh-connection", |tail| tail.failure_key())
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.group = 0;
        }
        Ok(status)
    }

    async fn kill(&mut self) -> std::io::Result<()> {
        drop(self.input.take());
        // Reaping the supervisor releases its PID for reuse.
        if self.try_wait()?.is_some() || self.group == 0 {
            return Ok(());
        }
        unsafe {
            libc::kill(-self.group, libc::SIGTERM);
        }
        sleep(Duration::from_millis(150)).await;
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
        match timeout(Duration::from_secs(3), self.child.wait()).await {
            Ok(result) => {
                self.group = 0;
                result.map(|_| ())
            }
            Err(_) => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "ssh_task_supervisor_exit_timeout",
            )),
        }
    }
}

impl Drop for OwnedMaster {
    fn drop(&mut self) {
        self.diagnostic_reader.abort();
        drop(self.input.take());
        if self.group > 0 && matches!(self.try_wait(), Ok(None)) {
            unsafe {
                libc::kill(-self.group, libc::SIGKILL);
            }
            let _ = self.child.start_kill();
        }
    }
}

fn require_unused_socket(path: &Path) -> Result<()> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => anyhow::bail!("SSH socket path already exists"),
    }
}

async fn signer(
    path: &Path,
    source: ScopedCredentialSource,
    value: String,
    effective: &str,
    recheck: &(dyn Fn() -> Result<()> + Sync),
) -> Result<Child> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let loader_args = signer_loader_args(effective, home.as_deref())?;
    let bytes = match source {
        ScopedCredentialSource::Local => value.into_bytes(),
        ScopedCredentialSource::OpenBao => {
            let (program, args) = source.command(&value).context("invalid reference")?;
            timeout(
                Duration::from_secs(12),
                output(Command::new(program).args(args), FRAME_LIMIT),
            )
            .await??
        }
        _ => anyhow::bail!("unsupported SSH credential source"),
    };
    // Vault resolution may have waited across a catalog revocation.
    recheck()?;
    let key = std::str::from_utf8(&bytes)?.trim_end();
    ensure!(
        bytes.len() as u64 <= FRAME_LIMIT
            && key.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----")
            && key.ends_with("-----END OPENSSH PRIVATE KEY-----"),
        "invalid SSH key"
    );
    require_unused_socket(path)?;
    let mut signer = child()
        .args(["/usr/bin/ssh-agent", "-D", "-a"])
        .arg(path)
        .spawn()?;
    timeout(Duration::from_secs(3), async {
        while !path.exists() {
            ensure!(signer.try_wait()?.is_none(), "signer exited");
            sleep(Duration::from_millis(25)).await;
        }
        Result::<()>::Ok(())
    })
    .await??;
    ensure!(signer.try_wait()?.is_none(), "signer exited");
    let mut loader = child()
        .arg("/usr/bin/ssh-add")
        .args(loader_args)
        .env("SSH_AUTH_SOCK", path)
        .env("SSH_ASKPASS_REQUIRE", "never")
        .stdin(Stdio::piped())
        .spawn()?;
    timeout(Duration::from_secs(5), async {
        let mut stdin = loader.stdin.take().context("missing key pipe")?;
        stdin.write_all(key.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        drop(stdin);
        ensure!(loader.wait().await?.success(), "key rejected");
        Result::<()>::Ok(())
    })
    .await??;
    Ok(signer)
}

#[derive(Default)]
struct Entry {
    master: Option<OwnedMaster>,
    failed: bool,
    leases: usize,
    idle_since: Option<Instant>,
}

type Pool = Arc<Mutex<HashMap<PathBuf, Arc<Mutex<Entry>>>>>;

struct SocketPath(PathBuf);
impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn open(
    path: &Path,
    options: &[String],
    host: &str,
    credential: Option<(ScopedCredentialSource, String)>,
    effective: &str,
    recheck: &(dyn Fn() -> Result<()> + Sync),
) -> Result<OwnedMaster> {
    require_unused_socket(path)?;
    require_unused_socket(&path.with_extension("agent"))?;
    let socket = SocketPath(path.with_extension("agent"));
    let mut agent = if let Some((source, value)) = credential {
        Some(signer(&socket.0, source, value, effective, recheck).await?)
    } else {
        None
    };
    let mut command = child();
    command.env("PATH", openssh_path()?);
    command
        .args([SSH, "-M", "-N", "-S"])
        .arg(path)
        .args(FOREGROUND)
        .args([
            "-o",
            "ControlMaster=yes",
            "-o",
            "ControlPersist=no",
            "-o",
            "BatchMode=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ConnectTimeout=12",
            "-o",
            "ConnectionAttempts=1",
            "-o",
            "ServerAliveInterval=30",
            "-o",
            "ServerAliveCountMax=3",
        ]);
    if agent.is_some() {
        command
            .args(["-o", "StrictHostKeyChecking=yes", "-o"])
            .arg(format!("IdentityAgent={}", socket.0.display()));
        command.args([
            "-o",
            "IdentitiesOnly=no",
            "-o",
            "IdentityFile=none",
            "-o",
            "PreferredAuthentications=publickey",
        ]);
    }
    recheck()?;
    let mut master = OwnedMaster::spawn(command.args(options).args(["--", host]))?;
    timeout(Duration::from_secs(15), async {
        while !path.exists() {
            ensure!(master.try_wait()?.is_none(), master.diagnostic_key());
            sleep(Duration::from_millis(25)).await;
        }
        Result::<()>::Ok(())
    })
    .await??;
    if let Some(agent) = &mut agent {
        agent.kill().await?;
    }
    ensure!(master.try_wait()?.is_none(), master.diagnostic_key());
    Ok(master)
}

async fn read<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    let mut line = Vec::new();
    BufReader::new(stream.take(FRAME_LIMIT + 1))
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(
        line.len() as u64 <= FRAME_LIMIT && line.ends_with(b"\n"),
        "invalid frame"
    );
    Ok(serde_json::from_slice(&line)?)
}

async fn write<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    ensure!(bytes.len() as u64 <= FRAME_LIMIT, "frame too large");
    stream.write_all(&bytes).await?;
    Ok(())
}

fn transport_socket(
    dir: &Path,
    host: &str,
    effective: &str,
    alias: Option<&str>,
    revision: Option<&str>,
) -> Result<PathBuf> {
    let fingerprint = serde_json::to_vec(&(host, effective, alias, revision))?;
    let key = format!("{:x}", Sha256::digest(fingerprint));
    Ok(dir.join(key.chars().take(24).collect::<String>()))
}

async fn lease(
    stream: &mut UnixStream,
    dir: &Path,
    pool: &Pool,
) -> Result<(PathBuf, Arc<Mutex<Entry>>)> {
    let request: Request = timeout(Duration::from_secs(5), read(stream)).await??;
    let (options, host, _) = parse(&request.argv)?;
    let effective = timeout(
        Duration::from_secs(10),
        output(
            Command::new(SSH)
                .env("PATH", openssh_path()?)
                .arg("-G")
                .args(FOREGROUND)
                .args(options)
                .args(["--", host]),
            65_536,
        ),
    )
    .await??;
    let effective = std::str::from_utf8(&effective)?;
    let alias = request
        .credential
        .or_else(|| std::env::var("ZEROCLAW_SSH_DEFAULT_CREDENTIAL").ok());
    let credential = alias
        .as_deref()
        .map(|alias| record(alias, effective))
        .transpose()
        .context("tool-native-ssh-credential")?;
    let recheck = || -> Result<()> {
        if let (Some(alias), Some((revision, _, _))) = (alias.as_deref(), credential.as_ref()) {
            ensure!(
                record(alias, effective)?.0 == *revision,
                "credential changed"
            );
        }
        Ok(())
    };
    let path = transport_socket(
        dir,
        host,
        effective,
        alias.as_deref(),
        credential.as_ref().map(|record| record.0.as_str()),
    )?;
    let entry = lease_entry(
        pool,
        &path,
        open(
            &path,
            options,
            host,
            credential
                .as_ref()
                .map(|(_, source, value)| (*source, value.clone())),
            effective,
            &recheck,
        ),
        &recheck,
    )
    .await?;
    Ok((path, entry))
}

async fn lease_entry(
    pool: &Pool,
    path: &Path,
    connect: impl std::future::Future<Output = Result<OwnedMaster>>,
    recheck: &(impl Fn() -> Result<()> + Sync),
) -> Result<Arc<Mutex<Entry>>> {
    let entry = pool
        .lock()
        .await
        .entry(path.to_path_buf())
        .or_default()
        .clone();
    let mut state = entry.lock().await;
    recheck().context("tool-native-ssh-credential")?;
    ensure!(!state.failed, "tool-native-ssh-latched");
    if state.master.is_none() {
        state.failed = true;
        state.master = Some(connect.await.context("tool-native-ssh-connection")?);
        state.failed = false;
    }
    if let Err(error) = recheck() {
        state.failed = true;
        if let Some(mut master) = state.master.take() {
            let _ = master.kill().await;
        }
        return Err(error.context("tool-native-ssh-credential"));
    }
    ensure!(
        state
            .master
            .as_mut()
            .context("missing master")?
            .try_wait()?
            .is_none(),
        "master exited"
    );
    state.leases += 1;
    drop(state);
    Ok(entry)
}

async fn serve(id: &str) -> Result<()> {
    ensure!(valid_task(id), "invalid task");
    let root = directory();
    let create = |path: &Path| std::fs::DirBuilder::new().mode(0o700).create(path);
    if let Err(e) = create(&root)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    validate_state_root(&root)?;
    let dir = root.join(id);
    validate_socket_paths(&dir)?;
    let idle =
        std::env::var("ZEROCLAW_SSH_IDLE_TIMEOUT_SECS").map_or(Ok(1800), |s| s.parse::<u64>())?;
    ensure!((1..=86_400).contains(&idle), "invalid idle interval");
    create(&dir)?;
    // The directory was created exclusively above and is owned by this task.
    let result = serve_inner(
        &root,
        &dir,
        Duration::from_secs(idle),
        Pool::default(),
        std::io::stdin(),
    )
    .await;
    let removed = std::fs::remove_dir_all(&dir).context(message("tool-native-ssh-cleanup"));
    result.and(removed)
}

async fn finish_cleanup(mut cleanup: JoinSet<Result<()>>) -> Result<()> {
    let mut failures = Vec::new();
    while let Some(result) = cleanup.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => failures.push(error.to_string()),
            Err(error) => failures.push(error.to_string()),
        }
    }
    ensure!(
        failures.is_empty(),
        "SSH cleanup failures: {}",
        failures.join("; ")
    );
    Ok(())
}

async fn retire_idle(pool: &Pool, idle: Duration) -> Result<()> {
    let entries: Vec<_> = pool
        .lock()
        .await
        .iter()
        .map(|(path, entry)| (path.clone(), Arc::clone(entry)))
        .collect();
    let mut cleanup = JoinSet::new();
    for (path, entry) in entries {
        cleanup.spawn(async move {
            if let Ok(mut state) = entry.try_lock()
                && state.leases == 0
                && state.idle_since.is_some_and(|time| time.elapsed() >= idle)
            {
                if let Some(mut master) = state.master.take() {
                    state.failed = !matches!(master.try_wait(), Ok(None));
                    if let Err(error) = master.kill().await {
                        state.failed = true;
                        return Err(error.into());
                    }
                }
                // Hold this entry's lock through termination so an old master
                // cannot unlink a replacement connection's control socket.
                if let Err(error) = std::fs::remove_file(path)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    state.failed = true;
                    return Err(error.into());
                }
                state.idle_since = None;
            }
            Ok(())
        });
    }
    finish_cleanup(cleanup)
        .await
        .context(message("tool-native-ssh-cleanup"))
}

async fn stop_masters(pool: &Pool) -> Result<()> {
    let entries: Vec<_> = pool.lock().await.values().cloned().collect();
    let mut cleanup = JoinSet::new();
    for entry in entries {
        cleanup.spawn(async move {
            if let Some(mut master) = entry.lock().await.master.take() {
                master.kill().await?;
            }
            Ok(())
        });
    }
    finish_cleanup(cleanup)
        .await
        .context(message("tool-native-ssh-cleanup"))
}

async fn serve_inner(
    root: &Path,
    dir: &Path,
    idle: Duration,
    pool: Pool,
    mut input: impl std::io::Read + Send + 'static,
) -> Result<()> {
    let path = dir.join("broker");
    let listener = UnixListener::bind(&path)?;
    let _socket = SocketPath(path);
    println!("{}", serde_json::json!({"ready":true,"state_dir":root}));
    let mut jobs = JoinSet::new();
    let mut ticks = tokio::time::interval(Duration::from_secs(1));
    // Reading stdin on a dedicated thread avoids a blocking Tokio stdin task.
    let (end, mut ended) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut input, &mut std::io::sink());
        let _ = end.send(());
    });
    let result = async {
    loop {
        tokio::select! {
            biased;
            _ = &mut ended => break,
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
            _ = ticks.tick() => {
                retire_idle(&pool, idle).await?;
            },
            incoming = listener.accept() => {
                let (mut stream, _) = incoming?;
                if jobs.len() >= CLIENT_LIMIT {
                    // Keep accepting so excess clients receive an explicit refusal
                    // instead of waiting in the socket backlog until their deadline.
                    let _ = timeout(Duration::from_secs(1), async {
                        // Consume the bounded request before closing, so the
                        // client's write cannot race an unread-socket shutdown.
                        let _: Request = read(&mut stream).await?;
                        write(&mut stream, &Reply {
                            path: None,
                            error: Some("tool-native-ssh-capacity".into()),
                        }).await
                    }).await;
                    continue;
                }
                let (dir, pool) = (dir.to_owned(), pool.clone());
                jobs.spawn(async move {
                    match lease(&mut stream, &dir, &pool).await {
                        Ok((path, entry)) => {
                            if write(&mut stream, &Reply {path:Some(path), error:None}).await.is_ok() {
                                let _ = stream.read_u8().await;
                            }
                            let mut state = entry.lock().await;
                            state.leases -= 1;
                            state.idle_since = Some(Instant::now());
                        }
                        Err(error) => {
                            let key = error.chain()
                                .map(|cause| cause.to_string())
                                .filter(|text| SAFE_PUBLIC_ERROR_KEYS.contains(&text.as_str())).last()
                                .unwrap_or_else(|| "tool-native-ssh-denied".into());
                            let _ = write(&mut stream, &Reply {path:None, error:Some(key)}).await;
                        }
                    }
                });
            }
        }
    }
    Ok(())
    }.await;
    jobs.shutdown().await;
    let stopped = stop_masters(&pool).await;
    result.and(stopped)
}

async fn client(mut args: Vec<String>) -> Result<i32> {
    let id = std::env::var("ZEROCLAW_SSH_TASK")?;
    ensure!(valid_task(&id), "invalid task");
    let credential = if args.first().is_some_and(|arg| arg == "--credential") {
        ensure!(args.len() >= 3, "missing alias");
        args.remove(0);
        Some(args.remove(0))
    } else {
        None
    };
    let (options, host, command) = parse(&args)?;
    let mut stream = UnixStream::connect(directory().join(id).join("broker"))
        .await
        .context(message("tool-native-ssh-connection"))?;
    write(
        &mut stream,
        &Request {
            argv: args.clone(),
            credential,
        },
    )
    .await?;
    let reply: Reply = timeout(Duration::from_secs(48), read(&mut stream)).await??;
    let error_key = reply
        .error
        .as_deref()
        .filter(|key| {
            matches!(
                *key,
                "tool-native-ssh-credential"
                    | "tool-native-ssh-connection"
                    | "tool-native-ssh-capacity"
                    | "tool-native-ssh-latched"
                    | "tool-native-ssh-host-key"
                    | "tool-native-ssh-authentication"
            )
        })
        .unwrap_or("tool-native-ssh-denied");
    let path = reply.path.context(message(error_key))?;
    let diagnostics = ClientDiagnostics::new().context(message("tool-native-ssh-connection"))?;
    let child = multiplexed_client(options, host, command, &path, &diagnostics.path())?
        .spawn()
        .context(message("tool-native-ssh-connection"))?;
    diagnostics.wait(child).await
}

pub fn run(args: Vec<String>) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| {
            runtime.block_on(async {
                if args.first().is_some_and(|arg| arg == "--supervise-master") {
                    ensure!(
                        args.len() > 5
                            && args[1] == "/usr/bin/setpriv"
                            && args[2] == "--pdeathsig"
                            && args[3] == "TERM"
                            && args[4] == SSH
                            && args[5] == "-M",
                        "invalid supervisor command"
                    );
                    return supervise_master(
                        args[1].clone().into(),
                        args[2..].iter().map(Into::into).collect(),
                    )
                    .await;
                }
                if let [flag, id] = args.as_slice()
                    && flag == "--serve"
                {
                    serve(id).await?;
                    return Ok(0);
                }
                client(args).await
            })
        });
    match result {
        Ok(code) => code,
        Err(error) => {
            let display = error.to_string();
            eprintln!("{}", public_failure_message(&display));
            255
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn final_error_boundary_preserves_only_fixed_safe_categories() {
        for key in super::SAFE_PUBLIC_ERROR_KEYS {
            let display = super::message(key);
            assert_eq!(super::public_failure_message(&display), display);
            assert_eq!(
                super::public_failure_message(&format!("{display}: synthetic-private-detail")),
                super::message("tool-native-ssh-denied"),
            );
        }
        assert_eq!(
            super::public_failure_message("synthetic-private-detail"),
            super::message("tool-native-ssh-denied"),
        );
    }

    use super::{
        Entry, Pool, ScopedCredentialSource, SecretStore, SocketPath, parse, record_at,
        retire_idle, serve_inner, valid_task,
    };
    use super::{OwnedMaster, require_unused_socket, signer_loader_args};
    use anyhow::ensure;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::{process::Command, sync::Mutex};

    // These two entries run only in isolated child test processes. They are
    // fixtures for the real abrupt-parent-death regression below.
    #[test]
    fn supervisor_process_entry() {
        let Ok(payload) = std::env::var("ZEROCLAW_TEST_SSH_SUPERVISOR") else {
            return;
        };
        use std::os::unix::ffi::OsStringExt;
        let mut argv: Vec<std::ffi::OsString> = serde_json::from_str::<Vec<Vec<u8>>>(&payload)
            .unwrap()
            .into_iter()
            .map(std::ffi::OsString::from_vec)
            .collect();
        let program = argv.remove(0);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(super::supervise_master(program, argv))
            .unwrap();
    }

    #[test]
    fn broker_process_entry() {
        let Some(pidfile) = std::env::var_os("ZEROCLAW_TEST_BROKER_PROXY") else {
            return;
        };
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let master = OwnedMaster::spawn(
                    Command::new("/bin/sh")
                        .arg("-c")
                        .arg(r#"trap '' TERM; sleep 60 & echo $! > "$1"; wait"#)
                        .arg("proxy-fixture")
                        .arg(&pidfile),
                )
                .unwrap();
                std::fs::write(
                    std::path::Path::new(&pidfile).with_extension("group"),
                    master.group.to_string(),
                )
                .unwrap();
                std::future::pending::<()>().await;
                drop(master);
            });
    }

    #[test]
    fn transport_reuse_requires_same_alias_configuration_and_credential_revision() {
        let dir = std::path::Path::new("/tmp/task");
        let effective = "hostname host\nuser svc\n";
        let path = super::transport_socket(dir, "alias-a", effective, Some("key-a"), Some("rev-a"))
            .unwrap();
        assert_eq!(
            path,
            super::transport_socket(dir, "alias-a", effective, Some("key-a"), Some("rev-a"))
                .unwrap()
        );
        for (host, config, alias, revision) in [
            ("alias-b", effective, Some("key-a"), Some("rev-a")),
            (
                "alias-a",
                "hostname host\nuser other\n",
                Some("key-a"),
                Some("rev-a"),
            ),
            ("alias-a", effective, Some("key-b"), Some("rev-a")),
            ("alias-a", effective, Some("key-a"), Some("rev-b")),
            ("alias-a", effective, None, None),
        ] {
            assert_ne!(
                path,
                super::transport_socket(dir, host, config, alias, revision).unwrap()
            );
        }
    }

    #[tokio::test]
    async fn concurrent_leases_share_one_failed_connection_attempt() {
        use std::{
            cell::Cell,
            future::{Future, poll_fn},
            task::Poll,
        };
        let pool = Pool::default();
        let path = std::path::Path::new("fixture-control-socket");
        let attempts = Cell::new(0);
        let (release, wait_for_release) = tokio::sync::oneshot::channel();
        let recheck = || Ok(());
        let mut first = std::pin::pin!(super::lease_entry(
            &pool,
            path,
            async {
                attempts.set(attempts.get() + 1);
                wait_for_release.await.unwrap();
                anyhow::bail!("fixture connection failed")
            },
            &recheck
        ));
        let mut second = std::pin::pin!(super::lease_entry(
            &pool,
            path,
            async {
                attempts.set(attempts.get() + 1);
                anyhow::bail!("unexpected second connection attempt")
            },
            &recheck
        ));
        poll_fn(|cx| {
            assert!(first.as_mut().poll(cx).is_pending());
            assert_eq!(attempts.get(), 1);
            assert!(second.as_mut().poll(cx).is_pending());
            assert_eq!(attempts.get(), 1);
            Poll::Ready(())
        })
        .await;
        release.send(()).unwrap();
        let (first, second) = tokio::join!(first, second);
        assert_eq!(
            first.err().expect("first attempt must fail").to_string(),
            "tool-native-ssh-connection"
        );
        assert_eq!(
            second
                .err()
                .expect("cached failure must be returned")
                .to_string(),
            "tool-native-ssh-latched"
        );
        assert_eq!(attempts.get(), 1);
        let entry = pool.lock().await.get(path).unwrap().clone();
        let state = entry.lock().await;
        assert!(state.failed);
        assert!(state.master.is_none());
        assert_eq!(state.leases, 0);
    }

    #[tokio::test]
    async fn supervisor_stderr_is_drained_and_only_a_fixed_category_is_exposed() {
        let mut master = OwnedMaster::spawn(
            Command::new("/bin/sh")
                .arg("-c")
                .arg("printf 'SYNTHETIC_SECRET Permission denied\n' >&2; sleep 60"),
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while master.diagnostic_key() != "tool-native-ssh-authentication" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("supervisor must forward stderr into the bounded reader");
        assert!(!master.diagnostic_key().contains("SYNTHETIC_SECRET"));
        master.kill().await.unwrap();
    }

    #[test]
    fn diagnostic_tail_is_bounded_and_never_returns_raw_text() {
        let mut tail = super::DiagnosticTail::default();
        tail.push(&vec![b'x'; 20000]);
        assert_eq!(tail.0.len(), 8192);
        tail.push(b"SYNTHETIC_SECRET Permission denied");
        assert_eq!(tail.0.len(), 8192);
        assert_eq!(tail.failure_key(), "tool-native-ssh-authentication");
        tail.push(&vec![b'y'; 20000]);
        tail.push(b"Host key verification failed");
        assert_eq!(tail.failure_key(), "tool-native-ssh-host-key");
    }

    async fn collect_client_stderr(
        mut command: Command,
        diagnostics: super::ClientDiagnostics,
    ) -> (anyhow::Result<i32>, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        command.stderr(std::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let read = async move {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).await.unwrap();
            bytes
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(diagnostics.wait(child), read)
        })
        .await
        .expect("client logs must drain without blocking")
    }

    #[tokio::test]
    async fn client_log_flood_preserves_only_remote_stderr_and_exit_status() {
        let diagnostics = super::ClientDiagnostics::new().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("head -c 200000 /dev/zero > \"$1\"; printf 'SYNTHETIC_PRIVATE_LOG Permission denied\\n' >> \"$1\"; printf 'REMOTE_STDERR' >&2; exit 42")
            .arg("client-fixture")
            .arg(diagnostics.path())
            .kill_on_drop(true);
        let (status, stderr) = collect_client_stderr(command, diagnostics).await;
        assert_eq!(status.unwrap(), 42);
        assert_eq!(stderr, b"REMOTE_STDERR");
    }

    #[tokio::test]
    async fn client_failure_returns_fixed_authentication_category() {
        let diagnostics = super::ClientDiagnostics::new().unwrap();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("printf 'SYNTHETIC_PRIVATE_LOG Permission denied\\n' > \"$1\"; exit 255")
            .arg("client-fixture")
            .arg(diagnostics.path())
            .kill_on_drop(true);
        let (status, stderr) = collect_client_stderr(command, diagnostics).await;
        assert_eq!(
            status.unwrap_err().to_string(),
            super::message("tool-native-ssh-authentication")
        );
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn remote_exit_255_preserves_stderr_with_neutral_diagnostic() {
        let diagnostics = super::ClientDiagnostics::new().unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg("printf REMOTE_STDERR >&2; exit 255");
        let (status, stderr) = collect_client_stderr(command, diagnostics).await;
        assert_eq!(stderr, b"REMOTE_STDERR");
        assert_eq!(
            status.unwrap_err().to_string(),
            super::message("tool-native-ssh-exit-255")
        );
    }

    #[tokio::test]
    async fn real_client_debug_missing_socket_never_exposes_openssh_diagnostics() {
        let diagnostics = super::ClientDiagnostics::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let options = [
            "-F",
            "/dev/null",
            "-o",
            "LogLevel=DEBUG3",
            "-o",
            "ConnectTimeout=1",
        ]
        .map(String::from);
        let mut command = super::multiplexed_client(
            &options,
            "localhost",
            &["true".into()],
            &dir.path().join("missing-control-socket"),
            &diagnostics.path(),
        )
        .unwrap();
        command.stdout(std::process::Stdio::null());
        let (status, stderr) = collect_client_stderr(command, diagnostics).await;
        assert_eq!(
            status.unwrap_err().to_string(),
            super::message("tool-native-ssh-exit-255")
        );
        assert!(
            stderr.is_empty(),
            "OpenSSH diagnostics bypassed its log pipe"
        );
    }

    #[test]
    fn private_directory_and_socket_length_are_checked_before_bind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(super::validate_state_root(dir.path()).is_ok());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(super::validate_state_root(dir.path()).is_err());
        let link = dir.path().join("symlink");
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(super::validate_state_root(&link).is_err());
        assert!(
            super::validate_socket_paths(std::path::Path::new(
                "/tmp/z/12345678901234567890123456789012"
            ))
            .is_ok()
        );
        assert!(
            super::validate_socket_paths(std::path::Path::new(&format!("/{}", "x".repeat(90))))
                .is_err()
        );
    }

    #[tokio::test]
    async fn abrupt_broker_death_stops_term_ignoring_proxy_group() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("proxy.pid");
        let mut broker = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "task_ssh_broker::tests::broker_process_entry",
                "--nocapture",
            ])
            .env("ZEROCLAW_TEST_BROKER_PROXY", &pidfile)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (proxy, group) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let proxy = std::fs::read_to_string(&pidfile)
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok());
                let group = std::fs::read_to_string(pidfile.with_extension("group"))
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok());
                if let (Some(proxy), Some(group)) = (proxy, group) {
                    break (proxy, group);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("proxy fixture must become ready");
        // SIGKILL: no broker destructor or normal EOF closeout can run.
        broker.kill().await.unwrap();
        broker.wait().await.unwrap();
        let stopped = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let alive = |pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/stat"))
                        .is_ok_and(|s| s.split_whitespace().nth(2) != Some("Z"))
                };
                if !alive(proxy) && !alive(group) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if stopped.is_err() {
            unsafe {
                libc::kill(-group, libc::SIGKILL);
            }
        }
        assert!(
            stopped.is_ok(),
            "proxy and supervisor must stop after broker SIGKILL"
        );
    }

    #[test]
    fn prebound_fake_agent_and_master_sockets_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["agent", "master"] {
            let path = dir.path().join(name);
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            assert!(require_unused_socket(&path).is_err());
            assert!(path.exists());
            drop(listener);
        }
    }

    #[tokio::test]
    async fn revoked_catalog_record_is_refused_before_starting_a_signer() {
        let dir = tempfile::tempdir().unwrap();
        let effective = "hostname build.example\nport 2222\nuser runner\nuserknownhostsfile /tmp/fixture-known-hosts\nglobalknownhostsfile none\n";
        let auth = serde_json::json!({
            "kind": "ssh_key",
            "private_key": "synthetic-key",
            "destinations": [{"host": "build.example", "port": 2222, "username": "runner"}]
        });
        write_catalog(dir.path(), auth.clone(), true, true);
        let reviewed = record_at(dir.path(), "FIXTURE", effective).unwrap().0;
        let path = dir.path().join("agent");
        for replacement in [
            serde_json::json!({"kind": "ssh_key", "private_key": "synthetic-key", "destinations": []}),
            auth,
        ] {
            // The operator changes the saved record after its initial admission.
            write_catalog(dir.path(), replacement, true, true);
            let result = super::signer(
                &path,
                ScopedCredentialSource::Local,
                "synthetic-key".into(),
                effective,
                &|| {
                    let current = record_at(dir.path(), "FIXTURE", effective)?;
                    ensure!(current.0 == reviewed, "credential changed");
                    Ok(())
                },
            )
            .await;
            let error = result.expect_err("revoked or replaced admission must fail");
            assert!(!error.to_string().contains("invalid SSH key"));
            assert!(!path.exists(), "no signer starts for a stale admission");
        }
        std::fs::remove_file(dir.path().join("config.toml")).unwrap();
        let result = super::signer(
            &path,
            ScopedCredentialSource::Local,
            "synthetic-key".into(),
            effective,
            &|| record_at(dir.path(), "FIXTURE", effective).map(|_| ()),
        )
        .await;
        assert!(result.is_err());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn signer_rejects_prebound_socket_before_delivering_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("fixture");
        assert!(
            std::process::Command::new("/usr/bin/ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(&key)
                .status()
                .unwrap()
                .success()
        );
        let path = dir.path().join("fake-agent");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let result = super::signer(
            &path, zeroclaw_config::schema::ScopedCredentialSource::Local,
            std::fs::read_to_string(&key).unwrap(),
            "hostname fixture.example\nport 22\nuser fixture\nuserknownhostsfile /tmp/fixture-known-hosts\nglobalknownhostsfile none\n",
            &|| Ok(())
        ).await;
        assert!(result.is_err());
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert!(path.exists());
    }

    #[tokio::test]
    async fn owned_master_stops_proxy_after_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("proxy.pid");
        let mut master = OwnedMaster::spawn(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(r#"trap '' TERM; sleep 60 & echo $! > "$1"; exit 0"#)
                .arg("fixture")
                .arg(&pidfile),
        )
        .unwrap();
        master.child.wait().await.unwrap();
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        master.kill().await.unwrap();
        for _ in 0..40 {
            let status = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            if status.is_err() || status.unwrap().split_whitespace().nth(2) == Some("Z") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("proxy remained alive after task shutdown");
    }

    #[tokio::test]
    async fn idle_expiry_retires_live_master_and_marks_dead_master_failed() {
        let dir = tempfile::tempdir().unwrap();
        let pooled = Pool::default();
        for (name, alive, leases) in [("idle", true, 0), ("dead", false, 0), ("leased", true, 1)] {
            let socket = dir.path().join(name);
            let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let mut master = if alive {
                OwnedMaster::spawn(Command::new("/usr/bin/sleep").arg("60")).unwrap()
            } else {
                OwnedMaster::spawn(&mut Command::new("/usr/bin/false")).unwrap()
            };
            if !alive {
                assert!(!master.child.wait().await.unwrap().success());
            }
            let entry = Arc::new(Mutex::new(Entry {
                master: Some(master),
                idle_since: Some(Instant::now()),
                leases,
                ..Entry::default()
            }));
            pooled
                .lock()
                .await
                .insert(socket.clone(), Arc::clone(&entry));
            retire_idle(&pooled, Duration::ZERO).await.unwrap();
            let state = entry.lock().await;
            assert_eq!(state.failed, !alive);
            assert_eq!(state.master.is_some(), leases != 0);
            assert_eq!(state.idle_since.is_some(), leases != 0);
            assert_eq!(socket.exists(), leases != 0);
            drop(listener);
        }
    }

    #[tokio::test]
    async fn cleanup_drains_successes_errors_and_panicked_workers() {
        let completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut cleanup = tokio::task::JoinSet::new();
        cleanup.spawn(async { anyhow::bail!("fixture cleanup failure") });
        cleanup.spawn(async { panic!("fixture cleanup worker panic") });
        let done = completed.clone();
        cleanup.spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        });
        let error = super::finish_cleanup(cleanup).await.unwrap_err();
        assert!(completed.load(std::sync::atomic::Ordering::SeqCst));
        let text = error.to_string();
        assert!(text.contains("fixture cleanup failure"));
        assert!(text.contains("fixture cleanup worker panic"));
    }

    #[tokio::test]
    async fn idle_cleanup_error_stops_remaining_masters_and_fails_the_broker() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::default();
        // A directory cannot be unlinked as a socket. This exercises an actual
        // retirement failure without changing production cleanup behavior.
        let invalid_socket = dir.path().join("invalid-socket");
        std::fs::create_dir(&invalid_socket).unwrap();
        pool.lock().await.insert(
            invalid_socket,
            Arc::new(Mutex::new(Entry {
                idle_since: Some(Instant::now()),
                ..Entry::default()
            })),
        );
        let entry = Arc::new(Mutex::new(Entry {
            master: Some(OwnedMaster::spawn(Command::new("/usr/bin/sleep").arg("60")).unwrap()),
            leases: 1,
            ..Entry::default()
        }));
        pool.lock()
            .await
            .insert(dir.path().join("active"), entry.clone());
        let (input, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            serve_inner(dir.path(), dir.path(), Duration::ZERO, pool, input),
        )
        .await
        .expect("retirement failure must still finish cleanup")
        .unwrap_err();
        assert_eq!(error.to_string(), super::message("tool-native-ssh-cleanup"));
        assert!(entry.lock().await.master.is_none());
        assert!(!dir.path().join("broker").exists());
        drop(writer);
    }

    #[tokio::test]
    async fn full_broker_refuses_promptly_and_recovers_after_a_lease_ends() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::default();
        let options = ["-p", "2222"].map(String::from);
        let effective = super::output(
            Command::new(super::SSH)
                .env("PATH", super::openssh_path().unwrap())
                .arg("-G")
                .args(super::FOREGROUND)
                .args(&options)
                .args(["--", "capacity-fixture"]),
            65_536,
        )
        .await
        .unwrap();
        let path = super::transport_socket(
            dir.path(),
            "capacity-fixture",
            std::str::from_utf8(&effective).unwrap(),
            None,
            None,
        )
        .unwrap();
        let entry = Arc::new(Mutex::new(Entry {
            master: Some(OwnedMaster::spawn(Command::new("/usr/bin/sleep").arg("60")).unwrap()),
            ..Entry::default()
        }));
        pool.lock().await.insert(path.clone(), entry.clone());
        let (input, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let socket = dir.path().join("broker");
        let clients = async {
            while !socket.exists() {
                tokio::task::yield_now().await;
            }
            let request = super::Request {
                credential: None,
                argv: ["-p", "2222", "capacity-fixture", "true"]
                    .map(String::from)
                    .to_vec(),
            };
            let mut active = Vec::new();
            for _ in 0..super::CLIENT_LIMIT {
                let mut stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
                super::write(&mut stream, &request).await.unwrap();
                let reply: super::Reply = super::read(&mut stream).await.unwrap();
                assert_eq!(reply.path.as_ref(), Some(&path));
                assert!(reply.error.is_none());
                active.push(stream);
            }
            assert_eq!(entry.lock().await.leases, super::CLIENT_LIMIT);
            // Capacity is task-wide, including a request for a different host.
            let mut extra = tokio::net::UnixStream::connect(&socket).await.unwrap();
            let other = super::Request {
                credential: None,
                argv: ["-p", "2222", "other-host", "true"]
                    .map(String::from)
                    .to_vec(),
            };
            super::write(&mut extra, &other).await.unwrap();
            let reply: super::Reply =
                tokio::time::timeout(Duration::from_secs(2), super::read(&mut extra))
                    .await
                    .expect("capacity must not wait for the 48-second client deadline")
                    .unwrap();
            assert!(reply.path.is_none());
            assert_eq!(reply.error.as_deref(), Some("tool-native-ssh-capacity"));
            assert_eq!(entry.lock().await.leases, super::CLIENT_LIMIT);
            drop(active.pop());
            while entry.lock().await.leases == super::CLIENT_LIMIT {
                tokio::task::yield_now().await;
            }
            let mut replacement = tokio::net::UnixStream::connect(&socket).await.unwrap();
            super::write(&mut replacement, &request).await.unwrap();
            let reply: super::Reply = super::read(&mut replacement).await.unwrap();
            assert_eq!(reply.path.as_ref(), Some(&path));
            assert!(reply.error.is_none());
            assert_eq!(entry.lock().await.leases, super::CLIENT_LIMIT);
            drop(writer);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(
                serve_inner(
                    dir.path(),
                    dir.path(),
                    Duration::from_secs(60),
                    pool.clone(),
                    input
                ),
                clients
            )
        })
        .await
        .expect("broker capacity and EOF cleanup must remain bounded");
        result.unwrap();
        assert!(entry.lock().await.master.is_none());
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn many_connections_close_within_the_task_cleanup_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::default();
        for index in 0..70 {
            let master = OwnedMaster::spawn(Command::new("/usr/bin/sleep").arg("60")).unwrap();
            pool.lock().await.insert(
                dir.path().join(index.to_string()),
                Arc::new(Mutex::new(Entry {
                    master: Some(master),
                    ..Entry::default()
                })),
            );
        }
        let (input, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(writer);
        tokio::time::timeout(
            Duration::from_secs(3),
            serve_inner(dir.path(), dir.path(), Duration::from_secs(60), pool, input),
        )
        .await
        .expect("seventy masters must stop before the task's ten-second deadline")
        .unwrap();
    }

    #[tokio::test]
    async fn input_eof_stops_task_master_and_unlinks_broker_socket() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::default();
        let master = OwnedMaster::spawn(Command::new("/usr/bin/sleep").arg("60")).unwrap();
        let pid = master.child.id().unwrap();
        let entry = Arc::new(Mutex::new(Entry {
            master: Some(master),
            leases: 1,
            ..Entry::default()
        }));
        pool.lock()
            .await
            .insert(dir.path().join("master"), Arc::clone(&entry));
        let (input, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let socket = dir.path().join("broker");
        let close = async {
            while !socket.exists() {
                tokio::task::yield_now().await;
            }
            drop(writer);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                serve_inner(dir.path(), dir.path(), Duration::from_secs(60), pool, input),
                close
            )
        })
        .await
        .expect("broker must finish after EOF");
        result.unwrap();
        assert!(entry.lock().await.master.is_none());
        assert!(!Path::new(&format!("/proc/{pid}")).exists());
        assert!(!socket.exists());
    }

    #[test]
    fn signer_loader_requires_destination_scope_and_known_host_files() {
        let base = "hostname build.example\nport 2222\nuser runner\nuserknownhostsfile ~/.ssh/known_hosts\nglobalknownhostsfile none\n";
        let args = signer_loader_args(base, Some(Path::new("/home/test"))).unwrap();
        assert_eq!(
            args,
            [
                "-H",
                "/home/test/.ssh/known_hosts",
                "-t",
                "20",
                "-h",
                "runner@[build.example]:2222",
                "-"
            ]
        );
        let tokenized = base.replace("~/", "%d/");
        assert_eq!(
            signer_loader_args(&tokenized, Some(Path::new("/home/test"))).unwrap(),
            args
        );
        assert!(signer_loader_args(&tokenized, None).is_err());
        let unsupported = base.replace("~/", "%h/");
        assert!(signer_loader_args(&unsupported, Some(Path::new("/home/test"))).is_err());
        let alias = format!("{base}hostkeyalias build-pin\n");
        let args = signer_loader_args(&alias, Some(Path::new("/home/test"))).unwrap();
        assert_eq!(args[5], "runner@build-pin");
        assert!(signer_loader_args(base, None).is_err());
        assert!(signer_loader_args("hostname build.example\nport 22\nuser runner", None).is_err());
    }

    #[test]
    fn signer_socket_path_is_removed_on_scope_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agent");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let cleanup = SocketPath(path.clone());
        assert!(path.exists());
        drop(cleanup);
        assert!(!path.exists());
        drop(listener);
    }
    use std::path::Path;

    fn write_catalog(root: &Path, auth: serde_json::Value, encrypted: bool, encrypt_enabled: bool) {
        let record = serde_json::json!({ "origin": "", "auth": auth }).to_string();
        let stored = if encrypted {
            SecretStore::new(root, true).encrypt(&record).unwrap()
        } else {
            record
        };
        let config = serde_json::json!({
            "secrets": {"encrypt": encrypt_enabled},
            "http_request": {"scoped_credentials": {"FIXTURE": stored}}
        });
        std::fs::write(root.join("config.toml"), toml::to_string(&config).unwrap()).unwrap();
    }

    #[test]
    fn encrypted_key_is_limited_to_the_effective_host_port_and_user() {
        let dir = tempfile::tempdir().unwrap();
        write_catalog(
            dir.path(),
            serde_json::json!({
                "kind": "ssh_key",
                "private_key": "synthetic-key",
                "destinations": [{"host": "build.example", "port": 2222, "username": "runner"}]
            }),
            true,
            true,
        );
        let allowed = "hostname BUILD.example\nport 2222\nuser runner\n";
        let (revision, _, key) = record_at(dir.path(), "FIXTURE", allowed).unwrap();
        assert_eq!(revision.len(), 64);
        assert_eq!(key, "synthetic-key");
        let path = dir.path().join("config.toml");
        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            format!("{contents}\n[web_search]\nmax_results = \"bad\"\n"),
        )
        .unwrap();
        assert_eq!(record_at(dir.path(), "FIXTURE", allowed).unwrap().2, key);
        std::fs::write(&path, format!("{contents}\n[proxy]\nenabled = \"bad\"\n")).unwrap();
        assert!(record_at(dir.path(), "FIXTURE", allowed).is_err());
        std::fs::write(&path, &contents).unwrap();
        assert!(record_at(dir.path(), "MISSING", allowed).is_err());
        for effective in [
            "hostname other.example\nport 2222\nuser runner\n",
            "hostname build.example\nport 22\nuser runner\n",
            "hostname build.example\nport 2222\nuser other\n",
            "hostname build.example\nuser runner\n",
        ] {
            assert!(record_at(dir.path(), "FIXTURE", effective).is_err());
        }
    }

    #[test]
    fn catalog_rejects_plaintext_disabled_encryption_and_non_ssh_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let key = serde_json::json!({
            "kind": "ssh_key",
            "private_key": "synthetic-key",
            "destinations": [{"host": "build.example", "port": 2222, "username": "runner"}]
        });
        let effective = "hostname build.example\nport 2222\nuser runner\n";
        write_catalog(dir.path(), key.clone(), false, true);
        assert!(record_at(dir.path(), "FIXTURE", effective).is_err());
        write_catalog(dir.path(), key, true, false);
        assert!(record_at(dir.path(), "FIXTURE", effective).is_err());
        write_catalog(
            dir.path(),
            serde_json::json!({"kind": "api_key", "value": "synthetic-token"}),
            true,
            true,
        );
        assert!(record_at(dir.path(), "FIXTURE", effective).is_err());
    }

    #[test]
    fn only_managed_options_and_explicit_commands_are_admitted() {
        let args = ["-p", "2222", "--", "example", "-O", "exit"].map(str::to_owned);
        let (options, host, command) = parse(&args).unwrap();
        assert_eq!(options, ["-p", "2222"]);
        assert_eq!(host, "example");
        assert_eq!(command, ["-O", "exit"]);
        for args in [
            vec!["-o", "ProxyCommand=other", "example", "true"],
            vec!["-o", "BatchMode=yes\nProxyCommand=other", "example", "true"],
            vec!["-p", "0", "example", "true"],
            vec!["example"],
        ] {
            assert!(parse(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
        }
        assert!(valid_task("0123456789abcdef0123456789abcdef"));
        assert!(!valid_task("../0123456789abcdef0123456789abc"));
    }
}

//! Drive the real interactive CLI Quickstart through a PTY and assert the
//! generated first-run config.
//!
//! Flags pre-seed the provider and agent selectors; the remaining checklist
//! rows are filled the way a user would. The webhook family is used so the
//! later `channel doctor` inspection needs no live vendor API. After the
//! PTY session, the same install root is inspected with `zeroclaw doctor`,
//! `zeroclaw channel doctor`, and daemon startup.

#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use zeroclaw_config::secrets::SecretStore;

struct Terminal {
    child: Child,
    master: std::fs::File,
    pending: Vec<u8>,
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Terminal {
    fn expect(&mut self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(start) = self
                .pending
                .windows(text.len())
                .position(|w| w == text.as_bytes())
            {
                self.pending.drain(..start + text.len());
                return;
            }
            assert!(
                Instant::now() < deadline,
                "waiting for {text:?}: {}",
                String::from_utf8_lossy(&self.pending)
            );
            let mut poll = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll points to a live descriptor record for this PTY.
            let ready = unsafe { libc::poll(&raw mut poll, 1, 100) };
            if ready > 0 {
                let mut buffer = [0; 4096];
                let n = self.master.read(&mut buffer).expect("read Quickstart PTY");
                assert_ne!(n, 0, "Quickstart exited before {text:?}");
                self.pending.extend_from_slice(&buffer[..n]);
            }
        }
    }

    fn send(&mut self, input: &[u8]) {
        self.master.write_all(input).expect("write Quickstart PTY");
    }

    fn wait_success(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().expect("poll Quickstart") {
                assert!(
                    status.success(),
                    "Quickstart exited with {status:?}: {}",
                    String::from_utf8_lossy(&self.pending)
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "Quickstart did not exit: {}",
                String::from_utf8_lossy(&self.pending)
            );
            let mut poll = libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: poll points to a live descriptor record for this PTY.
            let ready = unsafe { libc::poll(&raw mut poll, 1, 100) };
            if ready > 0 {
                let mut buffer = [0; 4096];
                match self.master.read(&mut buffer) {
                    Ok(0) => {}
                    Ok(n) => self.pending.extend_from_slice(&buffer[..n]),
                    Err(_) => {}
                }
            }
        }
    }
}

fn launch_quickstart(dir: &std::path::Path) -> Terminal {
    let mut master = -1;
    let mut slave = -1;
    let mut size = libc::winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty initializes two descriptors and reads the live size.
    assert_eq!(
        unsafe {
            libc::openpty(
                &raw mut master,
                &raw mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            )
        },
        0
    );
    // SAFETY: openpty returned distinct owned file descriptors.
    let (master, slave) = unsafe {
        (
            std::fs::File::from_raw_fd(master),
            std::fs::File::from_raw_fd(slave),
        )
    };
    let mut command = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
    command
        .env_clear()
        .env("HOME", dir)
        .env("PATH", dir)
        .env("TERM", "xterm")
        .env("LANG", "en_US.UTF-8")
        .current_dir(dir)
        .arg("--config-dir")
        .arg(dir)
        .args([
            "quickstart",
            "--model-provider",
            "anthropic",
            "--model",
            "claude-sonnet-4-5",
            "--api-key",
            "placeholder-api-key",
            "--agent",
            "bot",
        ])
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    // SAFETY: the callback invokes only async-signal-safe system calls to
    // give the child its own session and controlling terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn().expect("launch Quickstart");
    drop(command);
    Terminal {
        child,
        master,
        pending: Vec::new(),
    }
}

#[test]
fn first_run_cli_quickstart_persists_provider_webhook_and_agent() {
    let dir = tempfile::tempdir().expect("temp install root");
    let webhook_port = TcpListener::bind(("127.0.0.1", 0))
        .expect("bind an ephemeral webhook port")
        .local_addr()
        .expect("ephemeral webhook port")
        .port();
    let mut terminal = launch_quickstart(dir.path());

    terminal.expect("Open a selector");
    // Provider is pre-seeded at row 0. Down once opens Risk.
    terminal.send(b"\x1b[B\r");
    terminal.expect("Pick a Risk profile preset");
    terminal.send(b"\r");

    terminal.expect("Open a selector");
    terminal.send(b"\x1b[B\x1b[B\r");
    terminal.expect("Memory backend");
    terminal.send(b"\r");

    terminal.expect("Open a selector");
    terminal.send(b"\x1b[B\x1b[B\x1b[B\r");
    terminal.expect("Channels (optional, 0..N)");
    terminal.send(b"\r");
    terminal.expect("Channel type");
    terminal.send(b"Webhook\r");
    terminal.expect("Alias for Webhook");
    terminal.send(b"hooks\r");
    terminal.expect("port");
    terminal.send(format!("{webhook_port}\r").as_bytes());
    // Drain the secret-field help, which itself contains `.secret`, then wait
    // for the SecretInput prompt before typing the value.
    terminal.expect("Shared secret for webhook signature verification");
    terminal.expect("in config.");
    terminal.expect("secret");
    terminal.send(b"placeholder-webhook-secret\r");
    terminal.expect("Channels (optional, 0..N)");
    // After adding a channel the default row is Add. Down once reaches Done.
    terminal.send(b"\x1b[B\r");

    terminal.expect("Open a selector");
    // Up from the first row wraps to Create.
    terminal.send(b"\x1b[A\r");
    terminal.expect("Quickstart complete. Created agent `bot`.");
    terminal.wait_success();

    let raw_text =
        std::fs::read_to_string(dir.path().join("config.toml")).expect("quickstart must persist");
    let raw: toml::Value = toml::from_str(&raw_text).expect("persisted config must be TOML");
    let config = zeroclaw_config::migration::migrate_to_current(&raw_text)
        .expect("persisted config must load");
    config
        .validate()
        .expect("CLI first-run config must validate");

    let agent = config.agents.get("bot").expect("agent persisted");
    assert_eq!(
        agent
            .channels
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        vec!["webhook.hooks".to_string()],
    );
    assert_eq!(agent.model_provider.as_str(), "anthropic.default");

    let webhook = config
        .channels
        .webhook
        .get("hooks")
        .expect("webhook block persisted");
    assert_eq!(webhook.port, webhook_port);
    assert!(webhook.enabled);
    let store = SecretStore::new(dir.path(), true);
    let secret = webhook.secret.as_deref().expect("webhook secret persisted");
    assert_eq!(
        store.decrypt(secret).expect("secret decrypts"),
        "placeholder-webhook-secret"
    );

    let model = raw["providers"]["models"]["anthropic"]["default"]["model"]
        .as_str()
        .expect("provider model persisted");
    assert_eq!(model, "claude-sonnet-4-5");
    let api_key = raw["providers"]["models"]["anthropic"]["default"]["api_key"]
        .as_str()
        .expect("provider api_key persisted");
    assert_eq!(
        store.decrypt(api_key).expect("api_key decrypts"),
        "placeholder-api-key"
    );

    let listing = stdout_of(
        &run_zeroclaw(dir.path(), &["channel", "list"], None),
        "channel list",
    );
    assert!(
        listing.contains("✅ Webhook"),
        "the real loader must see the webhook the CLI first run configured; got:\n{listing}"
    );

    let channel_doctor = stdout_of(
        &run_zeroclaw(dir.path(), &["channel", "doctor"], None),
        "channel doctor",
    );
    assert!(
        !channel_doctor.contains("No real-time channels configured"),
        "channel doctor must not report an empty CLI first-run webhook config; got:\n{channel_doctor}"
    );
    assert!(
        super::first_run_webhook_healthy(&channel_doctor),
        "channel doctor must report the CLI first-run webhook as healthy; got:\n{channel_doctor}"
    );

    let empty_path = tempfile::tempdir().expect("empty PATH dir");
    let doctor = run_zeroclaw(dir.path(), &["doctor"], Some(empty_path.path()));
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );
    assert!(
        report.contains("at least one channel configured"),
        "doctor must see the channel the CLI first run configured; got:\n{report}"
    );
    assert!(
        !report.contains("no channels configured"),
        "doctor must not report a CLI first-run webhook config as channel-less; got:\n{report}"
    );

    assert_daemon_starts(dir.path());
}

fn run_zeroclaw(install_root: &Path, args: &[&str], path: Option<&Path>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ZEROCLAW_") {
            command.env_remove(&key);
        }
    }
    if let Some(path) = path {
        super::isolate_first_run_doctor(&mut command, path);
    }
    command
        .args(args)
        .env("ZEROCLAW_CONFIG_DIR", install_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .expect("failed to spawn the zeroclaw binary");
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if child
            .try_wait()
            .expect("failed to poll the zeroclaw child")
            .is_some()
        {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            if let Some(mut out) = child.stdout.take() {
                out.read_to_end(&mut stdout).expect("read child stdout");
            }
            if let Some(mut err) = child.stderr.take() {
                err.read_to_end(&mut stderr).expect("read child stderr");
            }
            let status = child.wait().expect("wait for zeroclaw child");
            return std::process::Output {
                status,
                stdout,
                stderr,
            };
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("`zeroclaw {}` did not finish within 45s", args.join(" "));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn stdout_of(output: &std::process::Output, what: &str) -> String {
    assert!(
        output.status.success(),
        "`zeroclaw {what}` exited with {:?} against a CLI first-run config\n--- stdout ---\n{}\n--- stderr ---\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The daemon's JSON-RPC handshake, sent as one line on its local socket.
const RPC_INITIALIZE: &str =
    r#"{"jsonrpc":"2.0","method":"initialize","params":{"protocol_version":1},"id":1}"#;

fn rpc_initialize_ok(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket) else {
        return false;
    };
    if stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .is_err()
        || writeln!(stream, "{RPC_INITIALIZE}").is_err()
    {
        return false;
    }
    let mut response = [0_u8; 4096];
    let Ok(read) = stream.read(&mut response) else {
        return false;
    };
    String::from_utf8_lossy(&response[..read]).contains("\"result\"")
}

/// A CLI-only build has no HTTP gateway, so readiness is the local RPC
/// socket plus the configured webhook listener. Builds that include the
/// gateway also require that port to accept.
fn daemon_is_ready(install_root: &Path, gateway_port: u16, webhook_port: u16) -> bool {
    if !rpc_initialize_ok(&install_root.join("data").join("daemon.sock")) {
        return false;
    }
    if std::net::TcpStream::connect(("127.0.0.1", webhook_port)).is_err() {
        return false;
    }
    !cfg!(feature = "gateway") || std::net::TcpStream::connect(("127.0.0.1", gateway_port)).is_ok()
}

fn assert_daemon_starts(install_root: &Path) {
    let path = install_root.join("config.toml");
    let mut doc: toml::Value =
        toml::from_str(&std::fs::read_to_string(&path).expect("read CLI first-run config"))
            .expect("CLI first-run config is TOML");
    let webhook_port = doc["channels"]["webhook"]["hooks"]["port"]
        .as_integer()
        .expect("CLI first-run webhook port") as u16;
    let mut port = TcpListener::bind(("127.0.0.1", 0))
        .expect("bind an ephemeral port")
        .local_addr()
        .expect("ephemeral port")
        .port();
    while port == webhook_port {
        port = TcpListener::bind(("127.0.0.1", 0))
            .expect("bind an ephemeral port")
            .local_addr()
            .expect("ephemeral port")
            .port();
    }
    let gateway = doc
        .as_table_mut()
        .expect("config table")
        .entry("gateway")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .expect("gateway table");
    gateway.insert("port".into(), toml::Value::Integer(i64::from(port)));
    gateway.insert("require_pairing".into(), toml::Value::Boolean(false));
    std::fs::write(
        &path,
        toml::to_string(&doc).expect("serialize gateway rewrite"),
    )
    .expect("write gateway rewrite");

    let mut command = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ZEROCLAW_") {
            command.env_remove(&key);
        }
    }
    let stdout_log = install_root.join("daemon.stdout.log");
    let stderr_log = install_root.join("daemon.stderr.log");
    let stdout = std::fs::File::create(&stdout_log).expect("create daemon stdout log");
    let stderr = std::fs::File::create(&stderr_log).expect("create daemon stderr log");
    let mut child = command
        .args([
            "daemon",
            "--port",
            &port.to_string(),
            "--allow-degraded-security",
        ])
        .env("ZEROCLAW_CONFIG_DIR", install_root)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .expect("spawn daemon against the CLI first-run config");

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut ready = false;
    while Instant::now() < deadline {
        if child.try_wait().expect("poll daemon").is_some() {
            break;
        }
        if daemon_is_ready(install_root, port, webhook_port) {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let _ = child.kill();
    let _ = child.wait();
    let stdout = std::fs::read_to_string(&stdout_log).unwrap_or_default();
    let stderr = std::fs::read_to_string(&stderr_log).unwrap_or_default();
    assert!(
        ready,
        "the daemon must start from the CLI first-run config\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
    );
}

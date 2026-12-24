//! Drive the real interactive CLI Quickstart through a PTY and assert the
//! generated first-run config.
//!
//! Flags pre-seed the provider and agent selectors; the remaining checklist
//! rows are filled the way a user would. The webhook family is used so the
//! later `channel doctor` inspection needs no live vendor API.

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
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
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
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
    terminal.send(b"9137\r");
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
    assert_eq!(webhook.port, 9137);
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
}

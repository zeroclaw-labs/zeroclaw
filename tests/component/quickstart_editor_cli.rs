//! Drive the real Quickstart terminal through an unavailable editor and a
//! configured editor that cannot start, without using the host's configuration.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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
}

#[test]
fn quickstart_editor_cli_warns_and_continues() {
    for configured in [false, true] {
        let dir = tempfile::tempdir().unwrap();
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
            .env("HOME", dir.path())
            .env("PATH", dir.path())
            .env("TERM", "xterm")
            .env("LANG", "en_US.UTF-8")
            .env(
                "VISUAL",
                if configured {
                    dir.path().join("missing-editor")
                } else {
                    std::path::PathBuf::new()
                },
            )
            .env("EDITOR", " ")
            .current_dir(dir.path())
            .arg("--config-dir")
            .arg(dir.path())
            .args(["quickstart", "--agent", "fixture"])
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
        let mut terminal = Terminal {
            child,
            master,
            pending: Vec::new(),
        };
        terminal.expect("Esc to quit.");
        // Up wraps to Create, then to Agent regardless of optional rows.
        terminal.send(b"\x1b[A\x1b[A\r");
        terminal.expect("Agent alias");
        terminal.send(b"\r");
        terminal.expect("Edit system prompt");
        terminal.send(b"y");
        terminal.expect(if configured {
            "Could not edit the text"
        } else {
            "No text editor was found"
        });
        terminal.expect("Continuing without changes.");
        terminal.expect("what next?");
        terminal.expect("Start with template");
        terminal.send(b"\r");
        terminal.expect("Continuing without changes.");
        terminal.expect("what next?");
        assert!(terminal.child.try_wait().unwrap().is_none());
    }
}

//! A daemon reload serves the gateway at the saved address, except for what
//! `--host` and `--port` set. Linux only: there, all of 127.0.0.0/8 answers
//! without any setup.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Killed on drop, so a failed assertion never leaks a daemon.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_addr(host: &str) -> SocketAddr {
    TcpListener::bind((host, 0)).unwrap().local_addr().unwrap()
}

/// The body of a 200 response from the gateway at `addr`.
fn ask(addr: SocketAddr, method: &str, path: &str) -> Option<String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    stream.read_to_string(&mut response).ok()?;
    let (head, body) = response.split_once("\r\n\r\n")?;
    head.starts_with("HTTP/1.1 200").then(|| body.to_owned())
}

/// Which daemon generation serves `addr`. Every reload starts a new one.
fn generation(addr: SocketAddr) -> Option<String> {
    let status = ask(addr, "GET", "/api/config/reload-status")?;
    let status: serde_json::Value = serde_json::from_str(&status).ok()?;
    let epoch = &status["application"]["published_revision"]["epoch"];
    epoch.as_str().map(str::to_owned)
}

#[test]
fn reload_serves_the_saved_address_unless_the_command_line_sets_it() {
    for set_by_flags in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let save = |addr: SocketAddr| {
            let (host, port) = (addr.ip(), addr.port());
            std::fs::write(
                dir.path().join("config.toml"),
                format!(
                    "schema_version = 4\n\n[gateway]\nhost = \"{host}\"\nport = {port}\nrequire_pairing = false\n"
                ),
            )
            .unwrap();
        };
        let (first, second) = (free_addr("127.0.0.1"), free_addr("127.0.0.2"));
        save(first);

        let log = std::fs::File::create(dir.path().join("daemon.log")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("ZEROCLAW_") {
                command.env_remove(key);
            }
        }
        command.arg("--config-dir").arg(dir.path()).arg("daemon");
        if set_by_flags {
            command.args(["--host", &first.ip().to_string()]);
            command.args(["--port", &first.port().to_string()]);
        }
        let mut daemon = Daemon(
            command
                .stdin(Stdio::null())
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        let mut wait_for = |addr: SocketAddr, previous: Option<&str>| {
            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                if let Some(now) = generation(addr).filter(|now| Some(now.as_str()) != previous) {
                    return now;
                }
                let exited = daemon.0.try_wait().unwrap();
                assert!(
                    exited.is_none() && Instant::now() < deadline,
                    "no new gateway at {addr}, daemon exit {exited:?}\n{}",
                    std::fs::read_to_string(dir.path().join("daemon.log")).unwrap()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        };

        let before = wait_for(first, None);
        save(second);
        ask(first, "POST", "/admin/reload").expect("the reload must be accepted");
        let (serves, silent) = if set_by_flags {
            (first, second)
        } else {
            (second, first)
        };
        wait_for(serves, Some(&before));
        // Neither the other address nor a mix of the two.
        for addr in [silent, SocketAddr::new(silent.ip(), serves.port())] {
            assert_eq!(ask(addr, "GET", "/health"), None, "{addr}");
        }
    }
}

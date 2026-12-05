//! `zeroclaw estop` against a real daemon in another process: the scenario the
//! emergency stop exists for. Unix only: the daemon's local socket is a Unix
//! socket here.
#![cfg(unix)]

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn write_config(dir: &Path, port: u16, state_file: &Path, require_otp: bool) {
    write_config_with_otp(dir, port, state_file, require_otp, false);
}

/// `otp_enabled` turns on `security.otp`, which makes the daemon enroll a
/// secret in the config directory when it starts.
fn write_config_with_otp(
    dir: &Path,
    port: u16,
    state_file: &Path,
    require_otp: bool,
    otp_enabled: bool,
) {
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "schema_version = 4\nlocale = \"en\"\n\n[gateway]\nport = {port}\nrequire_pairing = false\n\n[security.otp]\nenabled = {otp_enabled}\n\n[security.estop]\nenabled = true\nrequire_otp_to_resume = {require_otp}\nstate_file = '{}'\n",
            state_file.display()
        ),
    )
    .unwrap();
}

fn zeroclaw_command(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
    command
        .env("LC_ALL", "C")
        .env("TERM", "dumb")
        .env("RUST_LOG", "off")
        .env_remove("ZEROCLAW_CONFIG_DIR")
        .env_remove("ZEROCLAW_DATA_DIR")
        .env_remove("ZEROCLAW_WORKSPACE")
        .env_remove("ZEROCLAW_SOCKET")
        .env_remove("ZEROCLAW_AUTH_TOKEN")
        .env_remove("ZEROCLAW_AUTH_PROVIDER")
        .arg("--config-dir")
        .arg(dir);
    command
}

fn spawn_daemon(dir: &Path, port: u16, tag: &str) -> KillOnDrop {
    let stdout = std::fs::File::create(dir.join(format!("{tag}.stdout"))).unwrap();
    let stderr = std::fs::File::create(dir.join(format!("{tag}.stderr"))).unwrap();
    let child = zeroclaw_command(dir)
        .arg("daemon")
        .arg("--host")
        .arg("127.0.0.1")
        .arg("--port")
        .arg(port.to_string())
        .arg("--allow-degraded-security")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .unwrap();
    KillOnDrop(child)
}

fn log(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_default()
}

const RPC_INITIALIZE: &str =
    r#"{"jsonrpc":"2.0","method":"initialize","params":{"protocol_version":1},"id":1}"#;

fn rpc_initialize_ok(socket: &Path) -> bool {
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket) else {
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

/// One JSON-RPC request on a fresh local connection, after `initialize`; the
/// `error` object of the response, or `None` when it succeeded.
fn rpc_error(socket: &Path, method: &str, params: &str) -> Option<serde_json::Value> {
    use std::io::BufRead;
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    writeln!(stream, "{RPC_INITIALIZE}").unwrap();
    writeln!(
        stream,
        r#"{{"jsonrpc":"2.0","method":"{method}","params":{params},"id":2}}"#
    )
    .unwrap();
    let mut reader = std::io::BufReader::new(stream);
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "daemon closed the socket"
        );
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        if frame["id"] == 2 {
            return frame.get("error").cloned();
        }
    }
}

/// One JSON-RPC request on a fresh local connection, after `initialize`; the
/// `result` of the response. A refusal reported inside the result (a run that
/// the stop refused is `success: false`) is a result; an `error` object is not.
fn rpc_result(socket: &Path, method: &str, params: &str) -> serde_json::Value {
    match rpc_response(socket, method, params) {
        frame if frame.get("error").is_some() => {
            panic!("{method} returned an error: {}", frame["error"])
        }
        frame => frame["result"].clone(),
    }
}

fn rpc_response(socket: &Path, method: &str, params: &str) -> serde_json::Value {
    use std::io::BufRead;
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    writeln!(stream, "{RPC_INITIALIZE}").unwrap();
    writeln!(
        stream,
        r#"{{"jsonrpc":"2.0","method":"{method}","params":{params},"id":2}}"#
    )
    .unwrap();
    let mut reader = std::io::BufReader::new(stream);
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "daemon closed the socket"
        );
        let frame: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        if frame["id"] == 2 {
            return frame;
        }
    }
}

/// The base config plus one agent that can run a shell job, so the daemon has
/// real work to dispatch.
fn write_probe_config(dir: &Path, port: u16, state_file: &Path) {
    write_config(dir, port, state_file, false);
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("config.toml"))
        .unwrap();
    write!(
        config,
        "
[providers.models.anthropic.default]
model = \"claude-haiku-4-5\"

[risk_profiles.default]

[runtime_profiles.default]

[agents.test-agent]
model_provider = \"anthropic.default\"
risk_profile = \"default\"
runtime_profile = \"default\"
"
    )
    .unwrap();
}

/// A daemon whose local user roster admits nobody on this machine (no uid
/// matches, and the daemon's own uid is not trusted), with one pairing token.
/// The transport admits the CLI no longer, so it must present the token.
fn write_roster_config(dir: &Path, port: u16, state_file: &Path, token: &str) {
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "schema_version = 4\nlocale = \"en\"\n\n[gateway]\nport = {port}\nrequire_pairing = true\npaired_tokens = [\"{token}\"]\n\n[permission_profiles.operator]\nadmin = true\n\n[users.alice]\nuid = 4242\npermission_profiles = [\"operator\"]\n\n[security]\ntrust_daemon_uid = false\n\n[security.otp]\nenabled = false\n\n[security.estop]\nenabled = true\nrequire_otp_to_resume = false\nstate_file = '{}'\n",
            state_file.display()
        ),
    )
    .unwrap();
}

/// The daemon answers `initialize`, with a result or with a refusal: with a
/// roster configured the credential-less handshake is refused.
fn rpc_initialize_answered(socket: &Path) -> bool {
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket) else {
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
    String::from_utf8_lossy(&response[..read]).contains("\"id\":1")
}

fn wait_until_answering(daemon: &mut KillOnDrop, dir: &Path, tag: &str) {
    let socket = dir.join("data").join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            panic!(
                "the daemon exited before it answered: {status:?}\nstdout:\n{}\nstderr:\n{}",
                log(dir, &format!("{tag}.stdout")),
                log(dir, &format!("{tag}.stderr"))
            );
        }
        if rpc_initialize_answered(&socket) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the daemon did not answer within 90 s");
}

/// `zeroclaw estop <args>` with `ZEROCLAW_AUTH_TOKEN` set to `token`.
fn estop_with_token(dir: &Path, args: &[&str], token: &str) -> Output {
    zeroclaw_command(dir)
        .env("ZEROCLAW_AUTH_TOKEN", token)
        .arg("estop")
        .args(args)
        .output()
        .expect("failed to run zeroclaw estop")
}

fn wait_until_ready(daemon: &mut KillOnDrop, dir: &Path, tag: &str) {
    let socket = dir.join("data").join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            panic!(
                "the daemon exited before it was ready: {status:?}\nstdout:\n{}\nstderr:\n{}",
                log(dir, &format!("{tag}.stdout")),
                log(dir, &format!("{tag}.stderr"))
            );
        }
        if rpc_initialize_ok(&socket) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "the daemon was not ready within 90 s\nstdout:\n{}\nstderr:\n{}",
        log(dir, &format!("{tag}.stdout")),
        log(dir, &format!("{tag}.stderr"))
    );
}

fn estop(dir: &Path, args: &[&str]) -> Output {
    zeroclaw_command(dir)
        .arg("estop")
        .args(args)
        .output()
        .expect("failed to run zeroclaw estop")
}

/// `zeroclaw estop <args>` with `input` on its standard input.
fn estop_with_stdin(dir: &Path, args: &[&str], input: &str) -> Output {
    let mut child = zeroclaw_command(dir)
        .arg("estop")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to run zeroclaw estop");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn assert_ok(output: &Output, what: &str) -> String {
    let stdout = stdout_of(output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{what} must succeed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    stdout
}

/// The control leg and the dispatch leg in the daemon that acknowledged the
/// stop. The probe is a shell job that only prints a fixed line, run through
/// `cron/trigger`: the daemon's own scheduler path, which asks the process-wide
/// dispatch gate before anything runs. The CLI engages from another process;
/// the same probe is then refused, is still refused after the daemon restarts,
/// and runs again after an authorized resume.
#[test]
fn a_stop_the_cli_acknowledged_governs_the_daemons_own_dispatch_and_survives_restart() {
    const PROBE: &str = "estop-probe-ran";
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("estop-state.json");
    let port = free_port();
    write_probe_config(dir.path(), port, &state_file);
    let socket = dir.path().join("data").join("daemon.sock");

    let mut daemon = spawn_daemon(dir.path(), port, "first");
    wait_until_ready(&mut daemon, dir.path(), "first");

    let added = rpc_result(
        &socket,
        "cron/add",
        &format!(
            r#"{{"agent":"test-agent","schedule":"0 0 1 1 *","command":"echo {PROBE}","name":"estop-probe"}}"#
        ),
    );
    let job_id = added["id"].as_str().expect("cron/add returns the job id");
    let trigger = format!(r#"{{"id":"{job_id}"}}"#);
    let run_probe = |tag: &str| {
        let result = rpc_result(&socket, "cron/trigger", &trigger);
        let output = result["output"].as_str().unwrap_or_default().to_string();
        (
            result["success"].as_bool().unwrap_or(false),
            output,
            format!("{tag}: {result}"),
        )
    };

    // Nothing is engaged: the probe runs, so a refusal below is the stop's.
    let (ran, output, what) = run_probe("before the stop");
    assert!(ran && output.contains(PROBE), "{what}");

    // The CLI, in this separate process, engages and gets the daemon's answer.
    let engaged = assert_ok(&estop(dir.path(), &[]), "estop");
    assert!(engaged.contains("kill_all:        true"), "{engaged}");

    // The daemon that acknowledged it refuses the same probe at its dispatch.
    let (ran, output, what) = run_probe("after engage");
    assert!(!ran, "{what}");
    assert!(output.contains("emergency stop is engaged"), "{what}");
    assert!(
        !output.contains(PROBE),
        "the probe body must not run: {what}"
    );

    // A restarted daemon recovers the stop and refuses it again.
    drop(daemon);
    let mut daemon = spawn_daemon(dir.path(), port, "second");
    wait_until_ready(&mut daemon, dir.path(), "second");
    let (ran, output, what) = run_probe("after restart");
    assert!(!ran, "{what}");
    assert!(output.contains("emergency stop is engaged"), "{what}");

    // An authorized resume lets the daemon run it again.
    assert_ok(&estop(dir.path(), &["resume"]), "estop resume");
    let (ran, output, what) = run_probe("after resume");
    assert!(ran && output.contains(PROBE), "{what}");
}

/// The revision and the `durable` flag from the `revision:` line the CLI prints.
fn revision_line(stdout: &str) -> (u64, bool) {
    let line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("revision:"))
        .unwrap_or_else(|| panic!("no revision line in:\n{stdout}"));
    let rest = line.trim_start().trim_start_matches("revision:").trim();
    let revision = rest
        .split_whitespace()
        .next()
        .and_then(|number| number.parse().ok())
        .unwrap_or_else(|| panic!("no revision number in {line:?}"));
    (revision, rest.contains("durable: true"))
}

/// A stop the daemon applied but could not save. The state file path is a
/// directory, so the write fails: the CLI's engage still succeeds, because the
/// stop is live, and says that it is not restart-safe; `status` repeats that
/// with the same revision; a resume that cannot be saved fails and leaves the
/// stop in place; once the path is usable again the next engage is durable, and
/// carries a higher revision.
#[test]
fn an_engage_the_daemon_could_not_save_is_live_and_acknowledged_as_not_durable() {
    const PROBE: &str = "estop-probe-ran";
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("estop-state.json");
    let port = free_port();
    write_probe_config(dir.path(), port, &state_file);
    let socket = dir.path().join("data").join("daemon.sock");

    let mut daemon = spawn_daemon(dir.path(), port, "unsaved");
    wait_until_ready(&mut daemon, dir.path(), "unsaved");

    let added = rpc_result(
        &socket,
        "cron/add",
        &format!(
            r#"{{"agent":"test-agent","schedule":"0 0 1 1 *","command":"echo {PROBE}","name":"estop-probe"}}"#
        ),
    );
    let job_id = added["id"].as_str().expect("cron/add returns the job id");
    let trigger = format!(r#"{{"id":"{job_id}"}}"#);
    let run_probe = |tag: &str| {
        let result = rpc_result(&socket, "cron/trigger", &trigger);
        let output = result["output"].as_str().unwrap_or_default().to_string();
        (
            result["success"].as_bool().unwrap_or(false),
            output,
            format!("{tag}: {result}"),
        )
    };
    let (ran, output, what) = run_probe("before the stop");
    assert!(ran && output.contains(PROBE), "{what}");

    // A start writes nothing, so the path is free; a directory there makes
    // every write of the state fail.
    assert!(!state_file.exists());
    std::fs::create_dir(&state_file).unwrap();

    let engaged = estop(dir.path(), &[]);
    let engaged_out = assert_ok(
        &engaged,
        "estop (the engage is live even if it is not saved)",
    );
    assert!(
        engaged_out.contains("kill_all:        true"),
        "{engaged_out}"
    );
    let (engaged_revision, durable) = revision_line(&engaged_out);
    assert!(!durable, "{engaged_out}");
    assert!(
        stderr_of(&engaged).contains("could not be saved"),
        "the operator is told the stop would not survive a restart:\n{}",
        stderr_of(&engaged)
    );
    let (ran, output, what) = run_probe("after an engage that was not saved");
    assert!(!ran, "{what}");
    assert!(output.contains("emergency stop is engaged"), "{what}");

    // `status` reports the same revision and the same caveat.
    let status = estop(dir.path(), &["status"]);
    let status_out = assert_ok(&status, "estop status");
    assert!(status_out.contains("kill_all:        true"), "{status_out}");
    assert_eq!(revision_line(&status_out), (engaged_revision, false));
    assert!(stderr_of(&status).contains("could not be saved"));

    // A resume that cannot be saved fails and leaves the stop, and the
    // revision, where they were.
    let resume = estop(dir.path(), &["resume"]);
    assert!(
        !resume.status.success(),
        "a resume that was not saved must fail\nstdout:\n{}\nstderr:\n{}",
        stdout_of(&resume),
        stderr_of(&resume)
    );
    let (ran, _, what) = run_probe("after a resume that was not saved");
    assert!(!ran, "{what}");
    let still = assert_ok(&estop(dir.path(), &["status"]), "estop status");
    assert!(still.contains("kill_all:        true"), "{still}");
    assert_eq!(revision_line(&still), (engaged_revision, false));

    // With the path usable again the next engage saves the whole stop.
    std::fs::remove_dir(&state_file).unwrap();
    let saved = estop(dir.path(), &[]);
    let saved_out = assert_ok(&saved, "estop once the state can be saved");
    let (saved_revision, durable) = revision_line(&saved_out);
    assert!(durable && saved_revision > engaged_revision, "{saved_out}");
    assert!(
        !stderr_of(&saved).contains("could not be saved"),
        "{}",
        stderr_of(&saved)
    );
    let on_disk: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&state_file).unwrap()).unwrap();
    assert_eq!(on_disk["kill_all"], serde_json::json!(true));
    assert_eq!(on_disk["revision"], serde_json::json!(saved_revision));

    assert_ok(&estop(dir.path(), &["resume"]), "estop resume");
    let (ran, output, what) = run_probe("after the resume");
    assert!(ran && output.contains(PROBE), "{what}");
}

/// With a local user roster that admits nobody on this machine the CLI's
/// credential-less handshake is refused, which is every connection on a
/// Windows named pipe. The exported credential is then what admits it: the
/// handshake is repeated once with it, the request is sent once, and a wrong or
/// missing token is refused with a message that says what to export.
#[test]
fn estop_reaches_a_daemon_whose_roster_admits_nobody_through_an_exported_token() {
    const TOKEN: &str = "zc_component_estop_token";
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("estop-state.json");
    let port = free_port();
    write_roster_config(dir.path(), port, &state_file, TOKEN);

    let mut daemon = spawn_daemon(dir.path(), port, "roster");
    wait_until_answering(&mut daemon, dir.path(), "roster");

    // No credential: refused, and the message says what to export.
    let refused = estop(dir.path(), &["status"]);
    assert!(!refused.status.success(), "{}", stderr_of(&refused));
    assert!(
        stderr_of(&refused).contains("ZEROCLAW_AUTH_TOKEN"),
        "{}",
        stderr_of(&refused)
    );

    // A wrong token is refused the same way and changes nothing.
    let wrong = estop_with_token(dir.path(), &["status"], "zc_wrong");
    assert!(!wrong.status.success(), "{}", stderr_of(&wrong));
    assert!(
        stderr_of(&wrong).contains("ZEROCLAW_AUTH_TOKEN"),
        "{}",
        stderr_of(&wrong)
    );

    // The right token admits it: status, engage, status again.
    let status = assert_ok(
        &estop_with_token(dir.path(), &["status"], TOKEN),
        "estop status with the token",
    );
    assert!(status.contains("kill_all:        false"), "{status}");
    let engaged = assert_ok(
        &estop_with_token(dir.path(), &[], TOKEN),
        "estop with the token",
    );
    assert!(engaged.contains("kill_all:        true"), "{engaged}");
    let status = assert_ok(
        &estop_with_token(dir.path(), &["status"], TOKEN),
        "estop status after engage",
    );
    assert!(status.contains("kill_all:        true"), "{status}");
}

#[test]
fn estop_from_another_process_is_live_in_the_daemon_and_survives_its_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("estop-state.json");
    let port = free_port();
    write_config(dir.path(), port, &state_file, false);

    let mut daemon = spawn_daemon(dir.path(), port, "first");
    wait_until_ready(&mut daemon, dir.path(), "first");

    // Nothing is engaged yet.
    let status = assert_ok(&estop(dir.path(), &["status"]), "estop status");
    assert!(status.contains("kill_all:        false"), "{status}");

    // Engage from this separate CLI process: the daemon reports the stop.
    let engaged = assert_ok(&estop(dir.path(), &[]), "estop");
    assert!(engaged.contains("Estop engaged."), "{engaged}");
    assert!(engaged.contains("kill_all:        true"), "{engaged}");
    let status = assert_ok(&estop(dir.path(), &["status"]), "estop status after engage");
    assert!(status.contains("kill_all:        true"), "{status}");
    let on_disk = std::fs::read_to_string(&state_file).unwrap();
    assert!(on_disk.contains("\"kill_all\": true"), "{on_disk}");

    // Restart the daemon: the stop is still in force.
    drop(daemon);
    let mut daemon = spawn_daemon(dir.path(), port, "second");
    wait_until_ready(&mut daemon, dir.path(), "second");
    let status = assert_ok(
        &estop(dir.path(), &["status"]),
        "estop status after restart",
    );
    assert!(
        status.contains("kill_all:        true"),
        "an engaged stop must survive a daemon restart\n{status}"
    );

    // Resume releases it, and the release is also what a later status shows.
    let resumed = assert_ok(&estop(dir.path(), &["resume"]), "estop resume");
    assert!(resumed.contains("Estop resume completed."), "{resumed}");
    let status = assert_ok(&estop(dir.path(), &["status"]), "estop status after resume");
    assert!(status.contains("kill_all:        false"), "{status}");
}

#[test]
fn tool_freeze_names_only_the_requested_tool_and_a_misplaced_scope_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("estop-state.json");
    let port = free_port();
    write_config(dir.path(), port, &state_file, false);

    let mut daemon = spawn_daemon(dir.path(), port, "first");
    wait_until_ready(&mut daemon, dir.path(), "first");

    // A scope flag without its level is refused and the daemon is untouched.
    let refused = estop(dir.path(), &["--tool", "shell"]);
    assert!(!refused.status.success());
    let status = assert_ok(&estop(dir.path(), &["status"]), "estop status");
    assert!(status.contains("kill_all:        false"), "{status}");
    assert!(!status.contains("shell"), "{status}");

    let frozen = assert_ok(
        &estop(dir.path(), &["--level", "tool-freeze", "--tool", "shell"]),
        "estop --level tool-freeze --tool shell",
    );
    assert!(frozen.contains("tool_freeze:    shell"), "{frozen}");
    assert!(
        frozen.contains("kill_all:        false"),
        "freezing one tool must not engage kill-all\n{frozen}"
    );

    let resumed = assert_ok(
        &estop(dir.path(), &["resume", "--tool", "shell"]),
        "estop resume --tool shell",
    );
    assert!(resumed.contains("tool_freeze:    (none)"), "{resumed}");
}

#[test]
fn the_daemon_refuses_to_start_when_otp_is_required_and_no_secret_is_enrolled() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("estop-state.json");
    let port = free_port();
    write_config(dir.path(), port, &state_file, true);

    let mut daemon = spawn_daemon(dir.path(), port, "first");
    let deadline = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = daemon.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the daemon kept running with estop OTP required and no enrolled secret\nstdout:\n{}\nstderr:\n{}",
            log(dir.path(), "first.stdout"),
            log(dir.path(), "first.stderr")
        );
        std::thread::sleep(Duration::from_millis(100));
    };

    let stderr = log(dir.path(), "first.stderr");
    assert!(!status.success(), "exit={status:?}\n{stderr}");
    assert!(
        stderr.contains("OTP secret is enrolled"),
        "the refusal must say why\n{stderr}"
    );
    assert!(
        !dir.path().join("otp-secret").exists(),
        "the daemon must not mint an OTP secret nobody holds"
    );
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Codes an authenticator could show now, one step either side included: each
/// is accepted by the daemon once.
struct Authenticator {
    validator: zeroclaw_runtime::security::OtpValidator,
    spent: Vec<String>,
}

impl Authenticator {
    fn enrolled_in(dir: &Path) -> Self {
        let config = zeroclaw_config::schema::OtpConfig::default();
        let store = zeroclaw_runtime::security::SecretStore::new(dir, true);
        let validator =
            zeroclaw_runtime::security::OtpValidator::from_existing(&config, dir, &store)
                .expect("the daemon enrolled a secret when it started");
        Self {
            validator,
            spent: Vec::new(),
        }
    }

    /// A valid code that no earlier call returned.
    fn fresh_code(&mut self) -> String {
        let now = unix_now();
        for timestamp in [now, now + 30, now.saturating_sub(30)] {
            let code = self.validator.code_for_timestamp(timestamp);
            if !self.spent.contains(&code) {
                self.spent.push(code.clone());
                return code;
            }
        }
        panic!("no unused valid code left in the accepted window");
    }

    /// Six digits that are not valid in the accepted window.
    fn wrong_code(&self) -> String {
        let now = unix_now();
        let valid: Vec<String> = [
            now.saturating_sub(60),
            now.saturating_sub(30),
            now,
            now + 30,
            now + 60,
        ]
        .iter()
        .map(|timestamp| self.validator.code_for_timestamp(*timestamp))
        .collect();
        (0..1000)
            .map(|n| format!("{n:06}"))
            .find(|candidate| !valid.contains(candidate))
            .unwrap()
    }
}

#[test]
fn resume_with_otp_asks_for_a_code_refuses_wrong_and_replayed_ones_and_locks_after_failures() {
    let dir = tempfile::tempdir().unwrap();
    let state_file = dir.path().join("estop-state.json");
    let port = free_port();
    write_config_with_otp(dir.path(), port, &state_file, true, true);

    let mut daemon = spawn_daemon(dir.path(), port, "first");
    wait_until_ready(&mut daemon, dir.path(), "first");
    let mut authenticator = Authenticator::enrolled_in(dir.path());
    // A status call that fails must fail the test: reading it as "not engaged"
    // would let the `!engaged(..)` checks pass with the daemon not answering.
    let engaged = |dir: &Path| {
        let status = estop(dir, &["status"]);
        assert!(
            status.status.success(),
            "estop status failed: {}",
            stderr_of(&status)
        );
        stdout_of(&status).contains("kill_all:        true")
    };

    assert_ok(&estop(dir.path(), &[]), "estop");
    assert!(engaged(dir.path()));

    // No code: refused, and as often as you like, because it is not a guess.
    for _ in 0..4 {
        let output = estop(dir.path(), &["resume"]);
        assert!(!output.status.success());
        assert!(
            stderr_of(&output).contains("OTP code is required"),
            "{}",
            stderr_of(&output)
        );
    }
    assert!(engaged(dir.path()), "a refused resume changes nothing");

    // Over the wire, the missing code is told apart from a wrong one by data
    // a client can act on; the CLI reads it to know when to prompt.
    let socket = dir.path().join("data").join("daemon.sock");
    let missing = rpc_error(&socket, "estop/resume", r#"{"kill_all":true}"#)
        .expect("a resume with no code is an error");
    assert_eq!(missing["data"]["reason"], "otp_required", "{missing}");
    let wrong_over_rpc = rpc_error(
        &socket,
        "estop/resume",
        &format!(
            r#"{{"kill_all":true,"otp":"{}"}}"#,
            authenticator.wrong_code()
        ),
    )
    .expect("a wrong code is an error");
    assert!(wrong_over_rpc.get("data").is_none(), "{wrong_over_rpc}");
    assert!(engaged(dir.path()));

    // A wrong code is refused.
    let wrong = estop(
        dir.path(),
        &["resume", "--otp", &authenticator.wrong_code()],
    );
    assert!(!wrong.status.success());
    assert!(
        stderr_of(&wrong).contains("Invalid OTP code"),
        "{}",
        stderr_of(&wrong)
    );
    assert!(engaged(dir.path()));

    // After four requests with no code and one wrong code, a right one still works.
    let code = authenticator.fresh_code();
    let resumed = assert_ok(
        &estop(dir.path(), &["resume", "--otp", &code]),
        "estop resume --otp <code>",
    );
    assert!(resumed.contains("Estop resume completed."), "{resumed}");
    assert!(!engaged(dir.path()));

    // The same code cannot resume a second stop.
    assert_ok(&estop(dir.path(), &[]), "estop");
    let replay = estop(dir.path(), &["resume", "--otp", &code]);
    assert!(!replay.status.success());
    assert!(
        stderr_of(&replay).contains("Invalid OTP code"),
        "{}",
        stderr_of(&replay)
    );
    assert!(engaged(dir.path()));

    // A fresh code read from standard input (`--otp -`) works.
    let code = authenticator.fresh_code();
    let output = estop_with_stdin(dir.path(), &["resume", "--otp", "-"], &format!("{code}\n"));
    let resumed = assert_ok(&output, "estop resume --otp - (code on stdin)");
    assert!(resumed.contains("Estop resume completed."), "{resumed}");
    assert!(!engaged(dir.path()));

    // Three wrong codes in a row lock resume, even for a code that is right.
    assert_ok(&estop(dir.path(), &[]), "estop");
    for _ in 0..3 {
        let wrong = estop(
            dir.path(),
            &["resume", "--otp", &authenticator.wrong_code()],
        );
        assert!(!wrong.status.success());
    }
    let locked = estop(
        dir.path(),
        &["resume", "--otp", &authenticator.fresh_code()],
    );
    assert!(!locked.status.success());
    assert!(
        stderr_of(&locked).contains("Too many failed OTP attempts"),
        "{}",
        stderr_of(&locked)
    );
    assert!(
        engaged(dir.path()),
        "a locked resume leaves the stop in place"
    );
}

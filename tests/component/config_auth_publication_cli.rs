//! `zeroclaw config set`, `config patch` and `config init` against a running
//! daemon.
//!
//! An edit to the authorization inputs (`[users]`, `[permission_profiles]`,
//! `[oidc]`, `security.trust_daemon_uid`) is committed through the daemon's
//! RPC config methods, even when it re-asserts the value already in the
//! file: the daemon validates it, saves `config.toml` itself, and publishes
//! the new policy, which established connections pick up at their next
//! operation. When the daemon refuses the caller at the handshake, binding no
//! principal, is not the one serving the CLI's config dir, or cannot take the
//! write, or when no heartbeat confirms a daemon but another process holds
//! the config dir's ownership lock, the CLI saves the file directly and
//! reports the edit as pending a reload, unless the policy it would leave
//! there stops compiling. When the daemon binds a principal and refuses it
//! the edit, or rejects the edit as invalid, nothing is saved. A `config set`
//! of a live setting uses the same client. All other edits, and
//! every edit made while no daemon serves the CLI's config dir, keep the
//! direct save and today's output, and contact no daemon.
//!
//! The tests drive real CLI processes with a `zeroclaw daemon` on a private
//! config dir and port, ownership locks, or a scripted same-account Unix
//! handshake. Raw JSON-RPC clients probe the daemon's local socket. The fixture maps this process's uid to
//! `[users.me]` (or, to have the daemon refuse this process at the
//! handshake, another uid) and sets `security.trust_daemon_uid = false`. With
//! the default `true`, the daemon's own uid is the shared operator whatever
//! the roster says, so a narrowed profile could never be observed.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use zeroclaw_api::jsonrpc::error_codes::{
    AUTH_REQUIRED, FORBIDDEN, INTERNAL_ERROR, INVALID_PARAMS, SESSION_BUSY,
};
use zeroclaw_api::principal::PrincipalId;
use zeroclaw_runtime::live_config_authority::ConfigOwnershipGuard;
use zeroclaw_runtime::rpc::dispatch::RPC_PROTOCOL_VERSION;

/// Bound on daemon startup, until both `/health` and the local socket serve.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on one CLI run, so a CLI that blocks on the daemon fails the test
/// instead of hanging it.
const CLI_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound on each read and write on a probe connection.
const RPC_TIMEOUT: Duration = Duration::from_secs(15);

/// A private config dir whose roster maps a uid, usually this process's, to
/// `users.me`.
struct Fixture {
    dir: tempfile::TempDir,
    /// The uid `users.me` maps.
    uid: u32,
    port: u16,
}

impl Fixture {
    /// `users.me` maps this process's uid and holds the `me_profile`
    /// permission profile: `admin` may do anything, `reader` may read config
    /// but not write it, and a profile the file does not define leaves a
    /// policy that does not compile.
    fn new(me_profile: &str) -> Self {
        Self::with_roster_uid(me_profile, peer_uid())
    }

    /// `users.me` maps a uid other than this process's, so the daemon binds
    /// no principal to this process and refuses it at `initialize`.
    fn unmapped(me_profile: &str) -> Self {
        let uid = if peer_uid() == 4242 { 4243 } else { 4242 };
        Self::with_roster_uid(me_profile, uid)
    }

    fn with_roster_uid(me_profile: &str, uid: u32) -> Self {
        // A short root keeps `<dir>/data/daemon.sock` inside the 104-byte
        // `sun_path` limit on macOS whatever `TMPDIR` is.
        let dir = tempfile::Builder::new()
            .prefix("zc")
            .tempdir_in("/tmp")
            .expect("create a temp config dir under /tmp");
        let port = free_port();
        let version = zeroclaw_config::migration::CURRENT_SCHEMA_VERSION;
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                r#"schema_version = {version}

[gateway]
host = "127.0.0.1"
port = {port}
require_pairing = false

[security]
trust_daemon_uid = false

[permission_profiles.admin]
admin = true

[permission_profiles.reader]
grants = {{ sessions = ["read"], config = ["read"] }}

[permission_profiles.editor]
grants = {{ config = ["read", "update"] }}
config_write_paths = ["*"]

[users.me]
uid = {uid}
permission_profiles = ["{me_profile}"]
"#
            ),
        )
        .expect("write the fixture config.toml");
        Self { dir, uid, port }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// `data_dir`, which defaults to `<config_dir>/data`: the daemon's local
    /// RPC socket and the config dir's ownership lock live there.
    fn data_dir(&self) -> PathBuf {
        self.path().join("data")
    }

    /// The daemon's local RPC socket.
    fn socket(&self) -> PathBuf {
        self.data_dir().join("daemon.sock")
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.path().join("config.toml")).expect("read config.toml")
    }

    /// Replace `config.toml` by hand, as an operator editing the file while
    /// the daemon runs would.
    fn write_config_text(&self, text: &str) {
        std::fs::write(self.path().join("config.toml"), text).expect("write config.toml");
    }

    /// Whether the daemon heartbeat beside `config.toml` names `pid`: the CLI
    /// hands an edit only to the daemon its config dir records.
    fn heartbeat_names(&self, pid: u32) -> bool {
        std::fs::read_to_string(self.path().join("state").join("daemon_state.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|state| state.get("pid").and_then(Value::as_u64))
            == Some(u64::from(pid))
    }

    /// `config.toml` parsed as plain TOML, so assertions do not depend on the
    /// `Config` schema.
    fn config_toml(&self) -> toml::Value {
        let text = self.config_text();
        toml::from_str(&text)
            .unwrap_or_else(|error| panic!("config.toml does not parse: {error}\n{text}"))
    }

    /// A uid for a second roster entry that cannot collide with `users.me`.
    fn other_uid(&self) -> u32 {
        if self.uid == 4242 { 4243 } else { 4242 }
    }
}

/// The uid the kernel reports for this process as a Unix-socket peer (the
/// effective uid), which `[users.me].uid` has to map. The CLI runs as the
/// same uid, so the one entry covers the probe and the CLI.
fn peer_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .expect("reserve a free loopback port")
}

/// A `zeroclaw` command bound to the fixture's config dir that inherits no
/// `ZEROCLAW_*` variable from the invoking shell. An inherited
/// `ZEROCLAW_SOCKET` would point the CLI at another daemon's socket (the test
/// about that sets it itself); env overrides would rewrite fixture values.
fn zeroclaw_command(config_dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zeroclaw"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("ZEROCLAW_") {
            command.env_remove(key);
        }
    }
    command
        .env("ZEROCLAW_CONFIG_DIR", config_dir)
        .env("LC_ALL", "C")
        .env("TERM", "dumb");
    command
}

/// A `zeroclaw daemon` serving one fixture. Dropping it kills and reaps the
/// process, so a failed assertion never leaks a daemon.
struct Daemon {
    child: Child,
    socket: PathBuf,
    log: PathBuf,
}

/// What the daemon's `initialize` answers this process once it serves.
#[derive(Clone, Copy)]
enum Handshake {
    /// It binds the roster principal `users.me`.
    BindsMe,
    /// It binds no principal and refuses this process with this code.
    Refuses(i32),
}

impl Daemon {
    /// A daemon whose `initialize` binds this process to `users.me`.
    fn start(fixture: &Fixture) -> Self {
        Self::start_expecting(fixture, Handshake::BindsMe)
    }

    fn start_expecting(fixture: &Fixture, handshake: Handshake) -> Self {
        Self::start_with_env(fixture, handshake, &[])
    }

    fn start_with_env(fixture: &Fixture, handshake: Handshake, env: &[(&str, &str)]) -> Self {
        // A file rather than a pipe: nothing drains a pipe while the test
        // runs, and a full one would stall the daemon mid-test.
        let log = fixture.path().join("daemon.log");
        let stdout = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .expect("create the daemon log");
        let stderr = stdout.try_clone().expect("share the daemon log");
        let child = zeroclaw_command(fixture.path())
            .envs(env.iter().copied())
            .arg("--config-dir")
            .arg(fixture.path())
            .args(["daemon", "--host", "127.0.0.1", "--port"])
            .arg(fixture.port.to_string())
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .expect("spawn zeroclaw daemon");
        let mut daemon = Self {
            child,
            socket: fixture.socket(),
            log,
        };
        daemon.wait_until_serving(fixture, handshake);
        daemon
    }

    /// Wait until the gateway answers `/health`, the heartbeat names this
    /// daemon, and the local socket answers `initialize` as `expected` says.
    /// A build without the gateway (the CLI-only build) runs no gateway, so
    /// there the heartbeat and the socket are all there is to wait for.
    fn wait_until_serving(&mut self, fixture: &Fixture, expected: Handshake) {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the daemon") {
                panic!(
                    "the daemon exited during startup ({status})\n{}",
                    self.output()
                );
            }
            if (!cfg!(feature = "gateway") || health_ok(fixture.port))
                && fixture.heartbeat_names(self.child.id())
                && let Ok(mut probe) = RpcProbe::connect(&self.socket)
            {
                let handshake = probe.initialize();
                match expected {
                    Handshake::BindsMe => self.assert_bound_to_me(handshake),
                    Handshake::Refuses(code) => self.assert_refused(handshake, code),
                }
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not serve {}its heartbeat and {} within {STARTUP_TIMEOUT:?}\n{}",
                if cfg!(feature = "gateway") {
                    "/health, "
                } else {
                    ""
                },
                self.socket.display(),
                self.output()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A new connection, bound through `initialize` as `users.me`.
    fn probe(&self) -> RpcProbe {
        let mut probe = RpcProbe::connect(&self.socket)
            .unwrap_or_else(|error| panic!("connect {}: {error}", self.socket.display()));
        let handshake = probe.initialize();
        self.assert_bound_to_me(handshake);
        probe
    }

    /// Every connection here must resolve through the roster entry, never the
    /// shared operator: the roster is what decides this uid's grants.
    fn assert_bound_to_me(&self, handshake: Result<Value, Value>) {
        let result = handshake.unwrap_or_else(|error| {
            panic!(
                "initialize was refused for users.me: {error}\n{}",
                self.output()
            )
        });
        assert_eq!(
            result.get("principal_id").and_then(Value::as_str),
            Some(PrincipalId::for_roster("me").as_str()),
            "initialize must bind the roster principal users.me: {result}\n{}",
            self.output()
        );
    }

    /// A daemon that maps no principal to this process, or enforces a
    /// deny-all policy, refuses it at `initialize` with `code`.
    fn assert_refused(&self, handshake: Result<Value, Value>, code: i32) {
        match handshake {
            Err(error) => assert_eq!(
                error.get("code").and_then(Value::as_i64),
                Some(i64::from(code)),
                "initialize must refuse this process with {code}: {error}\n{}",
                self.output()
            ),
            Ok(result) => panic!(
                "initialize must refuse this process with {code}, but it bound {result}\n{}",
                self.output()
            ),
        }
    }

    /// Everything the daemon printed so far, for failure messages.
    fn output(&self) -> String {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        format!("daemon output:\n{text}")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether the gateway answers `GET /health` with 200.
fn health_ok(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let timeout = Some(Duration::from_secs(2));
    if stream.set_read_timeout(timeout).is_err()
        || stream.set_write_timeout(timeout).is_err()
        || stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .is_err()
    {
        return false;
    }
    let mut head = [0_u8; 64];
    let Ok(read) = stream.read(&mut head) else {
        return false;
    };
    std::str::from_utf8(&head[..read])
        .ok()
        .and_then(|text| text.split_whitespace().nth(1))
        == Some("200")
}

/// A raw JSON-RPC 2.0 client on the daemon's local socket, one
/// newline-delimited frame per message. The connection stays open for the
/// probe's lifetime, so a test can observe how an established binding behaves
/// after the policy changes underneath it.
struct RpcProbe {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl RpcProbe {
    fn connect(socket: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(RPC_TIMEOUT))?;
        stream.set_write_timeout(Some(RPC_TIMEOUT))?;
        Ok(Self {
            writer: stream.try_clone()?,
            reader: BufReader::new(stream),
            next_id: 1,
        })
    }

    /// Send one request and return its `result` (`Ok`) or its `error` object
    /// (`Err`). Frames with any other id, such as notifications, are skipped.
    fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.next_id;
        self.next_id += 1;
        let mut frame =
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        frame.push('\n');
        self.writer
            .write_all(frame.as_bytes())
            .unwrap_or_else(|error| panic!("send {method}: {error}"));
        loop {
            let mut line = String::new();
            let read = self
                .reader
                .read_line(&mut line)
                .unwrap_or_else(|error| panic!("read the {method} response: {error}"));
            assert!(
                read > 0,
                "the daemon closed the connection instead of answering {method}"
            );
            if line.trim().is_empty() {
                continue;
            }
            let reply: Value = serde_json::from_str(&line).unwrap_or_else(|error| {
                panic!("undecodable frame while awaiting {method}: {error}: {line}")
            });
            if reply.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            return match reply.get("error") {
                Some(error) => Err(error.clone()),
                None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
            };
        }
    }

    fn initialize(&mut self) -> Result<Value, Value> {
        self.call(
            "initialize",
            json!({"protocol_version": RPC_PROTOCOL_VERSION}),
        )
    }

    fn config_get(&mut self, prop: &str) -> Result<Value, Value> {
        self.call("config/get", json!({"prop": prop}))
    }

    fn config_set(&mut self, prop: &str, value: &str) -> Result<Value, Value> {
        self.call("config/set", json!({"prop": prop, "value": value}))
    }
}

fn assert_forbidden(outcome: Result<Value, Value>, what: &str) {
    match outcome {
        Err(error) => assert_eq!(
            error.get("code").and_then(Value::as_i64),
            Some(i64::from(FORBIDDEN)),
            "{what}: expected FORBIDDEN, got {error}"
        ),
        Ok(result) => panic!("{what}: expected FORBIDDEN, but the call succeeded with {result}"),
    }
}

/// Run the CLI against the fixture's config dir, selected through
/// `ZEROCLAW_CONFIG_DIR` as in the other CLI component tests.
fn run_cli(fixture: &Fixture, args: &[&str], input: Option<&[u8]>) -> Output {
    run(zeroclaw_command(fixture.path()), args, input)
}

/// `run_cli` with `ZEROCLAW_SOCKET` naming `socket`, as in a shell that
/// exported it for another daemon.
fn run_cli_with_socket(fixture: &Fixture, socket: &Path, args: &[&str]) -> Output {
    let mut command = zeroclaw_command(fixture.path());
    command.env("ZEROCLAW_SOCKET", socket);
    run(command, args, None)
}

fn run(mut command: Command, args: &[&str], input: Option<&[u8]>) -> Output {
    let command_line = args.join(" ");
    let mut child = command
        .env("RUST_LOG", "off")
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("spawn `zeroclaw {command_line}`: {error}"));
    if let Some(input) = input {
        // The handle drops at the end of this statement, which closes the
        // pipe so the CLI sees end of input.
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(input)
            .unwrap_or_else(|error| panic!("write stdin of `zeroclaw {command_line}`: {error}"));
    }
    let deadline = Instant::now() + CLI_TIMEOUT;
    while child.try_wait().expect("poll the CLI").is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("reap the timed-out CLI");
            panic!(
                "`zeroclaw {command_line}` did not exit within {CLI_TIMEOUT:?}\n{}",
                describe(&output)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    child
        .wait_with_output()
        .unwrap_or_else(|error| panic!("collect `zeroclaw {command_line}` output: {error}"))
}

fn config_set_json(fixture: &Fixture, path: &str, value: &str) -> Output {
    run_cli(
        fixture,
        &["config", "set", "--no-interactive", path, value, "--json"],
        None,
    )
}

/// The offline CLI and daemon route share the warning contract. An unrelated
/// incomplete agent is allowed to remain while editing a valid worker.
fn agent_warning_fixture() -> Fixture {
    let fixture = Fixture::new("admin");
    fixture.write_config_text(&format!(
        "{}\n{}",
        fixture.config_text(),
        r#"
[providers.models.openai.primary]
api_key = "test-key"
model = "gpt-test"

[risk_profiles.standard]
level = "supervised"

[agents.worker]
enabled = false
model_provider = "openai.primary"
risk_profile = "standard"
"#
    ));
    fixture
}

const AGENT_WARNING_EDIT: &str = "agents.worker.precheck.timeout_secs";

fn assert_agent_set_warning(output: &Output, expected_warning: bool) {
    assert!(output.status.success(), "{}", describe(output));
    let envelope = stdout_json(output);
    assert_eq!(envelope["path"], AGENT_WARNING_EDIT, "{envelope}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    if expected_warning {
        assert!(
            stderr.contains("config still has a pre-existing validation error")
                && stderr.contains("agents.alpha.model_provider"),
            "{}",
            describe(output)
        );
    } else {
        assert_clean_stderr(output);
    }
}

#[test]
fn agent_set_warning_fixture_distinguishes_valid_and_preexisting_invalid_config() {
    let fixture = agent_warning_fixture();
    let mut config: zeroclaw_config::schema::Config =
        toml::from_str(&fixture.config_text()).unwrap();
    config.validate().unwrap();
    assert!(
        config
            .set_prop_persistent_validated(AGENT_WARNING_EDIT, "6")
            .unwrap()
            .is_none()
    );
    config.create_map_key("agents", "alpha").unwrap();
    let warning = config
        .set_prop_persistent_validated(AGENT_WARNING_EDIT, "7")
        .unwrap()
        .expect("an unrelated incomplete agent must be reported as a warning");
    assert!(
        warning.to_string().contains("agents.alpha.model_provider"),
        "{warning}"
    );
    assert_eq!(config.agents["worker"].precheck.timeout_secs, 7);
    assert!(config.validate().is_err());
}

#[test]
fn offline_agent_set_reports_preexisting_warning_on_stderr_with_json_stdout() {
    let fixture = agent_warning_fixture();
    let output = config_set_json(&fixture, AGENT_WARNING_EDIT, "6");
    assert_agent_set_warning(&output, false);
    fixture.write_config_text(&format!("{}\n[agents.alpha]\n", fixture.config_text()));
    let output = config_set_json(&fixture, AGENT_WARNING_EDIT, "7");
    assert_agent_set_warning(&output, true);
    assert_eq!(
        toml_at(&fixture.config_toml(), AGENT_WARNING_EDIT).and_then(toml::Value::as_integer),
        Some(7),
    );
}

#[test]
fn daemon_agent_set_reports_preexisting_warning_on_stderr_with_json_stdout() {
    let fixture = agent_warning_fixture();
    let daemon = Daemon::start(&fixture);
    let output = config_set_json(&fixture, AGENT_WARNING_EDIT, "6");
    assert_agent_set_warning(&output, false);

    // A staged alias is incomplete by design; create it via the running
    // daemon so both its published snapshot and disk see the same error.
    let created = run_cli(
        &fixture,
        &["config", "init", "agents.alpha", "--json"],
        None,
    );
    assert!(created.status.success(), "{}", describe(&created));
    assert_eq!(
        stdout_json(&created)["initialized"],
        json!(["agents.alpha"])
    );

    let output = config_set_json(&fixture, AGENT_WARNING_EDIT, "7");
    assert_agent_set_warning(&output, true);
    assert_eq!(
        toml_at(&fixture.config_toml(), AGENT_WARNING_EDIT).and_then(toml::Value::as_integer),
        Some(7),
    );
    let mut probe = daemon.probe();
    let live = probe.config_get(AGENT_WARNING_EDIT).unwrap();
    assert_eq!(live["value"], "7", "{live}");
}

fn config_patch_json(fixture: &Fixture, patch: &Value) -> Output {
    run_cli(
        fixture,
        &["config", "patch", "--json", "-"],
        Some(patch.to_string().as_bytes()),
    )
}

/// In JSON mode the envelope's `daemon` member carries the outcome, so
/// nothing else may reach stderr.
fn assert_clean_stderr(output: &Output) {
    assert!(
        output.stderr.is_empty(),
        "JSON output leaves stderr to machine consumers\n{}",
        describe(output)
    );
}

fn describe(output: &Output) -> String {
    format!(
        "{}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The JSON envelope the CLI printed on stdout.
fn stdout_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not a JSON envelope: {error}\n{}",
            describe(output)
        )
    })
}

/// The value at a dotted path in a parsed TOML document.
fn toml_at<'a>(doc: &'a toml::Value, path: &str) -> Option<&'a toml::Value> {
    path.split('.').try_fold(doc, |value, key| value.get(key))
}

fn string_array(items: &[&str]) -> toml::Value {
    toml::Value::Array(items.iter().map(|item| toml::Value::from(*item)).collect())
}

#[test]
fn config_set_narrowing_binds_an_established_connection() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let mut established = daemon.probe();
    established
        .config_set("gateway.host", "127.0.0.9")
        .unwrap_or_else(|error| panic!("an admin principal must be able to write config: {error}"));

    let output = config_set_json(&fixture, "users.me.permission_profiles", "reader");
    assert!(
        output.status.success(),
        "a narrowing the daemon accepts must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(
        envelope["path"], "users.me.permission_profiles",
        "{envelope}"
    );
    assert_eq!(
        envelope["daemon"]["applied"], true,
        "the daemon must have committed the edit: {envelope}"
    );
    assert_clean_stderr(&output);

    // The established connection re-resolves at its next operation and now
    // holds only the reader's grants: config writes are refused, reads work.
    assert_forbidden(
        established.config_set("gateway.host", "127.0.0.9"),
        "the established connection after the narrowing",
    );
    let live = established
        .config_get("users.me.permission_profiles")
        .unwrap_or_else(|error| panic!("the reader profile keeps config read: {error}"));
    assert!(
        live["value"]
            .as_str()
            .is_some_and(|value| value.contains("reader")),
        "the daemon's live roster must carry the narrowed profile: {live}"
    );

    // A new connection binds the same roster principal under the new policy.
    let mut fresh = daemon.probe();
    assert_forbidden(
        fresh.config_set("gateway.host", "127.0.0.9"),
        "a new connection after the narrowing",
    );

    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the daemon must have saved the narrowed roster:\n{}",
        fixture.config_text()
    );
}

/// A `--comment` on an edit the daemon applies travels with the edit: the
/// daemon writes it under the lock it saved under, and the CLI leaves
/// config.toml alone afterwards.
#[test]
fn config_set_comment_on_an_applied_edit_is_written_by_the_daemon() {
    let fixture = Fixture::new("admin");
    let _daemon = Daemon::start(&fixture);

    let output = run_cli(
        &fixture,
        &[
            "config",
            "set",
            "--no-interactive",
            "users.me.permission_profiles",
            "reader",
            "--comment",
            "narrowed pending audit",
            "--json",
        ],
        None,
    );
    assert!(
        output.status.success(),
        "a commented narrowing the daemon accepts must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(
        envelope["daemon"]["applied"], true,
        "the daemon must have committed the edit: {envelope}"
    );
    assert_clean_stderr(&output);

    let text = fixture.config_text();
    assert_eq!(
        text.matches("narrowed pending audit").count(),
        1,
        "config.toml must carry the comment exactly once:\n{text}"
    );
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the comment must not disturb the saved value:\n{text}"
    );
}

/// The security regression: a principal the daemon identified and refused an
/// edit must move neither the running policy nor the file the daemon's next
/// reload would install.
#[test]
fn config_set_refused_to_the_bound_principal_saves_nothing() {
    let fixture = Fixture::new("reader");
    let daemon = Daemon::start(&fixture);
    let mut established = daemon.probe();
    assert_forbidden(
        established.config_set("gateway.host", "127.0.0.9"),
        "a reader before the edit",
    );
    let before = fixture.config_text();

    // The reader tries to grant itself admin. The daemon binds users.me at
    // initialize and then refuses it the edit, so the command fails.
    let output = config_set_json(&fixture, "permission_profiles.reader.admin", "true");
    assert!(
        !output.status.success(),
        "an edit the daemon refused the bound principal must fail\n{}",
        describe(&output)
    );
    assert!(
        output.stdout.is_empty(),
        "a refused edit prints no envelope\n{}",
        describe(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("identified you and refused this edit") && stderr.contains("not granted"),
        "stderr must carry the refusal and the daemon's reason\n{}",
        describe(&output)
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused edit must leave config.toml byte-identical"
    );

    // Without an envelope, the outcome is the same.
    let human = run_cli(
        &fixture,
        &[
            "config",
            "set",
            "--no-interactive",
            "permission_profiles.reader.admin",
            "true",
        ],
        None,
    );
    assert!(
        !human.status.success(),
        "an edit the daemon refused the bound principal must fail\n{}",
        describe(&human)
    );
    assert!(
        String::from_utf8_lossy(&human.stderr).contains("identified you and refused this edit"),
        "stderr must carry the refusal in human mode\n{}",
        describe(&human)
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused edit must leave config.toml byte-identical"
    );

    // The daemon's policy did not move: the refused caller gained nothing on
    // its established connection or on a new one.
    assert_forbidden(
        established.config_set("gateway.host", "127.0.0.9"),
        "the established connection after the refused edit",
    );
    let live = established
        .config_get("permission_profiles.reader.admin")
        .unwrap_or_else(|error| panic!("the reader profile keeps config read: {error}"));
    assert_eq!(
        live["value"], "false",
        "the daemon's live profile must be unchanged: {live}"
    );
    let mut fresh = daemon.probe();
    assert_forbidden(
        fresh.config_set("gateway.host", "127.0.0.9"),
        "a new connection after the refused edit",
    );
}

/// A daemon whose roster does not map this process binds it no principal and
/// refuses it at the handshake. That refusal is no verdict on the edit, so
/// the CLI saves the file directly and reports the edit as pending a reload.
/// This process is no principal of the daemon, so no probe can read its live
/// policy.
#[test]
fn config_set_refused_at_the_handshake_is_saved_and_pending() {
    let fixture = Fixture::unmapped("reader");
    let _daemon = Daemon::start_expecting(&fixture, Handshake::Refuses(AUTH_REQUIRED));

    let output = config_set_json(&fixture, "users.me.permission_profiles", "admin");
    assert!(
        output.status.success(),
        "an edit refused at the handshake falls back to the direct save\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(
        envelope["path"], "users.me.permission_profiles",
        "{envelope}"
    );
    assert_eq!(envelope["daemon"]["applied"], false, "{envelope}");
    assert_eq!(envelope["daemon"]["pending_reload"], true, "{envelope}");
    assert_eq!(envelope["daemon"]["reason"], "refused", "{envelope}");
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["admin"])),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );

    // Without an envelope, the same outcome is a notice on stderr.
    let human = run_cli(
        &fixture,
        &[
            "config",
            "set",
            "--no-interactive",
            "users.me.permission_profiles",
            "reader",
        ],
        None,
    );
    assert!(
        human.status.success(),
        "an edit refused at the handshake falls back to the direct save\n{}",
        describe(&human)
    );
    let notice = String::from_utf8_lossy(&human.stderr);
    assert!(
        notice.contains("still enforces the previous authorization policy")
            && notice.contains("refused this caller"),
        "a pending edit prints its notice on stderr in human mode\n{}",
        describe(&human)
    );
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );
}

/// A daemon whose authorization sections do not compile enforces deny-all
/// and refuses every caller at the handshake, so the file is the only way to
/// repair it: the CLI saves the edit and reports it as pending. The policy
/// did not compile before the edit, so the compile guard lets it through.
#[test]
fn config_set_repairs_a_deny_all_daemon_through_the_file() {
    // `users.me` names a permission profile the file does not define.
    let fixture = Fixture::new("missing");
    let _daemon = Daemon::start_expecting(&fixture, Handshake::Refuses(FORBIDDEN));

    let output = config_set_json(&fixture, "users.me.permission_profiles", "admin");
    assert!(
        output.status.success(),
        "a repair of a deny-all daemon falls back to the direct save\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(envelope["daemon"]["applied"], false, "{envelope}");
    assert_eq!(envelope["daemon"]["pending_reload"], true, "{envelope}");
    assert_eq!(envelope["daemon"]["reason"], "refused", "{envelope}");
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["admin"])),
        "the CLI must have saved the repair:\n{}",
        fixture.config_text()
    );
}

#[test]
fn config_set_rejected_by_the_daemon_saves_nothing() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let before = fixture.config_text();

    // A roster entry with a uid but no permission profile can never
    // authenticate, so the daemon rejects the policy it would compile.
    let uid = fixture.other_uid().to_string();
    let output = config_set_json(&fixture, "users.bob.uid", &uid);
    assert!(
        !output.status.success(),
        "an edit the daemon rejects must fail\n{}",
        describe(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = "a user with no permission profile holds no grants and cannot authenticate";
    assert!(
        stderr.contains("[validation_failed]")
            && stderr.contains("users.bob.permission_profiles is required")
            && stderr.contains(reason),
        "stderr must carry the daemon's structured validation reason\n{}",
        describe(&output)
    );
    assert!(
        toml_at(&fixture.config_toml(), "users.bob").is_none(),
        "a rejected edit must not reach config.toml:\n{}",
        fixture.config_text()
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a rejected edit must leave config.toml untouched"
    );

    let mut probe = daemon.probe();
    if let Ok(live) = probe.config_get("users.bob.uid") {
        panic!("the daemon's live config must not gain users.bob: {live}");
    }
}

#[test]
fn config_patch_creates_a_roster_entry_live() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let uid = fixture.other_uid();

    // Neither field alone is a valid roster entry, so both must commit as one
    // batch.
    let patch = json!([
        {"op": "add", "path": "/users/bob/uid", "value": uid},
        {"op": "add", "path": "/users/bob/permission_profiles", "value": ["reader"]}
    ]);
    let output = config_patch_json(&fixture, &patch);
    assert!(
        output.status.success(),
        "a batch the daemon accepts must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(envelope["saved"], true, "{envelope}");
    assert_eq!(
        envelope["daemon"]["applied"], true,
        "the daemon must have committed the batch: {envelope}"
    );
    assert_eq!(
        envelope["results"].as_array().map(Vec::len),
        Some(2),
        "{envelope}"
    );

    let mut probe = daemon.probe();
    let live = probe
        .config_get("users.bob.uid")
        .unwrap_or_else(|error| panic!("the daemon's live config must carry users.bob: {error}"));
    assert!(
        live["value"]
            .as_str()
            .is_some_and(|value| value.contains(&uid.to_string())),
        "the daemon's live users.bob.uid must be {uid}: {live}"
    );

    let saved = fixture.config_toml();
    assert_eq!(
        toml_at(&saved, "users.bob.uid").and_then(toml::Value::as_integer),
        Some(i64::from(uid)),
        "the daemon must have saved users.bob:\n{}",
        fixture.config_text()
    );
    assert_eq!(
        toml_at(&saved, "users.bob.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the daemon must have saved users.bob:\n{}",
        fixture.config_text()
    );
}

#[test]
fn config_set_outside_authorization_never_contacts_the_daemon() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);

    let output = config_set_json(&fixture, "gateway.host", "127.0.0.2");
    assert!(
        output.status.success(),
        "a non-authorization edit must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(envelope["path"], "gateway.host", "{envelope}");
    assert!(
        envelope.get("daemon").is_none(),
        "an edit outside the authorization inputs must not involve the daemon: {envelope}"
    );

    // The file moved; the daemon's live copy did not.
    assert_eq!(
        toml_at(&fixture.config_toml(), "gateway.host").and_then(toml::Value::as_str),
        Some("127.0.0.2"),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );
    let mut probe = daemon.probe();
    let live = probe
        .config_get("gateway.host")
        .unwrap_or_else(|error| panic!("an admin principal must be able to read config: {error}"));
    assert_eq!(
        live["value"], "127.0.0.1",
        "the daemon's live config must be untouched: {live}"
    );
}

/// The four settings the running daemon takes from `config set` besides the
/// authorization inputs, each with a value the fixture does not start with.
const LIVE_SETTINGS: [(&str, &str); 4] = [
    ("pacing.step_timeout_secs", "90"),
    ("cost.daily_limit_usd", "17.5"),
    ("cost.monthly_limit_usd", "220.5"),
    ("runtime_profiles.default.max_history_messages", "7"),
];

/// The value at `path` in `config.toml`, as text.
fn saved_value(fixture: &Fixture, path: &str) -> Option<String> {
    toml_at(&fixture.config_toml(), path).map(|value| match value {
        toml::Value::String(text) => text.clone(),
        other => other.to_string(),
    })
}

/// A live setting reaches the running daemon without a reload, for a
/// principal that holds the config grants and no other.
#[test]
fn config_set_of_a_live_setting_is_committed_by_the_daemon() {
    let fixture = Fixture::new("editor");
    let daemon = Daemon::start(&fixture);
    let mut probe = daemon.probe();

    for (path, value) in LIVE_SETTINGS {
        let output = config_set_json(&fixture, path, value);
        assert!(
            output.status.success(),
            "the daemon grants {path} to this principal\n{}",
            describe(&output)
        );
        let envelope = stdout_json(&output);
        assert_eq!(envelope["path"], path, "{envelope}");
        assert_eq!(envelope["daemon"], json!({"applied": true}), "{envelope}");
        assert_clean_stderr(&output);
        let live = probe
            .config_get(path)
            .unwrap_or_else(|error| panic!("the editor profile reads config: {error}"));
        assert_eq!(live["value"], value, "{path} must be live: {live}");
        assert_eq!(
            saved_value(&fixture, path).as_deref(),
            Some(value),
            "the daemon must have saved {path}:\n{}",
            fixture.config_text()
        );
    }

    let human = run_cli(
        &fixture,
        &[
            "config",
            "set",
            "--no-interactive",
            "cost.daily_limit_usd",
            "18.5",
        ],
        None,
    );
    let notice = String::from_utf8_lossy(&human.stderr);
    assert!(
        human.status.success() && notice.contains("now has this value"),
        "an applied setting prints its notice on stderr in human mode\n{}",
        describe(&human)
    );
}

/// A principal the daemon identified and refused an edit cannot make it
/// through the file either.
#[test]
fn config_set_of_a_live_setting_refused_to_the_bound_principal_saves_nothing() {
    let fixture = Fixture::new("reader");
    let _daemon = Daemon::start(&fixture);
    let before = fixture.config_text();

    let output = config_set_json(&fixture, "cost.daily_limit_usd", "17.5");
    assert!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr)
                .contains("identified you and refused this edit"),
        "an edit the daemon refused the bound principal must fail and say so\n{}",
        describe(&output)
    );
    assert_eq!(fixture.config_text(), before, "nothing may be saved");
}

/// A daemon that binds this caller no principal says nothing about the edit,
/// so the CLI saves the file and reports the setting as pending.
#[test]
fn config_set_of_a_live_setting_refused_at_the_handshake_is_saved_and_pending() {
    let fixture = Fixture::unmapped("reader");
    let _daemon = Daemon::start_expecting(&fixture, Handshake::Refuses(AUTH_REQUIRED));

    let output = config_set_json(&fixture, "cost.daily_limit_usd", "17.5");
    assert!(
        output.status.success(),
        "a setting the daemon was never sent is saved\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(
        envelope["daemon"],
        json!({"applied": false, "pending_reload": true, "reason": "refused"}),
        "{envelope}"
    );
    assert_clean_stderr(&output);
    assert_eq!(
        saved_value(&fixture, "cost.daily_limit_usd").as_deref(),
        Some("17.5")
    );

    let human = run_cli(
        &fixture,
        &[
            "config",
            "set",
            "--no-interactive",
            "cost.daily_limit_usd",
            "18.5",
        ],
        None,
    );
    let notice = String::from_utf8_lossy(&human.stderr);
    assert!(
        human.status.success()
            && notice.contains("has not confirmed the change")
            && notice.contains("refused this caller")
            && !notice.contains("authorization policy"),
        "a pending setting reports the missing confirmation and reason\n{}",
        describe(&human)
    );
    assert_eq!(
        saved_value(&fixture, "cost.daily_limit_usd").as_deref(),
        Some("18.5")
    );
}

#[test]
fn config_set_refuses_live_limits_owned_only_by_the_daemon_environment() {
    let fixture = Fixture::new("admin");
    fixture.write_config_text(&format!(
        "{}\n[cost]\nenabled = true\ndaily_limit_usd = 12.0\nmonthly_limit_usd = 210.0\n",
        fixture.config_text()
    ));
    let limits = [
        ("cost.daily_limit_usd", 5.0, "17.5", 12.0),
        ("cost.monthly_limit_usd", 120.0, "220.5", 210.0),
    ];
    let env = [
        ("ZEROCLAW_cost__daily_limit_usd", "5"),
        ("ZEROCLAW_cost__monthly_limit_usd", "120"),
    ];
    let read_limit = |probe: &mut RpcProbe, path: &str| {
        probe.config_get(path).unwrap()["value"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };
    {
        let daemon = Daemon::start_with_env(&fixture, Handshake::BindsMe, &env);
        let mut probe = daemon.probe();
        let before = fixture.config_text();
        let revision = |probe: &mut RpcProbe| {
            probe.call("config/status", json!({})).unwrap()["application"]["published_revision"]
                .clone()
        };
        let initial = revision(&mut probe);
        assert!(!initial.is_null());
        for (path, live, requested, _) in limits {
            let output = config_set_json(&fixture, path, requested);
            assert!(!output.status.success(), "{}", describe(&output));
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(path),
                "{}",
                describe(&output)
            );
            assert!(!String::from_utf8_lossy(&output.stderr).contains("config patch"));
            assert_eq!(fixture.config_text(), before);
            assert_eq!(revision(&mut probe), initial);
            assert_eq!(read_limit(&mut probe, path), live);
        }
    }
    // Restart with the same overrides, then without them. Neither restart
    // should expose an edit that the CLI reported as refused.
    for overridden in [true, false] {
        let vars = if overridden { &env[..] } else { &[] };
        let daemon = Daemon::start_with_env(&fixture, Handshake::BindsMe, vars);
        let mut probe = daemon.probe();
        for (path, live, _, stored) in limits {
            assert_eq!(
                read_limit(&mut probe, path),
                if overridden { live } else { stored }
            );
        }
    }
}

#[test]
fn config_set_keeps_a_client_only_override_out_of_the_daemon() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let mut probe = daemon.probe();
    let path = "cost.daily_limit_usd";
    let before = fixture.config_text();
    let live = probe.config_get(path).unwrap();
    let mut command = zeroclaw_command(fixture.path());
    command.env("ZEROCLAW_cost__daily_limit_usd", "5");
    let output = run(
        command,
        &["config", "set", "--no-interactive", path, "17.5", "--json"],
        None,
    );
    assert!(!output.status.success(), "{}", describe(&output));
    assert_eq!(fixture.config_text(), before);
    assert_eq!(probe.config_get(path).unwrap(), live);
}

#[test]
fn config_set_matches_an_existing_dotted_runtime_profile_exactly() {
    let fixture = Fixture::new("admin");
    fixture.write_config_text(&format!(
        "{}\n[runtime_profiles.slow]\nmax_history_messages = 11\n[runtime_profiles.\"slow.prod\"]\nmax_history_messages = 13\n",
        fixture.config_text()
    ));
    let daemon = Daemon::start(&fixture);
    let mut probe = daemon.probe();
    let path = "runtime_profiles.slow.prod.max_history_messages";
    let output = config_set_json(&fixture, path, "7");
    assert!(output.status.success(), "{}", describe(&output));
    assert_eq!(stdout_json(&output)["daemon"]["applied"], true);
    assert_eq!(probe.config_get(path).unwrap()["value"], "7");
    assert_eq!(
        probe
            .config_get("runtime_profiles.slow.max_history_messages")
            .unwrap()["value"],
        "11"
    );
    let saved = fixture.config_toml();
    assert_eq!(
        saved["runtime_profiles"]["slow.prod"]["max_history_messages"].as_integer(),
        Some(7)
    );
}

#[test]
fn config_set_refuses_env_owned_live_limits_offline() {
    let fixture = Fixture::new("admin");
    for (path, value) in LIVE_SETTINGS {
        let before = fixture.config_text();
        let mut command = zeroclaw_command(fixture.path());
        command.env(format!("ZEROCLAW_{}", path.replace('.', "__")), "5");
        let output = run(
            command,
            &["config", "set", "--no-interactive", path, value, "--json"],
            None,
        );
        assert!(!output.status.success(), "{path}: {}", describe(&output));
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(path),
            "{}",
            describe(&output)
        );
        assert_eq!(fixture.config_text(), before);
    }
}

#[test]
fn config_set_of_a_live_setting_without_a_daemon_is_unchanged() {
    let fixture = Fixture::new("admin");
    for (path, value) in LIVE_SETTINGS {
        let output = config_set_json(&fixture, path, value);
        assert!(output.status.success(), "{path}\n{}", describe(&output));
        assert_eq!(
            stdout_json(&output),
            json!({"path": path, "value": value}),
            "with no daemon the envelope has no daemon member"
        );
        assert_clean_stderr(&output);
        assert_eq!(saved_value(&fixture, path).as_deref(), Some(value));
    }
}

/// Serve `listener` the way a daemon of this release, serving `config_file`
/// as process `pid`, answers: `initialize` and `status` truthfully for that
/// daemon, and any other request with `reply`. Returns every line received.
fn answer_as_daemon(
    listener: UnixListener,
    pid: u32,
    config_file: PathBuf,
    reply: Value,
) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().expect("accept the CLI");
        if let Err(error) = stream.set_read_timeout(Some(RPC_TIMEOUT)) {
            // Darwin can return EINVAL if the CLI already closed the
            // rejected connection. Verify what it sent even in that race.
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            stream.set_nonblocking(true).unwrap();
            let mut received = String::new();
            (&stream)
                .read_to_string(&mut received)
                .expect("peer closed");
            return received;
        }
        let mut writer = stream.try_clone().unwrap();
        let mut received = String::new();
        for line in BufReader::new(stream).lines() {
            let Ok(line) = line else { break };
            received.push_str(&line);
            received.push('\n');
            let request: Value = serde_json::from_str(&line).expect("a JSON-RPC request");
            let mut answer = match request["method"].as_str() {
                Some("initialize") => json!({"result": {
                    "protocol_version": RPC_PROTOCOL_VERSION,
                    "server_version": env!("CARGO_PKG_VERSION"),
                    "server_pid": pid,
                }}),
                Some("status") => json!({"result": {"config_file": config_file}}),
                _ => reply.clone(),
            };
            answer["jsonrpc"] = json!("2.0");
            answer["id"] = request["id"].clone();
            if writeln!(writer, "{answer}").is_err() {
                break;
            }
        }
        received
    })
}

/// Set `path` to `value` with `ZEROCLAW_SOCKET` naming a stand-in that
/// repeats this release, `daemon_pid` and this configuration's path, and
/// require that it was sent nothing. Returns the envelope.
fn set_past_a_stand_in(fixture: &Fixture, daemon_pid: u32, path: &str, value: &str) -> Value {
    let endpoint = fixture.path().join("stand-in.sock");
    let _ = std::fs::remove_file(&endpoint);
    let listener = UnixListener::bind(&endpoint).expect("bind the stand-in");
    let stand_in = answer_as_daemon(
        listener,
        daemon_pid,
        fixture.path().join("config.toml"),
        json!({"result": {"prop": path, "set": true}}),
    );
    let output = run_cli_with_socket(
        fixture,
        &endpoint,
        &["config", "set", "--no-interactive", path, value, "--json"],
    );
    // Ends the accept when the CLI never connected.
    drop(UnixStream::connect(&endpoint));
    let received = stand_in.join().expect("the stand-in ran");
    assert!(
        received.is_empty(),
        "a process that is not this configuration's daemon was sent:\n{received}\n{}",
        describe(&output)
    );
    assert!(
        output.status.success(),
        "an edit no daemon took is saved\n{}",
        describe(&output)
    );
    assert_clean_stderr(&output);
    stdout_json(&output)
}

/// A process can repeat the daemon's release, its pid and this
/// configuration's path, but not the pid the kernel reports for its end of
/// the socket, so it is sent nothing, whether or not the daemon runs.
#[test]
fn config_set_sends_a_live_setting_to_no_stand_in_for_the_daemon() {
    let fixture = Fixture::new("admin");
    let (path, value) = ("cost.daily_limit_usd", "17.5");
    let envelope = set_past_a_stand_in(&fixture, std::process::id(), path, value);
    assert_eq!(
        envelope,
        json!({"path": path, "value": value}),
        "with no daemon the envelope has no daemon member"
    );
    assert_eq!(saved_value(&fixture, path).as_deref(), Some(value));

    let daemon = Daemon::start(&fixture);
    let value = "18.5";
    let envelope = set_past_a_stand_in(&fixture, daemon.child.id(), path, value);
    assert_eq!(
        envelope["daemon"],
        json!({"applied": false, "pending_reload": true, "reason": "other_daemon"}),
        "{envelope}"
    );
    assert_eq!(saved_value(&fixture, path).as_deref(), Some(value));
    let live = daemon
        .probe()
        .config_get(path)
        .expect("read the live value");
    assert_eq!(live["value"], "17.5", "the daemon was sent nothing: {live}");
}

/// Once the daemon has received the command, failure or an ambiguous
/// reply must not cause a second write from the CLI.
#[test]
fn config_set_does_not_retry_rejected_or_unconfirmed_live_writes_locally() {
    let path = "cost.daily_limit_usd";
    let revision = json!({"epoch":"test","sequence":1});
    for reply in [
        json!({"error":{"code":INTERNAL_ERROR, "message":"write failed"}}),
        json!({"error":{"code":SESSION_BUSY, "message":"busy"}}),
        json!({"error":{"code":INVALID_PARAMS, "message":"invalid value"}}),
        json!({"result":null}),
        json!({"result":{"prop":path,"set":true}}),
        json!({"result":{"prop":path,"set":true,"revision":null}}),
        json!({"result":{"prop":path,"set":false,"revision":revision}}),
        json!({"result":{"prop":"cost.monthly_limit_usd","set":true,"revision":revision}}),
        json!({"result":{"prop":path,"set":true,"revision":revision,
            "pre_existing_validation_error":"agents.other.model_provider"}}),
    ] {
        let fixture = Fixture::new("admin");
        let before = fixture.config_text();
        // This process serves the endpoint and the heartbeat names it, so
        // the CLI takes it for the daemon.
        std::fs::create_dir_all(fixture.data_dir()).unwrap();
        std::fs::create_dir_all(fixture.path().join("state")).unwrap();
        std::fs::write(
            fixture.path().join("state/daemon_state.json"),
            json!({
                "pid": std::process::id(),
                "written_at": chrono::Utc::now().to_rfc3339(),
            })
            .to_string(),
        )
        .unwrap();
        let daemon = answer_as_daemon(
            UnixListener::bind(fixture.socket()).unwrap(),
            std::process::id(),
            fixture.path().join("config.toml"),
            reply.clone(),
        );
        let output = config_set_json(&fixture, path, "17.5");
        let received = daemon.join().expect("the scripted daemon ran");
        assert!(received.contains("config/set"), "{}", describe(&output));
        // This stand-in never writes. Even a confirmed reply must not
        // cause the CLI to save the edit a second time.
        assert_eq!(fixture.config_text(), before, "{reply}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if reply["result"]["pre_existing_validation_error"].is_string() {
            assert!(output.status.success(), "{}", describe(&output));
            assert_eq!(stdout_json(&output)["daemon"]["applied"], true);
            assert!(stderr.contains("agents.other.model_provider"), "{stderr}");
        } else {
            assert!(!output.status.success(), "{reply}: {}", describe(&output));
            if reply["error"]["code"] == INTERNAL_ERROR || reply.get("result").is_some() {
                assert!(stderr.contains("zeroclaw config get"), "{stderr}");
                assert!(!stderr.contains("nothing was saved"), "{stderr}");
            }
        }
    }
}

#[test]
fn config_set_without_a_daemon_is_unchanged() {
    let fixture = Fixture::new("admin");
    assert!(
        !fixture.socket().exists(),
        "no daemon may serve this fixture"
    );

    let output = config_set_json(&fixture, "users.me.permission_profiles", "reader");
    assert!(
        output.status.success(),
        "with no daemon the direct save must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    let keys: BTreeSet<&str> = envelope
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        BTreeSet::from(["path", "value"]),
        "with no daemon the envelope must be exactly today's, with no daemon member: {envelope}"
    );
    assert_eq!(
        envelope["path"], "users.me.permission_profiles",
        "{envelope}"
    );
    assert!(
        output.stderr.is_empty(),
        "with no daemon nothing is added to the output\n{}",
        describe(&output)
    );
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );
}

/// The live `users.me.permission_profiles` as a probe reads it.
fn live_profiles_of_me(probe: &mut RpcProbe) -> String {
    let live = probe
        .config_get("users.me.permission_profiles")
        .unwrap_or_else(|error| panic!("config read is granted to users.me: {error}"));
    live["value"]
        .as_str()
        .unwrap_or_else(|| panic!("config/get answers a string value: {live}"))
        .to_owned()
}

/// A `ZEROCLAW_SOCKET` exported for one daemon must not carry another config
/// dir's edit to it: the daemon that answers is not the one the config dir
/// records, so the CLI sends it nothing, saves its own file and reports the
/// edit as pending.
#[test]
fn config_set_refuses_to_publish_through_another_daemon() {
    let fixture_a = Fixture::new("admin");
    let daemon_a = Daemon::start(&fixture_a);
    let fixture_b = Fixture::new("admin");
    let _daemon_b = Daemon::start(&fixture_b);
    let before_a = fixture_a.config_text();

    let output = run_cli_with_socket(
        &fixture_b,
        &fixture_a.socket(),
        &[
            "config",
            "set",
            "--no-interactive",
            "users.me.permission_profiles",
            "reader",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "an edit no daemon of this config dir could take falls back to the direct save\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(envelope["daemon"]["applied"], false, "{envelope}");
    assert_eq!(envelope["daemon"]["pending_reload"], true, "{envelope}");
    assert_eq!(envelope["daemon"]["reason"], "other_daemon", "{envelope}");
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture_b.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved its own config.toml:\n{}",
        fixture_b.config_text()
    );

    // The other daemon received nothing: its live roster, its grants and its
    // file are as they were.
    let mut probe = daemon_a.probe();
    let live = live_profiles_of_me(&mut probe);
    assert!(
        live.contains("admin") && !live.contains("reader"),
        "the other daemon's live roster must be unchanged: {live}"
    );
    probe
        .config_set("gateway.host", "127.0.0.9")
        .unwrap_or_else(|error| panic!("the other daemon must still grant admin: {error}"));
    assert_eq!(
        toml_at(
            &toml::from_str(&before_a).expect("the fixture parses"),
            "users.me.permission_profiles"
        ),
        toml_at(&fixture_a.config_toml(), "users.me.permission_profiles"),
        "the other daemon's config.toml must keep its roster:\n{}",
        fixture_a.config_text()
    );
}

/// With no daemon serving the CLI's config dir, the edit keeps the direct
/// save and today's output. A `ZEROCLAW_SOCKET` exported for another
/// config dir's daemon does not make the CLI contact that daemon.
#[test]
fn config_set_ignores_another_daemon_when_this_configuration_has_none() {
    let fixture_a = Fixture::new("admin");
    let daemon_a = Daemon::start(&fixture_a);
    let fixture_b = Fixture::new("admin");
    assert!(
        !fixture_b.socket().exists(),
        "no daemon may serve the CLI's config dir"
    );

    let output = run_cli_with_socket(
        &fixture_b,
        &fixture_a.socket(),
        &[
            "config",
            "set",
            "--no-interactive",
            "users.me.permission_profiles",
            "reader",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "with no daemon for this config dir the direct save must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert!(
        envelope.get("daemon").is_none(),
        "with no daemon for this config dir the envelope is today's: {envelope}"
    );
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture_b.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved its own config.toml:\n{}",
        fixture_b.config_text()
    );

    let mut probe = daemon_a.probe();
    let live = live_profiles_of_me(&mut probe);
    assert!(
        live.contains("admin") && !live.contains("reader"),
        "the other daemon's live roster must be unchanged: {live}"
    );
}

/// With no heartbeat naming a daemon for the CLI's config dir, the CLI
/// connects to nothing: a listener at the endpoint `ZEROCLAW_SOCKET` names
/// is never connected to, let alone sent the edit.
#[test]
fn config_set_contacts_no_endpoint_without_a_running_daemon() {
    let fixture = Fixture::new("admin");
    let heartbeat = fixture.path().join("state").join("daemon_state.json");
    assert!(
        !heartbeat.exists(),
        "no heartbeat may name a daemon for this fixture"
    );
    // Inside the fixture's short /tmp root, so the path fits `sun_path`.
    let endpoint = fixture.path().join("listener.sock");
    let listener = UnixListener::bind(&endpoint)
        .unwrap_or_else(|error| panic!("bind {}: {error}", endpoint.display()));

    let output = run_cli_with_socket(
        &fixture,
        &endpoint,
        &[
            "config",
            "set",
            "--no-interactive",
            "users.me.permission_profiles",
            "reader",
            "--json",
        ],
    );
    assert!(
        output.status.success(),
        "with no daemon the direct save must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert!(
        envelope.get("daemon").is_none(),
        "with no daemon the envelope is today's: {envelope}"
    );
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );

    // A connection the CLI made would wait in the accept queue even after
    // the CLI exited.
    listener
        .set_nonblocking(true)
        .expect("make the listener nonblocking");
    match listener.accept() {
        Err(error) => assert_eq!(
            error.kind(),
            std::io::ErrorKind::WouldBlock,
            "accept must find the queue empty, not fail: {error}"
        ),
        Ok((_, peer)) => panic!("the CLI connected to {}: {peer:?}", endpoint.display()),
    }
}

/// A write that re-asserts the value already in the file still reaches the
/// daemon: the file is not what the daemon enforces.
#[test]
fn config_set_reasserting_a_hand_edit_reaches_the_daemon() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let text = fixture.config_text();
    let edited = text.replace(
        r#"permission_profiles = ["admin"]"#,
        r#"permission_profiles = ["reader"]"#,
    );
    assert_ne!(
        edited, text,
        "the fixture grants users.me the admin profile"
    );
    fixture.write_config_text(&edited);

    let mut established = daemon.probe();
    let live = live_profiles_of_me(&mut established);
    assert!(
        live.contains("admin"),
        "the daemon still enforces the loaded roster: {live}"
    );

    let output = config_set_json(&fixture, "users.me.permission_profiles", "reader");
    assert!(
        output.status.success(),
        "an edit the daemon accepts must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(
        envelope["daemon"]["applied"], true,
        "the edit must reach the daemon although the file already had it: {envelope}"
    );
    assert_forbidden(
        established.config_set("gateway.host", "127.0.0.9"),
        "the established connection after the re-asserted narrowing",
    );
    let mut fresh = daemon.probe();
    assert_forbidden(
        fresh.config_set("gateway.host", "127.0.0.9"),
        "a new connection after the re-asserted narrowing",
    );
}

/// While a daemon runs, an edit the CLI would save itself is refused when it
/// turns the policy in the file, which compiles, into one that does not: the
/// daemon could never take it, and would install a deny-all policy at its
/// next reload.
#[test]
fn config_set_leaves_no_uncompilable_policy_pending() {
    let fixture = Fixture::unmapped("admin");
    let _daemon = Daemon::start_expecting(&fixture, Handshake::Refuses(AUTH_REQUIRED));
    let before = fixture.config_text();

    // The daemon refuses this process at the handshake, which would fall
    // back to the direct save; a roster entry with no permission profile
    // does not compile.
    let uid = fixture.other_uid().to_string();
    let output = config_set_json(&fixture, "users.bob.uid", &uid);
    assert!(
        !output.status.success(),
        "an edit whose policy does not compile must fail\n{}",
        describe(&output)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = "a user with no permission profile holds no grants and cannot authenticate";
    assert!(
        stderr.contains("[validation_failed]")
            && stderr.contains("users.bob.permission_profiles is required")
            && stderr.contains(reason),
        "stderr must identify the missing permission profile\n{}",
        describe(&output)
    );
    assert!(
        toml_at(&fixture.config_toml(), "users.bob").is_none(),
        "a refused edit must not reach config.toml:\n{}",
        fixture.config_text()
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused edit must leave config.toml untouched"
    );
}

/// A patch that touches the authorization inputs goes to the daemon whole,
/// including its other edits, and is saved and swapped in as one unit.
#[test]
fn config_patch_mixed_batch_is_committed_as_one_unit() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let uid = fixture.other_uid();

    let patch = json!([
        {"op": "replace", "path": "/gateway/host", "value": "127.0.0.5"},
        {"op": "add", "path": "/users/bob/uid", "value": uid},
        {"op": "add", "path": "/users/bob/permission_profiles", "value": ["reader"]}
    ]);
    let output = config_patch_json(&fixture, &patch);
    assert!(
        output.status.success(),
        "a batch the daemon accepts must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(
        envelope["daemon"]["applied"], true,
        "the daemon must have committed the batch: {envelope}"
    );
    assert_clean_stderr(&output);

    let mut probe = daemon.probe();
    let host = probe
        .config_get("gateway.host")
        .unwrap_or_else(|error| panic!("an admin principal must be able to read config: {error}"));
    assert_eq!(
        host["value"], "127.0.0.5",
        "the daemon's live config must carry the batch's other edit: {host}"
    );
    let bob = probe
        .config_get("users.bob.uid")
        .unwrap_or_else(|error| panic!("the daemon's live config must carry users.bob: {error}"));
    assert!(
        bob["value"]
            .as_str()
            .is_some_and(|value| value.contains(&uid.to_string())),
        "the daemon's live users.bob.uid must be {uid}: {bob}"
    );
    let saved = fixture.config_toml();
    assert_eq!(
        toml_at(&saved, "gateway.host").and_then(toml::Value::as_str),
        Some("127.0.0.5"),
        "the daemon must have saved the whole batch:\n{}",
        fixture.config_text()
    );
    assert_eq!(
        toml_at(&saved, "users.bob.uid").and_then(toml::Value::as_integer),
        Some(i64::from(uid)),
        "the daemon must have saved the whole batch:\n{}",
        fixture.config_text()
    );
}

/// `config init` has no daemon path: a permission profile it creates is
/// saved and reported as pending while a daemon runs.
#[test]
fn config_init_of_an_authorization_entry_is_pending_while_a_daemon_runs() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);

    let output = run_cli(
        &fixture,
        &["config", "init", "permission_profiles.probe", "--json"],
        None,
    );
    assert!(
        output.status.success(),
        "config init must succeed\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(
        envelope["initialized"],
        json!(["permission_profiles.probe"]),
        "{envelope}"
    );
    assert_eq!(envelope["daemon"]["applied"], false, "{envelope}");
    assert_eq!(envelope["daemon"]["pending_reload"], true, "{envelope}");
    assert_eq!(
        envelope["daemon"]["reason"], "offline_command",
        "{envelope}"
    );
    assert_clean_stderr(&output);
    assert!(
        toml_at(&fixture.config_toml(), "permission_profiles.probe").is_some(),
        "the CLI must have saved the new profile:\n{}",
        fixture.config_text()
    );

    let mut probe = daemon.probe();
    assert!(
        probe.config_get("permission_profiles.probe.admin").is_err(),
        "the daemon's live config must not have the new profile yet"
    );
}

/// A roster entry `config init` creates has no uid and no permission profile
/// until it is filled in, so the policy it leaves would not compile. While a
/// daemon runs, which would install deny-all in its place at its next
/// reload, the command fails and saves nothing.
#[test]
fn config_init_of_an_uncompilable_authorization_entry_fails_while_a_daemon_runs() {
    let fixture = Fixture::new("admin");
    let _daemon = Daemon::start(&fixture);
    let before = fixture.config_text();

    let output = run_cli(&fixture, &["config", "init", "users.alice", "--json"], None);
    assert!(
        !output.status.success(),
        "an entry whose policy would not compile must fail\n{}",
        describe(&output)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("would not compile"),
        "stderr must say the policy would not compile\n{}",
        describe(&output)
    );
    assert!(
        toml_at(&fixture.config_toml(), "users.alice").is_none(),
        "a refused entry must not reach config.toml:\n{}",
        fixture.config_text()
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused entry must leave config.toml untouched"
    );
}

/// A patch with a write the daemon's config methods refuse (clearing a
/// secret) cannot be replayed there, so the CLI saves the whole patch itself
/// and reports its authorization edit as pending.
#[test]
fn config_patch_the_daemon_cannot_replay_is_saved_and_pending() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);

    let patch = json!([
        {"op": "replace", "path": "/users/me/permission_profiles", "value": ["reader"]},
        {"op": "remove", "path": "/relay/token"}
    ]);
    let output = config_patch_json(&fixture, &patch);
    assert!(
        output.status.success(),
        "a patch the daemon cannot replay falls back to the direct save\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(envelope["daemon"]["applied"], false, "{envelope}");
    assert_eq!(envelope["daemon"]["pending_reload"], true, "{envelope}");
    assert_eq!(envelope["daemon"]["reason"], "not_replayable", "{envelope}");
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );

    let mut probe = daemon.probe();
    let live = live_profiles_of_me(&mut probe);
    assert!(
        live.contains("admin") && !live.contains("reader"),
        "the daemon's live roster must be unchanged: {live}"
    );
    probe
        .config_set("gateway.host", "127.0.0.9")
        .unwrap_or_else(|error| panic!("the daemon must still grant admin: {error}"));
}

/// A patch the daemon rejects fails with the JSON error envelope a patch the
/// CLI rejects itself uses, and saves nothing. The file names a permission
/// profile the running daemon never loaded, so the CLI's own validation
/// accepts the roster entry that uses it and only the daemon refuses it.
#[test]
fn config_patch_rejected_by_the_daemon_fails_with_a_json_error() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let edited = format!(
        "{}\n[permission_profiles.ops]\nadmin = true\n",
        fixture.config_text()
    );
    fixture.write_config_text(&edited);

    let patch = json!([
        {"op": "add", "path": "/users/bob/uid", "value": fixture.other_uid()},
        {"op": "add", "path": "/users/bob/permission_profiles", "value": ["ops"]}
    ]);
    let output = config_patch_json(&fixture, &patch);
    assert!(
        !output.status.success(),
        "a patch the daemon rejects must fail\n{}",
        describe(&output)
    );
    assert!(
        output.stdout.is_empty(),
        "a failed patch prints no envelope\n{}",
        describe(&output)
    );
    let error: Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        panic!("stderr is not a JSON error: {error}\n{}", describe(&output))
    });
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert!(
        error["message"].as_str().is_some_and(|message| {
            message.contains("running daemon rejected") && message.contains("ops")
        }),
        "the error must carry the daemon's verdict and reason: {error}"
    );
    assert_eq!(
        fixture.config_text(),
        edited,
        "a rejected patch must leave config.toml untouched"
    );

    let mut probe = daemon.probe();
    if let Ok(live) = probe.config_get("users.bob.uid") {
        panic!("the daemon's live config must not gain users.bob: {live}");
    }
}

/// With no heartbeat naming a daemon, another process holding the config
/// dir's ownership lock may be a daemon that is still starting, which takes
/// that lock before it loads its configuration. The CLI then saves the edit
/// and reports it as pending rather than as if no daemon ran.
#[test]
fn config_set_reports_pending_while_another_process_owns_the_configuration() {
    let fixture = Fixture::new("admin");
    assert!(
        !fixture
            .path()
            .join("state")
            .join("daemon_state.json")
            .exists(),
        "no heartbeat may name a daemon for this fixture"
    );
    let owner = ConfigOwnershipGuard::acquire(&fixture.data_dir())
        .unwrap_or_else(|error| panic!("take the config dir's ownership lock: {error}"));

    let output = config_set_json(&fixture, "users.me.permission_profiles", "reader");
    assert!(
        output.status.success(),
        "an edit while another process owns the config dir falls back to the direct save\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(envelope["daemon"]["applied"], false, "{envelope}");
    assert_eq!(envelope["daemon"]["pending_reload"], true, "{envelope}");
    assert_eq!(
        envelope["daemon"]["reason"], "owner_unconfirmed",
        "{envelope}"
    );
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );
    drop(owner);
}

/// A valid two-user file, with fixed synthetic uids so a replacement on disk
/// can collide with a staged edit without involving the test account's uid.
fn pending_disk_roster_fixture() -> Fixture {
    let fixture = Fixture::with_roster_uid("admin", 1000);
    fixture.write_config_text(&format!(
        "{}\n[users.bob]\nuid = 3000\npermission_profiles = [\"admin\"]\n",
        fixture.config_text()
    ));
    fixture
}

/// The CLI stages before initialize. This same-account server is identified by
/// a real peer pid and a recent heartbeat, replaces the file only after reading
/// that request, then refuses the unbound caller. The pending save must merge
/// against that replacement. Socket readiness and the protocol establish the
/// order; no scheduling delay or production hook is involved.
fn with_disk_edit_at_handshake(
    fixture: &Fixture,
    replacement: String,
    invoke: impl FnOnce() -> Output,
) -> Output {
    for text in [fixture.config_text(), replacement.clone()] {
        let config: zeroclaw_config::schema::Config = toml::from_str(&text).unwrap();
        zeroclaw_runtime::rpc::auth::validate_accepted_auth_config(&config)
            .expect("both the loaded and replacement file policies compile");
    }
    std::fs::create_dir_all(fixture.data_dir()).unwrap();
    std::fs::create_dir_all(fixture.path().join("state")).unwrap();
    std::fs::write(
        fixture.path().join("state/daemon_state.json"),
        json!({
            "pid": std::process::id(),
            "written_at": chrono::Utc::now().to_rfc3339(),
        })
        .to_string(),
    )
    .unwrap();
    let listener = UnixListener::bind(fixture.socket()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let config_path = fixture.path().join("config.toml");
    let original = fixture.config_text();
    let server = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut stream = runtime.block_on(async {
            let listener = tokio::net::UnixListener::from_std(listener).unwrap();
            tokio::time::timeout(RPC_TIMEOUT, listener.accept())
                .await
                .expect("CLI reaches initialize")
                .unwrap()
                .0
                .into_std()
                .unwrap()
        });
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(RPC_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(RPC_TIMEOUT)).unwrap();
        let mut request = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut request)
            .unwrap();
        let request: Value = serde_json::from_str(&request).unwrap();
        assert_eq!(request["method"], "initialize", "{request}");
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
        std::fs::write(config_path, replacement).unwrap();
        writeln!(
            stream,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": request["id"],
                "error": {"code": AUTH_REQUIRED, "message": "unmapped peer"},
            })
        )
        .unwrap();
    });
    let output = invoke();
    server.join().expect("scripted handshake completed");
    output
}

#[test]
fn pending_disk_merge_set_refuses_a_collision_after_initialize() {
    let fixture = pending_disk_roster_fixture();
    let latest = fixture.config_text().replace("uid = 1000", "uid = 2000");
    let output = with_disk_edit_at_handshake(&fixture, latest.clone(), || {
        config_set_json(&fixture, "users.bob.uid", "2000")
    });
    let saved = fixture.config_toml();
    assert_eq!(
        toml_at(&saved, "users.bob.uid").and_then(toml::Value::as_integer),
        Some(3000),
        "a pending edit must not collide with the newer me uid: me={:?}; {}",
        toml_at(&saved, "users.me.uid"),
        describe(&output)
    );
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(String::from_utf8_lossy(&output.stderr).contains("would not compile"));
    assert_eq!(fixture.config_text(), latest);
}

#[test]
fn pending_disk_merge_patch_refuses_the_whole_batch_after_initialize() {
    let fixture = pending_disk_roster_fixture();
    let latest = fixture.config_text().replace("uid = 1000", "uid = 2000");
    let patch = json!([
        {"op": "replace", "path": "/gateway/host", "value": "127.0.0.7"},
        {"op": "replace", "path": "/users/bob/uid", "value": 2000},
    ]);
    let output = with_disk_edit_at_handshake(&fixture, latest.clone(), || {
        config_patch_json(&fixture, &patch)
    });
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.bob.uid").and_then(toml::Value::as_integer),
        Some(3000),
        "the mixed batch must not persist the uid collision; {}",
        describe(&output)
    );
    assert!(!output.status.success(), "{}", describe(&output));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(fixture.config_text(), latest, "refuse every batch edit");
}

#[test]
fn pending_disk_merge_accepts_a_compatible_edit_after_initialize() {
    let fixture = pending_disk_roster_fixture();
    let latest = fixture.config_text().replace("uid = 1000", "uid = 2000");
    let output = with_disk_edit_at_handshake(&fixture, latest, || {
        config_set_json(&fixture, "users.bob.uid", "4000")
    });
    assert!(output.status.success(), "{}", describe(&output));
    let envelope = stdout_json(&output);
    assert_eq!(envelope["daemon"]["pending_reload"], true, "{envelope}");
    assert_eq!(envelope["daemon"]["reason"], "refused");
    let saved = fixture.config_toml();
    assert_eq!(
        toml_at(&saved, "users.me.uid").and_then(toml::Value::as_integer),
        Some(2000),
        "the unrelated replacement survives the dirty-path merge"
    );
    assert_eq!(
        toml_at(&saved, "users.bob.uid").and_then(toml::Value::as_integer),
        Some(4000)
    );
}

/// A persisted roster whose first uid can differ in the CLI's
/// environment. The ownership lock forces the real CLI down its pending
/// local-save path without depending on daemon startup timing.
fn persisted_roster_fixture(bob_uid: u32) -> Fixture {
    let fixture = Fixture::with_roster_uid("admin", 1000);
    fixture.write_config_text(&format!(
        "{}\n[users.bob]\nuid = {bob_uid}\npermission_profiles = [\"reader\"]\n",
        fixture.config_text()
    ));
    fixture
}

fn run_with_roster_override(
    fixture: &Fixture,
    uid: &str,
    args: &[&str],
    input: Option<&[u8]>,
) -> Output {
    let mut command = zeroclaw_command(fixture.path());
    command.env("ZEROCLAW_users__me__uid", uid);
    run(command, args, input)
}

#[test]
fn pending_env_set_refuses_a_duplicate_in_the_persisted_roster() {
    let fixture = persisted_roster_fixture(3000);
    let _owner = ConfigOwnershipGuard::acquire(&fixture.data_dir()).expect("take ownership");
    let before = fixture.config_text();
    let output = run_with_roster_override(
        &fixture,
        "2000",
        &[
            "config",
            "set",
            "--no-interactive",
            "users.bob.uid",
            "1000",
            "--json",
        ],
        None,
    );
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("would not compile"),
        "{}",
        describe(&output)
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "CLI-only env must not hide a persisted uid collision"
    );
}

#[test]
fn pending_env_patch_refuses_the_whole_persisted_batch() {
    let fixture = persisted_roster_fixture(3000);
    let _owner = ConfigOwnershipGuard::acquire(&fixture.data_dir()).expect("take ownership");
    let before = fixture.config_text();
    let patch = json!([
        {"op": "replace", "path": "/gateway/host", "value": "127.0.0.5"},
        {"op": "replace", "path": "/users/bob/uid", "value": 1000}
    ]);
    let output = run_with_roster_override(
        &fixture,
        "2000",
        &["config", "patch", "--json"],
        Some(patch.to_string().as_bytes()),
    );
    assert!(!output.status.success(), "{}", describe(&output));
    let error: Value = serde_json::from_slice(&output.stderr).expect("structured patch refusal");
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(
        fixture.config_text(),
        before,
        "no part of a refused batch may be saved"
    );
}

#[test]
fn pending_env_invalid_effective_baseline_does_not_bypass_the_saved_policy_guard() {
    let fixture = persisted_roster_fixture(3000);
    let _owner = ConfigOwnershipGuard::acquire(&fixture.data_dir()).expect("take ownership");
    let before = fixture.config_text();
    // The env override collides with bob, but the persisted baseline is
    // valid. Adding a profileless user would break that saved policy.
    let output = run_with_roster_override(
        &fixture,
        "3000",
        &[
            "config",
            "set",
            "--no-interactive",
            "users.charlie.uid",
            "4000",
            "--json",
        ],
        None,
    );
    assert!(!output.status.success(), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let reason = "a user with no permission profile holds no grants and cannot authenticate";
    assert!(
        stderr.contains("[validation_failed]")
            && stderr.contains("users.charlie.permission_profiles is required")
            && stderr.contains(reason),
        "{}",
        describe(&output)
    );
    assert_eq!(fixture.config_text(), before);
}

#[test]
fn pending_env_set_keeps_the_effective_policy_guard_and_allows_valid_policies() {
    let fixture = persisted_roster_fixture(3000);
    let _owner = ConfigOwnershipGuard::acquire(&fixture.data_dir()).expect("take ownership");
    let before = fixture.config_text();
    for (uid, allowed) in [("2000", false), ("4000", true)] {
        let output = run_with_roster_override(
            &fixture,
            "2000",
            &[
                "config",
                "set",
                "--no-interactive",
                "users.bob.uid",
                uid,
                "--json",
            ],
            None,
        );
        assert_eq!(output.status.success(), allowed, "{}", describe(&output));
        if allowed {
            assert_eq!(stdout_json(&output)["daemon"]["pending_reload"], true);
            let saved = fixture.config_toml();
            assert_eq!(
                toml_at(&saved, "users.me.uid").and_then(toml::Value::as_integer),
                Some(1000)
            );
            assert_eq!(
                toml_at(&saved, "users.bob.uid").and_then(toml::Value::as_integer),
                Some(4000)
            );
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("[validation_failed]")
                    && stderr.contains("users.me.uid = 2000 is already mapped by users.bob")
                    && stderr.contains("a uid must resolve to exactly one principal"),
                "{}",
                describe(&output)
            );
            assert_eq!(
                fixture.config_text(),
                before,
                "valid saved policy cannot excuse an effective collision"
            );
        }
    }
}

#[test]
fn pending_env_explicit_override_edit_keeps_the_effective_policy_guard() {
    let fixture = persisted_roster_fixture(3000);
    let _owner = ConfigOwnershipGuard::acquire(&fixture.data_dir()).expect("take ownership");
    let before = fixture.config_text();
    let output = run_with_roster_override(
        &fixture,
        "2000",
        &[
            "config",
            "set",
            "--no-interactive",
            "users.me.uid",
            "3000",
            "--json",
        ],
        None,
    );
    assert!(!output.status.success(), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[validation_failed]")
            && stderr.contains("users.me.uid = 3000 is already mapped by users.bob")
            && stderr.contains("a uid must resolve to exactly one principal"),
        "{}",
        describe(&output)
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "masking does not excuse an effective collision"
    );
}

#[test]
fn pending_env_invalid_persisted_policy_can_still_be_repaired_in_steps() {
    let fixture = persisted_roster_fixture(1000);
    let _owner = ConfigOwnershipGuard::acquire(&fixture.data_dir()).expect("take ownership");
    for (path, value) in [
        ("security.trust_daemon_uid", "true"),
        ("users.bob.uid", "4000"),
    ] {
        let output = run_with_roster_override(
            &fixture,
            "2000",
            &["config", "set", "--no-interactive", path, value, "--json"],
            None,
        );
        assert!(output.status.success(), "{}", describe(&output));
        assert_eq!(stdout_json(&output)["daemon"]["pending_reload"], true);
    }
    let saved = fixture.config_toml();
    assert_eq!(
        toml_at(&saved, "users.me.uid").and_then(toml::Value::as_integer),
        Some(1000)
    );
    assert_eq!(
        toml_at(&saved, "users.bob.uid").and_then(toml::Value::as_integer),
        Some(4000)
    );
}

#[test]
fn pending_env_absent_daemon_keeps_the_existing_local_save_behavior() {
    let fixture = persisted_roster_fixture(3000);
    let output = run_with_roster_override(
        &fixture,
        "2000",
        &[
            "config",
            "set",
            "--no-interactive",
            "users.bob.uid",
            "1000",
            "--json",
        ],
        None,
    );
    assert!(output.status.success(), "{}", describe(&output));
    assert!(stdout_json(&output).get("daemon").is_none());
    let saved = fixture.config_toml();
    assert_eq!(
        toml_at(&saved, "users.me.uid").and_then(toml::Value::as_integer),
        Some(1000)
    );
    assert_eq!(
        toml_at(&saved, "users.bob.uid").and_then(toml::Value::as_integer),
        Some(1000)
    );
}

/// A patch that tests an authorization input and replaces another, which a
/// daemon running as the admin `users.me` would otherwise take.
fn patch_testing_an_authorization_input() -> Value {
    json!([
        {"op": "test", "path": "/permission_profiles/admin/admin", "value": true},
        {"op": "replace", "path": "/users/me/permission_profiles", "value": ["reader"]}
    ])
}

/// A patch the running daemon would commit applies its writes to the
/// daemon's live configuration, while the CLI checked its `test` ops against
/// its own copy of config.toml. A `test` op, here on an authorization input,
/// then fails the whole patch before the daemon is contacted, and nothing is
/// saved.
#[test]
fn config_patch_testing_an_authorization_input_fails_while_a_daemon_runs() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let before = fixture.config_text();

    let output = config_patch_json(&fixture, &patch_testing_an_authorization_input());
    assert!(
        !output.status.success(),
        "a patch whose `test` op cannot be checked where it applies must fail\n{}",
        describe(&output)
    );
    assert!(
        output.stdout.is_empty(),
        "a failed patch prints no envelope\n{}",
        describe(&output)
    );
    let error: Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        panic!("stderr is not a JSON error: {error}\n{}", describe(&output))
    });
    assert_eq!(error["code"], "op_not_supported", "{error}");
    assert_eq!(error["path"], "permission_profiles.admin.admin", "{error}");
    assert!(
        error["message"].as_str().is_some_and(|message| {
            message.contains("cannot be checked against the running daemon's live configuration")
        }),
        "the error must say why the `test` op was refused: {error}"
    );
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused patch must leave config.toml untouched"
    );

    let mut probe = daemon.probe();
    let live = live_profiles_of_me(&mut probe);
    assert!(
        live.contains("admin") && !live.contains("reader"),
        "the daemon's live roster must be unchanged: {live}"
    );
}

/// A `test` op outside the authorization inputs fails such a patch too:
/// every write in it, not only the authorization edit, would land on the
/// daemon's live configuration, so a `test` op guarding the `gateway.host`
/// write is no more checkable there than one on an authorization input.
#[test]
fn config_patch_testing_any_property_fails_while_a_daemon_runs() {
    let fixture = Fixture::new("admin");
    let daemon = Daemon::start(&fixture);
    let before = fixture.config_text();

    let patch = json!([
        {"op": "test", "path": "/gateway/host", "value": "127.0.0.1"},
        {"op": "replace", "path": "/gateway/host", "value": "127.0.0.3"},
        {"op": "replace", "path": "/users/me/permission_profiles", "value": ["reader"]}
    ]);
    let output = config_patch_json(&fixture, &patch);
    assert!(
        !output.status.success(),
        "a patch whose `test` op cannot be checked where it applies must fail\n{}",
        describe(&output)
    );
    let error: Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        panic!("stderr is not a JSON error: {error}\n{}", describe(&output))
    });
    assert_eq!(error["code"], "op_not_supported", "{error}");
    assert_eq!(error["path"], "gateway.host", "{error}");
    assert_eq!(
        fixture.config_text(),
        before,
        "a refused patch must leave config.toml untouched"
    );

    let mut probe = daemon.probe();
    let host = probe
        .config_get("gateway.host")
        .unwrap_or_else(|error| panic!("an admin principal must be able to read config: {error}"));
    assert_eq!(
        host["value"], "127.0.0.1",
        "the daemon's live config must be untouched: {host}"
    );
    let live = live_profiles_of_me(&mut probe);
    assert!(
        live.contains("admin") && !live.contains("reader"),
        "the daemon's live roster must be unchanged: {live}"
    );
}

/// With no daemon running, the patch is saved to the copy of config.toml its
/// `test` ops were checked against, so they keep their meaning: one that
/// holds lets the patch through, one that fails stops it.
#[test]
fn config_patch_testing_an_authorization_input_is_unchanged_without_a_daemon() {
    let fixture = Fixture::new("admin");
    assert!(
        !fixture.socket().exists(),
        "no daemon may serve this fixture"
    );

    let output = config_patch_json(&fixture, &patch_testing_an_authorization_input());
    assert!(
        output.status.success(),
        "with no daemon a `test` op that holds lets the patch through\n{}",
        describe(&output)
    );
    let envelope = stdout_json(&output);
    assert_eq!(envelope["saved"], true, "{envelope}");
    assert_eq!(envelope["results"][0]["op"], "test", "{envelope}");
    assert!(
        envelope.get("daemon").is_none(),
        "with no daemon the envelope is today's: {envelope}"
    );
    assert_clean_stderr(&output);
    assert_eq!(
        toml_at(&fixture.config_toml(), "users.me.permission_profiles"),
        Some(&string_array(&["reader"])),
        "the CLI must have saved config.toml directly:\n{}",
        fixture.config_text()
    );

    let before = fixture.config_text();
    let failing = json!([
        {"op": "test", "path": "/permission_profiles/admin/admin", "value": false},
        {"op": "replace", "path": "/users/me/permission_profiles", "value": ["admin"]}
    ]);
    let output = config_patch_json(&fixture, &failing);
    assert!(
        !output.status.success(),
        "a `test` op that fails stops the patch\n{}",
        describe(&output)
    );
    let error: Value = serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        panic!("stderr is not a JSON error: {error}\n{}", describe(&output))
    });
    assert_eq!(error["code"], "validation_failed", "{error}");
    assert_eq!(
        fixture.config_text(),
        before,
        "a patch whose `test` op fails must leave config.toml untouched"
    );
}

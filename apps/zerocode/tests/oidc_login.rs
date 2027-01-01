//! Process-boundary proof for URL-scoped login. The client and both transports
//! are real; loopback peers implement the gateway/RPC wire contracts with
//! synthetic credentials. No production accounts or identity provider needed.

#![expect(
    clippy::disallowed_methods,
    reason = "the loopback peers run as tasks with no daemon attribution span for spawn! to carry"
)]

use std::process::{Output, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const TOKEN: &str = "synthetic-oidc-access-token-never-print";
const REFRESHED_TOKEN: &str = "synthetic-oidc-refreshed-token-never-print";

#[derive(Default)]
struct TuiScenario {
    refuse_health: std::sync::atomic::AtomicBool,
    deny_device_poll: std::sync::atomic::AtomicBool,
    drop_reconnect: AtomicUsize,
    resume_count: AtomicUsize,
    prompts: std::sync::Mutex<Vec<String>>,
}

struct Fixture {
    dir: tempfile::TempDir,
    target: String,
    gateway: MockServer,
    tls_task: tokio::task::JoinHandle<()>,
    initializes: Arc<AtomicUsize>,
    refreshes: Arc<AtomicUsize>,
    auth_rejections: Arc<AtomicUsize>,
    grant_refresh: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.tls_task.abort();
    }
}

impl Fixture {
    async fn new(reject: bool) -> Self {
        Self::with_certificate(reject, false).await
    }

    async fn with_certificate(reject: bool, expired: bool) -> Self {
        Self::build(reject, expired, None).await
    }

    async fn build(reject: bool, expired: bool, scenario: Option<Arc<TuiScenario>>) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = rcgen::CertifiedIssuer::self_signed(params, ca_key).unwrap();
        let server_key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".into()]).unwrap();
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let server = params.signed_by(&server_key, &ca).unwrap();
        let client_key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        if expired {
            params.not_before = rcgen::date_time_ymd(2000, 1, 1);
            params.not_after = rcgen::date_time_ymd(2001, 1, 1);
        }
        let client = params.signed_by(&client_key, &ca).unwrap();
        for (file, pem) in [
            ("ca.pem", ca.pem()),
            ("client.pem", client.pem()),
            ("client.key", client_key.serialize_pem()),
        ] {
            std::fs::write(dir.path().join(file), pem).unwrap();
        }
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .unwrap();
        let config = rustls::ServerConfig::builder()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![server.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(server_key.serialize_der()),
                ),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = format!("wss://{}/rpc", listener.local_addr().unwrap());
        let initializes = Arc::new(AtomicUsize::new(0));
        let counter = initializes.clone();
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refresh_counter = refreshes.clone();
        let auth_rejections = Arc::new(AtomicUsize::new(0));
        let reject_counter = auth_rejections.clone();
        let grant_refresh = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let grant_refresh_flag = grant_refresh.clone();
        let tui_scenario = scenario.clone();
        let tls_task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let acceptor = acceptor.clone();
                let counter = counter.clone();
                let refresh_counter = refresh_counter.clone();
                let reject_counter = reject_counter.clone();
                let grant_refresh_flag = grant_refresh_flag.clone();
                let scenario = tui_scenario.clone();
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    // The credential-free TLS preflight closes before HTTP.
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tls).await else {
                        return;
                    };
                    while let Some(Ok(frame)) = ws.next().await {
                        let Ok(text) = frame.to_text() else {
                            continue;
                        };
                        let request: Value = serde_json::from_str(text).unwrap();
                        let response = match request["method"].as_str() {
                            Some("auth/refresh") => {
                                assert_eq!(request["params"]["auth_provider"], "oidc.corp");
                                refresh_counter.fetch_add(1, Ordering::SeqCst);
                                if grant_refresh_flag.load(Ordering::SeqCst) {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": request["id"],
                                        "result": {
                                            "access_token": REFRESHED_TOKEN,
                                            "expires_in": 3600
                                        }
                                    })
                                } else {
                                    json!({
                                        "jsonrpc": "2.0",
                                        "id": request["id"],
                                        "error": {
                                            "code": -32010,
                                            "message": "device authentication refresh refused"
                                        }
                                    })
                                }
                            }
                            Some("initialize") => {
                                if let Some(scenario) = &scenario
                                    && request["params"]["tui_id"] == "tui_fixture"
                                {
                                    assert_eq!(request["params"]["tui_sig"], "fixture-signature");
                                    if scenario
                                        .drop_reconnect
                                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                                            n.checked_sub(1)
                                        })
                                        .is_ok()
                                    {
                                        break;
                                    }
                                    scenario.resume_count.fetch_add(1, Ordering::SeqCst);
                                }
                                let expected_token = if grant_refresh_flag.load(Ordering::SeqCst) {
                                    REFRESHED_TOKEN
                                } else {
                                    TOKEN
                                };
                                assert_eq!(request["params"]["auth_token"], expected_token);
                                assert_eq!(request["params"]["auth_provider"], "oidc.corp");
                                counter.fetch_add(1, Ordering::SeqCst);
                                let reject_once = reject_counter
                                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                                        remaining.checked_sub(1)
                                    })
                                    .is_ok();
                                if reject || reject_once {
                                    json!({"jsonrpc":"2.0", "id":request["id"], "error":{"code":-32010,"message":"authentication refused"}})
                                } else {
                                    json!({"jsonrpc":"2.0", "id":request["id"], "result":{"server_version":env!("CARGO_PKG_VERSION"),"commands":[],"tui_id":"tui_fixture","tui_sig":"fixture-signature"}})
                                }
                            }
                            Some(method) if scenario.is_some() => {
                                let scenario = scenario.as_ref().unwrap();
                                let id = &request["id"];
                                let mut response = json!({"jsonrpc":"2.0", "id":id});
                                let result = match method {
                                    "config/sections" => json!({"sections":[]}),
                                    "config/templates" => json!({"templates":[]}),
                                    "logs/subscribe" => Value::Null,
                                    "agents/status" => {
                                        json!({"agents":[{"alias":"fixture-agent","enabled":true}]})
                                    }
                                    "session/list" | "session/list-acp" => json!({"sessions":[]}),
                                    "tui/list" => json!({"tuis":[]}),
                                    "session/new" => {
                                        if !request["params"]["session_id"].is_null() {
                                            assert_eq!(
                                                request["params"]["session_id"],
                                                "session-fixture"
                                            );
                                            assert_eq!(request["params"]["tui_id"], "tui_fixture");
                                        }
                                        json!({"session_id":"session-fixture"})
                                    }
                                    "session/messages" => {
                                        json!({"total":1,"messages":[{"role":"assistant","content":"Restored fixture history"}]})
                                    }
                                    "session/prompt" => {
                                        let prompt = request["params"]["prompt"].as_str().unwrap();
                                        scenario.prompts.lock().unwrap().push(prompt.to_owned());
                                        if prompt == "running-turn" {
                                            continue;
                                        }
                                        let terminal_update = json!({
                                            "jsonrpc":"2.0", "method":"session/update",
                                            "params":{
                                                "type":"turn_complete", "session_id":"session-fixture",
                                                "outcome":"completed", "content":"Fixture turn complete",
                                                "client_turn_generation":request["params"]["client_turn_generation"],
                                            },
                                        });
                                        ws.send(Message::Text(terminal_update.to_string().into()))
                                            .await
                                            .unwrap();
                                        json!({"stop_reason":"end_turn"})
                                    }
                                    "session/cancel" => json!({}),
                                    "session/state" => json!({"state":"idle"}),
                                    "health" if scenario.refuse_health.load(Ordering::SeqCst) => {
                                        response["error"] = json!({"code":-32010,"message":"fixture session expired"});
                                        ws.send(Message::Text(response.to_string().into()))
                                            .await
                                            .unwrap();
                                        continue;
                                    }
                                    "health" => json!({"status":"ok"}),
                                    _ => {
                                        if id.is_null() {
                                            continue;
                                        }
                                        response["error"] = json!({"code":-32601,"message":"unavailable in fixture"});
                                        ws.send(Message::Text(response.to_string().into()))
                                            .await
                                            .unwrap();
                                        continue;
                                    }
                                };
                                response["result"] = result;
                                response
                            }
                            other => panic!("unexpected RPC method: {other:?}"),
                        };
                        if ws
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        let gateway = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/oidc/corp/device/start"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_code":"synthetic-device-code", "user_code":"ABCD-EFGH",
                "verification_uri":"https://idp.example/activate", "expires_in":600,"interval":5
            })))
            .mount(&gateway)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/oidc/corp/device/poll"))
            .respond_with(move |_: &wiremock::Request| {
                if scenario.as_ref().is_some_and(|scenario| scenario.deny_device_poll.load(Ordering::SeqCst)) {
                    ResponseTemplate::new(403).set_body_json(json!({"error":"access_denied"}))
                } else {
                    ResponseTemplate::new(200).set_body_json(
                        json!({"status":"granted","token":{"access_token":TOKEN,"expires_in":3600}}),
                    )
                }
            })
            .mount(&gateway)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/oidc/corp/certificate"))
            .respond_with(move |request: &wiremock::Request| {
                assert_eq!(request.headers.get("authorization").unwrap(), &format!("Bearer {TOKEN}"));
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert!(body.get("pairing_code").is_none());
                let mut csr = rcgen::CertificateSigningRequestParams::from_pem(body["csr_pem"].as_str().unwrap()).unwrap();
                csr.params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
                let cert = csr.signed_by(&ca).unwrap();
                ResponseTemplate::new(200).set_body_json(json!({
                    "cert_pem": cert.pem(), "ca_chain_pem": ca.pem(),
                    "device_id": "first-contact-device", "not_after": chrono::Utc::now().timestamp()+2592000
                }))
            }).mount(&gateway).await;
        Self {
            dir,
            target,
            gateway,
            tls_task,
            initializes,
            refreshes,
            auth_rejections,
            grant_refresh,
        }
    }

    fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
        // Keep the test independent of a developer's transient credentials.
        for (key, _) in std::env::vars()
            .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
        {
            cmd.env_remove(key);
        }
        cmd.args([
            "login",
            "corp",
            &self.target,
            "--gateway-url",
            &self.gateway.uri(),
        ])
        .arg("--config-dir")
        .arg(self.dir.path())
        .arg("--tls-ca-cert")
        .arg(self.dir.path().join("ca.pem"))
        .arg("--tls-client-cert")
        .arg(self.dir.path().join("client.pem"))
        .arg("--tls-client-key")
        .arg(self.dir.path().join("client.key"))
        .stdin(Stdio::null())
        .kill_on_drop(true);
        cmd
    }

    fn first_contact(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
        cmd.args([
            "login",
            "corp",
            &self.target,
            "--gateway-url",
            &self.gateway.uri(),
        ])
        .arg("--config-dir")
        .arg(self.dir.path())
        .stdin(Stdio::null())
        .kill_on_drop(true);
        for (key, _) in std::env::vars()
            .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
        {
            cmd.env_remove(key);
        }
        cmd
    }

    fn saved_login(&self) -> toml::Value {
        let doc: toml::Value =
            toml::from_str(&std::fs::read_to_string(self.config()).unwrap()).unwrap();
        doc["connection"]["logins"][&self.target].clone()
    }

    async fn run(&self) -> Output {
        tokio::time::timeout(Duration::from_secs(25), self.command().output())
            .await
            .unwrap()
            .unwrap()
    }

    fn config(&self) -> std::path::PathBuf {
        self.dir.path().join("zerocode-config.toml")
    }

    fn plain_startup(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
        cmd.arg("--config-dir")
            .arg(self.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, _) in std::env::vars()
            .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
        {
            cmd.env_remove(key);
        }
        cmd
    }

    async fn cert_requests(&self) -> usize {
        self.gateway
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|req| req.url.path() == "/api/oidc/corp/certificate")
            .count()
    }
}

#[tokio::test]
async fn login_validates_remote_principal_then_persists_without_printing_token() {
    let f = Fixture::new(false).await;
    let out = f.run().await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(out.stdout.is_empty());
    assert!(!stderr.contains(TOKEN));
    assert!(stderr.contains("Saved the login"), "{stderr}");
    assert_eq!(f.initializes.load(Ordering::SeqCst), 1);
    let config: toml::Value =
        toml::from_str(&std::fs::read_to_string(f.config()).unwrap()).unwrap();
    assert_eq!(
        config["connection"]["wss"]["uri"].as_str(),
        Some(f.target.as_str())
    );
    let login = &config["connection"]["logins"][&f.target];
    assert_eq!(login["auth_token"].as_str(), Some(TOKEN));
    assert_eq!(login["auth_provider"].as_str(), Some("oidc.corp"));
    assert_eq!(login["enroll_url"].as_str(), Some(f.gateway.uri().as_str()));
    assert!(login["expires_at"].as_integer().unwrap() > chrono::Utc::now().timestamp());
    assert!(
        !login["tls"]
            .get("skip_verify")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(f.config()).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn refused_initialize_preserves_previous_file() {
    let f = Fixture::new(true).await;
    let before = "[theme]\nname = 'zeroclaw'\n[future]\nkeep = 'unchanged'\n";
    std::fs::write(f.config(), before).unwrap();
    let out = f.run().await;
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains(TOKEN));
    assert_eq!(f.initializes.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read_to_string(f.config()).unwrap(), before);
}

#[tokio::test]
async fn untrusted_certificate_and_eof_abort_before_device_start() {
    let f = Fixture::new(false).await;
    // Use the publicly rooted default instead of the fixture CA. No stdin
    // means no insecure consent; the command must never start a device grant.
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
    cmd.args([
        "login",
        "corp",
        &f.target,
        "--gateway-url",
        &f.target.replace("wss://", "https://"),
    ])
    .arg("--config-dir")
    .arg(f.dir.path())
    .arg("--tls-client-cert")
    .arg(f.dir.path().join("client.pem"))
    .arg("--tls-client-key")
    .arg(f.dir.path().join("client.key"))
    .stdin(Stdio::null())
    .env_remove("ZEROCLAW_AUTH_TOKEN")
    .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("No login was saved"));
    assert!(f.gateway.received_requests().await.unwrap().is_empty());
    assert_eq!(f.initializes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn first_login_enrolls_device_and_plain_zerocode_reuses_saved_credentials() {
    let f = Fixture::new(false).await;
    // The client starts with literally no files and neither peer has an
    // enrollment listener or pairing code. Only gateway OIDC approval exists.
    let fresh = tempfile::tempdir().unwrap();
    assert!(std::fs::read_dir(fresh.path()).unwrap().next().is_none());
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
    cmd.args([
        "login",
        "corp",
        &f.target,
        "--gateway-url",
        &f.gateway.uri(),
    ])
    .arg("--config-dir")
    .arg(fresh.path())
    .stdin(Stdio::null())
    .kill_on_drop(true);
    for (key, _) in std::env::vars()
        .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
    {
        cmd.env_remove(key);
    }
    let out = tokio::time::timeout(Duration::from_secs(25), cmd.output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains(TOKEN));
    assert!(!stderr.contains("pairing code"));
    assert!(!stderr.contains("SAS"));
    assert_eq!(f.initializes.load(Ordering::SeqCst), 1);
    let config: toml::Value = toml::from_str(
        &std::fs::read_to_string(fresh.path().join("zerocode-config.toml")).unwrap(),
    )
    .unwrap();
    let cert = config["connection"]["logins"][&f.target]["tls"]["client_cert_path"]
        .as_str()
        .unwrap();
    assert!(std::path::Path::new(cert).exists());
    assert!(cert.contains("connections"));

    // No --connect, --enroll, TLS or bearer flags: observe the real initialize
    // before terminal initialization (there is deliberately no TTY in this test).
    let mut plain = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
    plain
        .arg("--config-dir")
        .arg(fresh.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in std::env::vars()
        .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
    {
        plain.env_remove(key);
    }
    let mut child = plain.spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.initializes.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("bare zerocode initializes using the saved login");
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[tokio::test]
async fn startup_renews_expired_token_and_retries_a_rejected_login_without_token_flags() {
    let f = Fixture::new(false).await;
    let out = f.run().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    for expired in [true, false] {
        let before_count = f.initializes.load(Ordering::SeqCst);
        let mut config: toml::Value =
            toml::from_str(&std::fs::read_to_string(f.config()).unwrap()).unwrap();
        config["connection"]["logins"][&f.target]["expires_at"] =
            toml::Value::Integer(if expired {
                1
            } else {
                chrono::Utc::now().timestamp() + 3600
            });
        std::fs::write(f.config(), toml::to_string(&config).unwrap()).unwrap();
        if !expired {
            f.auth_rejections.store(1, Ordering::SeqCst);
        }
        let expected_count = before_count + if expired { 2 } else { 3 };
        let mut plain = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
        plain
            .arg("--config-dir")
            .arg(f.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, _) in std::env::vars()
            .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
        {
            plain.env_remove(key);
        }
        let mut child = plain.spawn().unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while f.initializes.load(Ordering::SeqCst) < expected_count {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("zerocode exited before renewing login: {status}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup re-authenticates without manual token handling");
        let _ = child.kill().await;
        let _ = child.wait().await;
        let config: toml::Value =
            toml::from_str(&std::fs::read_to_string(f.config()).unwrap()).unwrap();
        assert!(
            config["connection"]["logins"][&f.target]["expires_at"]
                .as_integer()
                .unwrap()
                > chrono::Utc::now().timestamp()
        );
    }
}

#[tokio::test]
async fn refused_reenrollment_preserves_every_working_credential() {
    let f = Fixture::new(false).await;
    let out = f.first_contact().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let before = std::fs::read(f.config()).unwrap();
    let login = f.saved_login();
    let cert = std::path::Path::new(login["tls"]["client_cert_path"].as_str().unwrap());
    let tls = cert.parent().unwrap();
    let files: Vec<_> = std::fs::read_dir(tls)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let generations = tls.parent().unwrap().parent().unwrap();
    let count = std::fs::read_dir(generations).unwrap().count();
    f.auth_rejections.store(1, Ordering::SeqCst);
    let out = f.first_contact().arg("--enroll").output().await.unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains(TOKEN));
    assert_eq!(std::fs::read(f.config()).unwrap(), before);
    for (path, bytes) in files {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    assert_eq!(
        std::fs::read_dir(generations).unwrap().count(),
        count,
        "failed generation must be cleaned up"
    );
    // The old saved certificate/key and bearer still complete a real handshake.
    let out = f.first_contact().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn expired_certificate_is_replaced_before_the_first_wss_attempt() {
    let f = Fixture::with_certificate(false, true).await;
    let old = std::fs::read(f.dir.path().join("client.pem")).unwrap();
    let out = f.run().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(f.dir.path().join("client.pem")).unwrap(), old);
    let login = f.saved_login();
    assert_ne!(
        login["tls"]["client_cert_path"].as_str().unwrap(),
        f.dir.path().join("client.pem").to_str().unwrap()
    );
    assert_eq!(f.initializes.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.gateway
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().ends_with("/certificate"))
            .count(),
        1
    );
}

#[tokio::test]
async fn startup_renews_an_expired_certificate_even_while_token_is_valid() {
    let f = Fixture::with_certificate(false, true).await;
    // A legacy saved login may still point at the expired certificate; the token
    // is deliberately valid so startup must consult the actual X.509 validity.
    let login = json!({"connection":{"wss":{"uri":f.target},"logins":{&f.target:{
        "auth_provider":"oidc.corp","auth_token":TOKEN,"enroll_url":f.gateway.uri(),
        "expires_at":chrono::Utc::now().timestamp()+3600,
        "tls":{"ca_cert_path":f.dir.path().join("ca.pem"),"client_cert_path":f.dir.path().join("client.pem"),"client_key_path":f.dir.path().join("client.key")}
    }}}});
    std::fs::write(f.config(), toml::to_string(&login).unwrap()).unwrap();
    let mut plain = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
    plain
        .arg("--config-dir")
        .arg(f.dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in std::env::vars()
        .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
    {
        plain.env_remove(key);
    }
    let mut child = plain.spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while f.initializes.load(Ordering::SeqCst) < 2 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("startup exited before renewing the expired certificate: {status}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("startup must replace expired cert before connecting");
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert_ne!(
        f.saved_login()["tls"]["client_cert_path"].as_str().unwrap(),
        f.dir.path().join("client.pem").to_str().unwrap()
    );
}

#[tokio::test]
async fn refused_rotated_ca_preserves_the_saved_trust_anchor() {
    let f = Fixture::new(false).await;
    let out = f.first_contact().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let config_before = std::fs::read(f.config()).unwrap();
    let login = f.saved_login();
    let files: Vec<_> = ["client_cert_path", "client_key_path", "ca_cert_path"]
        .into_iter()
        .map(|key| {
            let path = std::path::PathBuf::from(login["tls"][key].as_str().unwrap());
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let foreign_ca = rcgen::CertifiedIssuer::self_signed(params, key).unwrap();
    Mock::given(method("POST")).and(path("/api/oidc/corp/certificate"))
        .respond_with(move |request:&wiremock::Request| {
            let body:Value=serde_json::from_slice(&request.body).unwrap();
            let mut csr=rcgen::CertificateSigningRequestParams::from_pem(body["csr_pem"].as_str().unwrap()).unwrap();
            csr.params.extended_key_usages=vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
            ResponseTemplate::new(200).set_body_json(json!({
                "cert_pem":csr.signed_by(&foreign_ca).unwrap().pem(), "ca_chain_pem":foreign_ca.pem(),
                "device_id":"synthetic-foreign-device","not_after":chrono::Utc::now().timestamp()+2592000
            }))
        }).with_priority(1).mount(&f.gateway).await;
    let out = f.first_contact().arg("--enroll").output().await.unwrap();
    assert!(!out.status.success());
    assert_eq!(std::fs::read(f.config()).unwrap(), config_before);
    for (path, bytes) in files {
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
    let initializes_before = f.initializes.load(Ordering::SeqCst);
    let cert_requests_before = f.cert_requests().await;
    let mut child = f.plain_startup().spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.initializes.load(Ordering::SeqCst) < initializes_before + 1 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("plain startup failed with preserved trust anchor: {status}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("preserved saved trust anchor and credentials must connect cleanly");
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert_eq!(
        f.cert_requests().await,
        cert_requests_before,
        "connecting with preserved credentials must not request another certificate"
    );
}

#[tokio::test]
async fn startup_renewal_honors_current_tls_flags_without_persisting_them() {
    let f = Fixture::new(false).await;
    let out = f.run().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let saved = f.saved_login();
    let mut changed = saved.clone();
    changed["tls"]["ca_cert_path"] = toml::Value::String(
        f.dir
            .path()
            .join("missing-old-ca.pem")
            .display()
            .to_string(),
    );
    changed["tls"]["client_cert_path"] = toml::Value::String(
        f.dir
            .path()
            .join("missing-old-cert.pem")
            .display()
            .to_string(),
    );
    changed["tls"]["client_key_path"] = toml::Value::String(
        f.dir
            .path()
            .join("missing-old-key.pem")
            .display()
            .to_string(),
    );
    for expired in [true, false] {
        let before = f.initializes.load(Ordering::SeqCst);
        let mut doc: toml::Value =
            toml::from_str(&std::fs::read_to_string(f.config()).unwrap()).unwrap();
        doc["connection"]["logins"][&f.target] = changed.clone();
        doc["connection"]["logins"][&f.target]["expires_at"] = toml::Value::Integer(if expired {
            1
        } else {
            chrono::Utc::now().timestamp() + 3600
        });
        std::fs::write(f.config(), toml::to_string(&doc).unwrap()).unwrap();
        if !expired {
            f.auth_rejections.store(1, Ordering::SeqCst);
        }
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
        cmd.arg("--config-dir")
            .arg(f.dir.path())
            .arg("--tls-ca-cert")
            .arg(f.dir.path().join("ca.pem"))
            .arg("--tls-client-cert")
            .arg(f.dir.path().join("client.pem"))
            .arg("--tls-client-key")
            .arg(f.dir.path().join("client.key"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (key, _) in std::env::vars()
            .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
        {
            cmd.env_remove(key);
        }
        let mut child = cmd.spawn().unwrap();
        let expected = before + if expired { 2 } else { 3 };
        tokio::time::timeout(Duration::from_secs(20), async {
            while f.initializes.load(Ordering::SeqCst) < expected {
                if let Some(status) = child.try_wait().unwrap() {
                    panic!("startup failed to use TLS overrides during renewal: {status}");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("effective overrides must survive renewal and rejected-token retry");
        let _ = child.kill().await;
        let _ = child.wait().await;
        let after = f.saved_login();
        assert_eq!(
            after["tls"], changed["tls"],
            "transient TLS flags must not become persistent settings"
        );
        assert!(after["expires_at"].as_integer().unwrap() > chrono::Utc::now().timestamp());
    }
}

#[tokio::test]
async fn startup_silently_refreshes_expired_saved_login_over_mtls_without_browser_login() {
    let f = Fixture::new(false).await;
    let out = f.run().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let gateway_requests_after_login = f.gateway.received_requests().await.unwrap().len();
    let initializes_before = f.initializes.load(Ordering::SeqCst);

    // Expire the saved access token while keeping the valid mTLS device cert,
    // and enable the daemon-held refresh grant on the loopback peer.
    let mut config: toml::Value =
        toml::from_str(&std::fs::read_to_string(f.config()).unwrap()).unwrap();
    config["connection"]["logins"][&f.target]["expires_at"] = toml::Value::Integer(1);
    std::fs::write(f.config(), toml::to_string(&config).unwrap()).unwrap();
    f.grant_refresh.store(true, Ordering::SeqCst);

    let mut plain = tokio::process::Command::new(env!("CARGO_BIN_EXE_zerocode"));
    plain
        .arg("--config-dir")
        .arg(f.dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (key, _) in std::env::vars()
        .filter(|(key, _)| key.starts_with("ZEROCODE_") || key == "ZEROCLAW_AUTH_TOKEN")
    {
        plain.env_remove(key);
    }
    let mut child = plain.spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.initializes.load(Ordering::SeqCst) < initializes_before + 1 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("zerocode exited before completing silent mTLS refresh: {status}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("expired saved login must refresh via mTLS auth/refresh before initialize");
    let _ = child.kill().await;
    let _ = child.wait().await;

    assert_eq!(f.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.gateway.received_requests().await.unwrap().len(),
        gateway_requests_after_login,
        "silent mTLS refresh must not launch an interactive gateway device flow"
    );
}

#[tokio::test]
async fn managed_relogin_without_enroll_and_forced_startup_retry_reissue_certificate() {
    let f = Fixture::new(false).await;
    let out = f.first_contact().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cert_gen_1 = f.saved_login()["tls"]["client_cert_path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(f.cert_requests().await, 1);

    // 1. Ordinary startup with a valid managed cert and token reuses the saved
    // generation and does NOT request a new certificate.
    let initializes_before = f.initializes.load(Ordering::SeqCst);
    let mut child = f.plain_startup().spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while f.initializes.load(Ordering::SeqCst) < initializes_before + 1 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("ordinary startup exited unexpectedly: {status}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ordinary startup must connect using the saved managed certificate");
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert_eq!(f.cert_requests().await, 1);
    assert_eq!(
        f.saved_login()["tls"]["client_cert_path"].as_str().unwrap(),
        cert_gen_1
    );

    // 2. Managed `zerocode login` WITHOUT `--enroll` re-issues a fresh
    // certificate generation so the gateway can claim a newly staged grant.
    let out = f.first_contact().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cert_gen_2 = f.saved_login()["tls"]["client_cert_path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(f.cert_requests().await, 2);
    assert_ne!(
        cert_gen_2, cert_gen_1,
        "managed re-login without --enroll must persist a new certificate generation"
    );

    // 3. Forced startup retry after a `-32010` auth refusal (with refresh
    // unavailable) also re-issues a fresh managed certificate generation.
    let initializes_before = f.initializes.load(Ordering::SeqCst);
    f.auth_rejections.store(1, Ordering::SeqCst);
    let mut child = f.plain_startup().spawn().unwrap();
    // Expect: 1 rejected initialize + 1 login validation initialize + 1 retry initialize.
    tokio::time::timeout(Duration::from_secs(20), async {
        while f.initializes.load(Ordering::SeqCst) < initializes_before + 3 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("forced startup retry exited unexpectedly: {status}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forced startup retry must re-enroll and reconnect");
    let _ = child.kill().await;
    let _ = child.wait().await;
    let cert_gen_3 = f.saved_login()["tls"]["client_cert_path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(f.cert_requests().await, 3);
    assert_ne!(
        cert_gen_3, cert_gen_2,
        "forced startup retry must persist a new managed certificate generation"
    );
}

#[tokio::test]
async fn external_certificate_relogin_and_cli_override_do_not_reissue_certificate() {
    let f = Fixture::new(false).await;
    // Initial login using explicit external client cert/key saves those paths.
    let out = f.run().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let external_cert = f.saved_login()["tls"]["client_cert_path"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(f.cert_requests().await, 0);

    // 1. Re-running `zerocode login` without CLI cert flags against a saved
    // external cert preserves it and does NOT call the certificate route.
    let out = f.first_contact().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f.cert_requests().await, 0);
    assert_eq!(
        f.saved_login()["tls"]["client_cert_path"].as_str().unwrap(),
        external_cert
    );

    // 2. Forced startup retry against the saved external cert also preserves it
    // without requesting a certificate.
    let initializes_before = f.initializes.load(Ordering::SeqCst);
    f.auth_rejections.store(1, Ordering::SeqCst);
    let mut child = f.plain_startup().spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while f.initializes.load(Ordering::SeqCst) < initializes_before + 3 {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("forced startup retry with external cert exited unexpectedly: {status}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("forced startup retry with saved external cert must reconnect");
    let _ = child.kill().await;
    let _ = child.wait().await;
    assert_eq!(f.cert_requests().await, 0);
    assert_eq!(
        f.saved_login()["tls"]["client_cert_path"].as_str().unwrap(),
        external_cert
    );

    // 3. Managed login followed by an explicit CLI `--tls-client-cert`/`--tls-client-key`
    // override on `zerocode login` does NOT call the certificate route.
    let f2 = Fixture::new(false).await;
    let out = f2.first_contact().output().await.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f2.cert_requests().await, 1);
    let out = f2.run().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        f2.cert_requests().await,
        1,
        "CLI client certificate override must not request a managed certificate"
    );
}

#[cfg(unix)]
mod interactive {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    struct Terminal {
        master: File,
        child: tokio::process::Child,
        output: Vec<u8>,
    }

    impl Terminal {
        fn spawn(mut cmd: tokio::process::Command, width: u16) -> Self {
            let (mut master, mut slave) = (-1, -1);
            let size = libc::winsize {
                ws_row: 24,
                ws_col: width,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: openpty initializes both descriptors, each owned once below.
            // Linux declares `winp` as `*const winsize`, whereas macOS/BSD declares `*mut winsize`.
            #[cfg(target_os = "linux")]
            let rc = unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::from_ref(&size),
                )
            };
            #[cfg(not(target_os = "linux"))]
            let rc = {
                let mut size = size;
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::from_mut(&mut size),
                    )
                }
            };
            assert_eq!(rc, 0);
            let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
            // SAFETY: these descriptors are live. The child inherits only its
            // slave stdio, not a second copy of the master.
            unsafe {
                for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
                    assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
                }
                assert_eq!(
                    libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK),
                    0
                );
            }
            let child = cmd
                .env("TERM", "xterm-256color")
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::from(slave.try_clone().unwrap()))
                .stderr(Stdio::from(slave))
                .spawn()
                .unwrap();
            Self {
                master,
                child,
                output: Vec::new(),
            }
        }

        fn input(&mut self, bytes: &[u8]) {
            self.master.write_all(bytes).unwrap();
        }

        fn drain(&mut self) {
            let mut buf = [0; 8192];
            loop {
                match self.master.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => self.output.extend_from_slice(&buf[..n]),
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock
                            || e.raw_os_error() == Some(libc::EIO) =>
                    {
                        break;
                    }
                    Err(e) => panic!("read test terminal: {e}"),
                }
            }
        }

        async fn wait_for(&mut self, from: usize, text: &str) {
            tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    self.drain();
                    if self.output[from..]
                        .windows(text.len())
                        .any(|window| window == text.as_bytes())
                    {
                        break;
                    }
                    assert!(
                        self.child.try_wait().unwrap().is_none(),
                        "zerocode exited while waiting for {text:?}"
                    );
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "did not render {text:?}: {}",
                    String::from_utf8_lossy(&self.output[from..])
                )
            });
        }
    }

    #[tokio::test]
    async fn interactive_relogin_retries_without_losing_draft_or_replaying_queue() {
        let scenario = Arc::new(TuiScenario::default());
        let f = Fixture::build(false, false, Some(scenario.clone())).await;
        let output = f.first_contact().output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut config: toml::Value =
            toml::from_str(&std::fs::read_to_string(f.config()).unwrap()).unwrap();
        // Force --connect to select a saved login other than the default.
        config["connection"]["wss"] =
            toml::from_str("uri = 'wss://unused.example/rpc'\ndirect_attempts = 1\n").unwrap();
        std::fs::write(f.config(), toml::to_string(&config).unwrap()).unwrap();

        let mut cmd = f.plain_startup();
        cmd.args(["--connect", &f.target, "--agent", "fixture-agent"]);
        let capture = std::env::var_os("ZC_TEST_RELOGIN_MODAL_CAPTURE");
        let width = capture.as_ref().map_or(50, |_| {
            std::env::var("ZC_TEST_RELOGIN_MODAL_WIDTH")
                .ok()
                .map_or(50, |width| width.parse::<u16>().expect("terminal width"))
        });
        let mut term = Terminal::spawn(cmd, width);
        term.wait_for(0, "Type to chat").await;
        // Hold one prompt open. The fixture declines steering, so later
        // submissions queue behind that turn instead of reaching the daemon.
        term.input(b"\x1b[200~running-turn\x1b[201~\r");
        term.wait_for(0, "(working)").await;
        term.input(b"\x1b[200~queued-one\x1b[201~\r\x1b[200~queued-two\x1b[201~\r\x1bp");
        term.input(b"\x1b[200~keep-my-draft\x1b[201~");
        term.wait_for(0, "keep-my-draft").await;
        assert_eq!(&*scenario.prompts.lock().unwrap(), &["running-turn"]);

        scenario.refuse_health.store(true, Ordering::SeqCst);
        term.wait_for(0, "Esc/q/Q = exit").await;
        assert!(
            term.output
                .windows(b"Enter/l/L = log in again".len())
                .any(|part| part == b"Enter/l/L = log in again")
        );
        scenario.refuse_health.store(false, Ordering::SeqCst);
        if let Some(path) = &capture {
            std::fs::write(path, &term.output).unwrap();
        }
        let mut from = term.output.len();
        scenario.deny_device_poll.store(true, Ordering::SeqCst);
        term.input(b"\r");
        term.wait_for(from, "Sign-in or reconnect failed").await;
        assert_eq!(&*scenario.prompts.lock().unwrap(), &["running-turn"]);

        scenario.deny_device_poll.store(false, Ordering::SeqCst);
        scenario.drop_reconnect.store(1, Ordering::SeqCst);
        from = term.output.len();
        term.input(b"\r");
        term.wait_for(from, "Sign-in or reconnect failed").await;
        assert_eq!(scenario.drop_reconnect.load(Ordering::SeqCst), 0);
        assert_eq!(&*scenario.prompts.lock().unwrap(), &["running-turn"]);

        from = term.output.len();
        term.input(b"\r");
        term.wait_for(from, "keep-my-draft").await;
        term.wait_for(from, "Restored fixture history").await;
        assert_eq!(scenario.resume_count.load(Ordering::SeqCst), 1);
        assert_eq!(f.cert_requests().await, 3);
        assert_eq!(&*scenario.prompts.lock().unwrap(), &["running-turn"]);

        // Release the paused queue once, then let the daemon's normal
        // completion notification drive the second item.
        term.input(b"\x1bp");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                term.drain();
                if scenario.prompts.lock().unwrap().len() >= 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("both queued messages should dispatch");
        term.input(b"\r");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                term.drain();
                if scenario.prompts.lock().unwrap().len() >= 4 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the restored draft should still be editable and sendable");
        assert_eq!(
            &*scenario.prompts.lock().unwrap(),
            &["running-turn", "queued-one", "queued-two", "keep-my-draft"]
        );
        term.child.kill().await.unwrap();
    }
}

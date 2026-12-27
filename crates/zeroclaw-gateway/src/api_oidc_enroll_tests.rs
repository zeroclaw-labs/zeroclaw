//! Router-boundary tests for OIDC-only first contact: no client roster,
//! device record, enrollment listener, or pending pairing code.
use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use std::collections::HashMap;
use tower::ServiceExt as _;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_string_contains, method, path},
};
use zeroclaw_config::pairing::{PairingCodePolicy, PairingGuard};
use zeroclaw_config::schema::{Config, OidcConfig, OidcValidation, PermissionProfileConfig};
use zeroclaw_security::security::auth_provider::{PendingGrant, enrollment::ClientAuthentication};

struct Fixture {
    _dir: tempfile::TempDir,
    _idp: MockServer,
    state: AppState,
    inbound: Arc<GatewayInboundAuth>,
    audit: Arc<AuditLogger>,
    router: Router,
    csr: String,
    device_key: rcgen::KeyPair,
}

impl Fixture {
    async fn new(allow: bool, service: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let _ = rustls::crypto::ring::default_provider().install_default();
        zeroclaw_tls::ensure_server_materials(&dir.path().join("tls"), &[]).unwrap();
        let idp = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": idp.uri(), "introspection_endpoint": format!("{}/introspect",idp.uri()),
                "device_authorization_endpoint": format!("{}/device", idp.uri()),
                "authorization_endpoint": format!("{}/authorize", idp.uri()),
                "token_endpoint": format!("{}/token", idp.uri()),
                "code_challenge_methods_supported": ["S256"]
            })))
            .mount(&idp)
            .await;
        Mock::given(method("POST")).and(path("/introspect")).and(body_string_contains("token=synthetic-access-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "active":true,"token_type":"Bearer", "iss":idp.uri(), "aud":"zeroclaw", "client_id":"desktop", "sub":"new-user", "groups":["users"], "exp":chrono::Utc::now().timestamp()+600
            }))).mount(&idp).await;
        // Keep the installation root distinct from the data dir: secrets are
        // sealed under the install root while TLS and the ledger live in data_dir.
        let install = dir.path().join("install");
        std::fs::create_dir_all(&install).unwrap();
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            config_path: install.join("config.toml"),
            ..Default::default()
        };
        config.wss.enabled = true;
        // Device admission is NOT tied to this separate listener or a code.
        config.enroll.enabled = false;
        config.gateway.require_pairing = true;
        config.gateway.paired_tokens.clear();
        config.users.clear();
        config.permission_profiles.insert(
            "desktop".into(),
            PermissionProfileConfig {
                admin: false,
                allowed_agents: vec!["*".into()],
                allowed_tools: vec!["*".into()],
                grants: if allow {
                    HashMap::from([
                        (Resource::Sessions, vec![Verb::Create, Verb::Read]),
                        (Resource::Tools, vec![Verb::Execute]),
                    ])
                } else {
                    Default::default()
                },
                ..Default::default()
            },
        );
        config.oidc.insert(
            "corp".into(),
            OidcConfig {
                issuer: idp.uri(),
                audience: "zeroclaw".into(),
                client_id: "gateway".into(),
                client_secret: Some("synthetic-secret".into()),
                validation: OidcValidation::Introspection,
                claim_path: "groups".into(),
                profile_map: HashMap::from([("users".into(), "desktop".into())]),
                interactive_clients: if service {
                    vec![]
                } else {
                    vec!["desktop".into()]
                },
                service_clients: if service {
                    vec!["desktop".into()]
                } else {
                    vec![]
                },
                service_profile_map: if service {
                    HashMap::from([("desktop".into(), "desktop".into())])
                } else {
                    Default::default()
                },
                ..Default::default()
            },
        );
        let mut state = crate::api::tests::test_state(config.clone());
        // Empty token list with pairing disabled generates no code. This guard
        // is never consulted for OIDC, even though the gateway config requires
        // pairing for its independent native-token compatibility path.
        let pairing = Arc::new(PairingGuard::new(false, &[], PairingCodePolicy::default()));
        assert!(pairing.pairing_code().is_none());
        state.pairing = pairing.clone();
        let inbound = Arc::new(GatewayInboundAuth::from_config(&config, pairing.clone()).unwrap());
        let audit =
            AuditLogger::open_shared(config.security.audit.clone(), config.data_dir.clone())
                .unwrap();
        let router = routes(inbound.clone(), Some(audit.clone()), None).with_state(state.clone());
        let device_key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        let csr = params
            .serialize_request(&device_key)
            .unwrap()
            .pem()
            .unwrap();
        assert!(pairing.pairing_code().is_none());
        Self {
            _dir: dir,
            _idp: idp,
            state,
            inbound,
            audit,
            router,
            csr,
            device_key,
        }
    }

    fn enable_device_refresh(&self) {
        let mut config = self.state.config.read().clone();
        config.oidc.get_mut("corp").unwrap().device_refresh = true;
        self.state.config_authority.publish_for_test(config);
    }

    fn request(&self, token: Option<&str>) -> Request<Body> {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/oidc/corp/certificate")
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let mut request = request
            .body(Body::from(
                serde_json::json!({"csr_pem":self.csr}).to_string(),
            ))
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
        request
    }

    fn ledger(&self) -> CertLedger {
        CertLedger::open(&self.state.config.read().data_dir, Some(self.audit.clone())).unwrap()
    }
}

#[tokio::test]
async fn previously_unknown_human_bootstraps_without_pairing_or_enroll_listener() {
    let f = Fixture::new(true, false).await;
    assert!(f.ledger().list_active().unwrap().is_empty());
    assert!(f.state.config.read().users.is_empty());
    assert!(f.state.pairing.pairing_code().is_none());
    assert!(!f.state.config.read().enroll.enabled);
    let response = f
        .router
        .clone()
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(body["device_id"].as_str().unwrap().starts_with("dev_"));
    assert!(body.get("key_pem").is_none());
    assert!(body.get("pairing_code").is_none());
    assert_eq!(
        zeroclaw_tls::single_cert_pem_sha256_fingerprint(body["ca_chain_pem"].as_str().unwrap())
            .unwrap(),
        zeroclaw_tls::single_cert_pem_sha256_fingerprint(
            &std::fs::read_to_string(f.state.config.read().data_dir.join("tls/ca.crt")).unwrap()
        )
        .unwrap()
    );
    // The certificate created from a previously unknown key is actually
    // admitted by the unchanged mandatory-mTLS builder, not just valid JSON.
    let tls_dir = f.state.config.read().data_dir.join("tls");
    let issued_path = f._dir.path().join("received-client.crt");
    std::fs::write(&issued_path, body["cert_pem"].as_str().unwrap()).unwrap();
    let acceptor = zeroclaw_tls::build_mtls_acceptor(
        tls_dir.join("server.crt").to_str().unwrap(),
        tls_dir.join("server.key").to_str().unwrap(),
        tls_dir.join("ca.crt").to_str().unwrap(),
        &[],
        "",
    )
    .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = zeroclaw_spawn::spawn!(async move {
        let (stream, _) = listener.accept().await.unwrap();
        acceptor.accept(stream).await.unwrap()
    });
    let mut roots = rustls::RootCertStore::empty();
    for ca in zeroclaw_tls::load_certs(tls_dir.join("ca.crt").to_str().unwrap()).unwrap() {
        roots.add(ca).unwrap();
    }
    let tls = rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_root_certificates(roots)
        .with_client_auth_cert(
            zeroclaw_tls::load_certs(issued_path.to_str().unwrap()).unwrap(),
            rustls::pki_types::PrivateKeyDer::Pkcs8(f.device_key.serialize_der().into()),
        )
        .unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    let client = connector
        .connect(
            rustls::pki_types::ServerName::try_from("127.0.0.1".to_string()).unwrap(),
            tcp,
        )
        .await
        .unwrap();
    let server = server.await.unwrap();
    assert_eq!(
        client.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    drop(server);
    let records = f.ledger().list_active().unwrap();
    assert_eq!(records.len(), 1);
    let principal = zeroclaw_api::principal::PrincipalId::for_oidc(&f._idp.uri(), "new-user");
    assert_eq!(records[0].actor, principal.as_str());
    assert!(records[0].token_hash.is_empty());
    assert_eq!(records[0].device_id, body["device_id"]);
    assert!(
        zeroclaw_runtime::security::audit::verify_chain(
            &f.state.config.read().data_dir.join("audit.log")
        )
        .unwrap()
            >= 2
    );
}

async fn send_enrollment(
    router: &Router,
    method: &str,
    uri: &str,
    body: Body,
    cookie: Option<&str>,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))));
    if let Some(cookie) = cookie {
        request = request.header("cookie", cookie);
    }
    router
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap()
}

impl Fixture {
    async fn mount_enrollment(&self) {
        Mock::given(method("POST"))
            .and(path("/device"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "device_code": "laptop-code",
                "user_code": "SYNTHETIC",
                "verification_uri": format!("{}/verify", self._idp.uri()),
                "expires_in": 600
            })))
            .mount(&self._idp)
            .await;
        for (form, access, refresh) in [
            ("device_code=laptop-code", "at-laptop", "rt-laptop"),
            ("code=phone-code", "at-phone", "rt-phone"),
        ] {
            Mock::given(method("POST"))
                .and(path("/token"))
                .and(body_string_contains(form))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": access, "token_type": "Bearer",
                    "refresh_token": refresh, "expires_in": 600,
                })))
                .mount(&self._idp)
                .await;
            Mock::given(method("POST"))
                .and(path("/introspect"))
                .and(body_string_contains(format!("token={access}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "active": true, "token_type": "Bearer", "iss": self._idp.uri(),
                    "aud": "zeroclaw", "client_id": "desktop", "sub": "new-user",
                    "groups": ["users"], "exp": chrono::Utc::now().timestamp() + 600,
                })))
                .mount(&self._idp)
                .await;
        }
    }

    async fn issue(&self, router: &Router, bearer: &str) -> String {
        let response = router
            .clone()
            .oneshot(self.request(Some(bearer)))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body.get("refresh_token").is_none());
        body["device_id"].as_str().unwrap().to_owned()
    }
}

fn current_incarnation(f: &Fixture) -> String {
    seed_current_provider(f);
    let binding = zeroclaw_runtime::rpc::auth::OidcBinding::of(&f.state.config.read().oidc["corp"]);
    CertLedger::open(&f.state.config.read().data_dir, None)
        .unwrap()
        .lookup_refresh_provider_binding(
            &zeroclaw_security::security::cert_ledger::RefreshProviderBinding {
                alias: "corp".into(),
                issuer: binding.issuer,
                client_id: binding.client_id,
            },
        )
        .unwrap()
        .unwrap()
}

fn seed_current_provider(f: &Fixture) {
    let binding = zeroclaw_runtime::rpc::auth::OidcBinding::of(&f.state.config.read().oidc["corp"]);
    let ledger = CertLedger::open(&f.state.config.read().data_dir, None).unwrap();
    ledger
        .reconcile_refresh_provider_bindings(&[
            zeroclaw_security::security::cert_ledger::RefreshProviderBinding {
                alias: "corp".into(),
                issuer: binding.issuer,
                client_id: binding.client_id,
            },
        ])
        .unwrap();
}

async fn device_start(router: &Router) {
    let response = send_enrollment(
        router,
        "POST",
        "/api/oidc/corp/device/start",
        Body::from("{}"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["device_code"], "laptop-code");
}

async fn device_poll(router: &Router) {
    let response = send_enrollment(
        router,
        "POST",
        "/api/oidc/corp/device/poll",
        Body::from(r#"{"device_code":"laptop-code"}"#),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(!String::from_utf8_lossy(&bytes).contains("rt-laptop"));
    let poll: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(poll["token"]["access_token"], "at-laptop");
    assert!(poll["token"].get("refresh_token").is_none());
}

#[tokio::test]
async fn interleaved_device_and_browser_sign_ins_attach_only_their_own_grants() {
    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    f.mount_enrollment().await;
    seed_current_provider(&f);
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let router = super::routes(f.inbound.clone(), Some(f.audit.clone()), Some(handoff))
        .with_state(f.state.clone());

    device_start(&router).await;
    let login = send_enrollment(&router, "GET", "/oidc/login/corp", Body::empty(), None).await;
    assert_eq!(login.status(), StatusCode::TEMPORARY_REDIRECT);
    let location =
        reqwest::Url::parse(login.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    let flow = location
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1;
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    device_poll(&router).await;
    let response = send_enrollment(
        &router,
        "GET",
        &format!("/oidc/callback?code=phone-code&state={flow}"),
        Body::empty(),
        Some(cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let page = String::from_utf8_lossy(&bytes);
    assert!(page.contains("at-phone"));
    assert!(!page.contains("rt-phone"));

    let store = SecretStore::new(&f.state.config.read().install_root_dir(), true);
    for (access, refresh, auth) in [
        (
            "at-phone",
            "rt-phone",
            ClientAuthentication::AUTHORIZATION_CODE,
        ),
        ("at-laptop", "rt-laptop", ClientAuthentication::DEVICE_GRANT),
    ] {
        let id = f.issue(&router, access).await;
        let grant = f
            .ledger()
            .refresh_grant("corp", &id)
            .unwrap()
            .expect("the certificate owns its sign-in grant");
        assert_eq!(
            grant.binding().principal,
            zeroclaw_api::principal::PrincipalId::for_oidc(&f._idp.uri(), "new-user")
        );
        assert_eq!(grant.client_auth(), auth);
        assert_eq!(grant.unseal(&store).unwrap().as_str(), refresh);
        let second = f.issue(&router, access).await;
        assert!(f.ledger().refresh_grant("corp", &second).unwrap().is_none());
    }
}

#[tokio::test]
async fn device_poll_without_a_live_start_still_returns_the_access_token() {
    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    f.mount_enrollment().await;
    seed_current_provider(&f);
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let router = super::routes(
        f.inbound.clone(),
        Some(f.audit.clone()),
        Some(handoff.clone()),
    )
    .with_state(f.state.clone());
    device_poll(&router).await;
    assert!(handoff.pending.is_empty());
    let id = f.issue(&router, "at-laptop").await;
    assert!(f.ledger().refresh_grant("corp", &id).unwrap().is_none());
}

#[tokio::test]
async fn production_policy_discards_enrollment_refresh_tokens_despite_encryption() {
    let f = Fixture::new(true, false).await;
    f.mount_enrollment().await;
    seed_current_provider(&f);
    assert!(f.state.config.read().secrets.encrypt);
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let router = super::routes(
        f.inbound.clone(),
        Some(f.audit.clone()),
        Some(handoff.clone()),
    )
    .with_state(f.state.clone());
    device_start(&router).await;
    device_poll(&router).await;
    assert!(handoff.pending.is_empty());
    let id = f.issue(&router, "at-laptop").await;
    assert!(f.ledger().refresh_grant("corp", &id).unwrap().is_none());
}

#[tokio::test]
async fn device_poll_keeps_the_access_token_when_verification_refuses_staging() {
    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    f.mount_enrollment().await;
    seed_current_provider(&f);
    Mock::given(method("POST"))
        .and(path("/introspect"))
        .and(body_string_contains("token=at-laptop"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"active": false})),
        )
        .with_priority(1)
        .expect(1)
        .mount(&f._idp)
        .await;
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let router = super::routes(
        f.inbound.clone(),
        Some(f.audit.clone()),
        Some(handoff.clone()),
    )
    .with_state(f.state.clone());
    device_start(&router).await;
    device_poll(&router).await;
    assert!(handoff.pending.is_empty());
}

#[tokio::test]
async fn pending_device_grant_expires_with_verified_token_even_without_expires_in() {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    let handoff = RefreshHandoff::new(f.inbound.clone());
    let binding = zeroclaw_runtime::rpc::auth::OidcBinding::of(&f.state.config.read().oidc["corp"]);
    let expiry = chrono::Utc::now().timestamp() as u64 + 3;
    Mock::given(method("POST"))
        .and(path("/introspect"))
        .and(body_string_contains("token=synthetic-access-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "active": true, "token_type": "Bearer", "iss": f._idp.uri(),
            "aud": "zeroclaw", "client_id": "desktop", "sub": "new-user",
            "groups": ["users"], "exp": expiry,
        })))
        .with_priority(1)
        .mount(&f._idp)
        .await;
    let mut token = serde_json::from_value(serde_json::json!({
        "access_token": "synthetic-access-token", "token_type": "Bearer",
        "refresh_token": "synthetic-refresh-token",
    }))
    .unwrap();
    handoff
        .stage(
            &f.state,
            "corp",
            &binding,
            &mut token,
            ClientAuthentication::DEVICE_GRANT,
            std::time::Instant::now() + Duration::from_secs(600),
            current_incarnation(&f).as_str(),
        )
        .await;
    assert_eq!(handoff.pending.len(), 1, "verified grant initially stages");

    let expiry = UNIX_EPOCH + Duration::from_secs(expiry);
    tokio::time::sleep(expiry.duration_since(SystemTime::now()).unwrap_or_default()).await;
    // Claim at the store boundary: the HTTP route would already refuse the
    // expired bearer and would not exercise the pending-grant lifetime.
    assert!(
        handoff
            .pending
            .claim(
                &token.access_token,
                &GrantBinding {
                    alias: "corp".into(),
                    principal: zeroclaw_api::principal::PrincipalId::for_oidc(
                        &binding.issuer,
                        "new-user"
                    ),
                    issuer: binding.issuer,
                    client_id: binding.client_id,
                },
            )
            .is_none(),
        "grant expires with the verified token, not the flow"
    );
}

#[tokio::test]
async fn profile_unmapped_after_token_verification_cannot_stage_a_grant() {
    use crate::oidc_refresh_handoff::STAGING_VERIFIED;

    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    f.mount_enrollment().await;
    seed_current_provider(&f);
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let router = super::routes(
        f.inbound.clone(),
        Some(f.audit.clone()),
        Some(handoff.clone()),
    )
    .with_state(f.state.clone());
    device_start(&router).await;
    let writer = f.state.begin_config_commit().await.unwrap();
    let verified = Arc::new(tokio::sync::Notify::new());
    let publish = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), verified.notified())
            .await
            .expect("poll verified its access token before waiting for the config writer");
        let mut next = writer.current_config();
        // Leave the alias, its issuer/client and encryption unchanged. The
        // existing group no longer maps to a profile; eligibility alone is
        // not enough to detect this authorization change.
        let provider = next.oidc.get_mut("corp").unwrap();
        let profile = provider.profile_map.remove("users").unwrap();
        provider.profile_map.insert("other-group".into(), profile);
        writer
            .publish(writer.next_revision().unwrap(), next.clone())
            .unwrap();
        f.inbound.publish_persisted(&next).unwrap();
        drop(writer);
    };
    tokio::join!(
        STAGING_VERIFIED.scope(Arc::clone(&verified), device_poll(&router)),
        publish
    );
    assert!(
        handoff.pending.is_empty(),
        "the stale authorization must not stage a grant"
    );
}

#[tokio::test]
async fn dashboard_sign_in_does_not_stage_a_grant_for_an_eligible_provider() {
    use crate::dashboard_session::{DashboardAuth, DashboardSessions};
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    f.mount_enrollment().await;
    seed_current_provider(&f); // Supplies introspection for at-phone.
    let mut config = f.state.config.read().clone();
    config.gateway.dashboard_sign_in.oidc = vec!["corp".into()];
    let state = crate::api::tests::test_state(config);
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let auth = Arc::new(DashboardAuth::new(
        Arc::new(DashboardSessions::default()),
        f.inbound.clone(),
    ));
    let router = super::routes(
        f.inbound.clone(),
        Some(f.audit.clone()),
        Some(handoff.clone()),
    )
    .layer(Extension(auth))
    .with_state(state);
    let login = send_enrollment(&router, "GET", "/auth/sign-in/corp", Body::empty(), None).await;
    assert_eq!(login.status(), StatusCode::TEMPORARY_REDIRECT);
    let location =
        reqwest::Url::parse(login.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    let query: HashMap<_, _> = location.query_pairs().collect();
    let cookie = login.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let claims = serde_json::json!({
        "iss": f._idp.uri(), "aud": "gateway", "sub": "new-user",
        "exp": chrono::Utc::now().timestamp() + 600, "nonce": query["nonce"],
    });
    let id_token = format!(
        "eyJhbGciOiJSUzI1NiJ9.{}.c2ln",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("code=dashboard-code"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "at-phone", "token_type": "Bearer", "expires_in": 600,
            "refresh_token": "rt-dashboard", "id_token": id_token,
        })))
        .mount(&f._idp)
        .await;
    let response = send_enrollment(
        &router,
        "GET",
        &format!(
            "/oidc/callback?code=dashboard-code&state={}",
            query["state"]
        ),
        Body::empty(),
        Some(cookie),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert!(!String::from_utf8_lossy(&bytes).contains("rt-dashboard"));
    assert!(handoff.pending.is_empty());
    let id = f.issue(&router, "at-phone").await;
    assert!(f.ledger().refresh_grant("corp", &id).unwrap().is_none());
}

#[tokio::test]
async fn restoring_a_provider_cannot_claim_an_older_pending_grant() {
    let f = Fixture::new(true, false).await;
    f.mount_enrollment().await;
    seed_current_provider(&f);
    let ledger = CertLedger::open(f.state.config.read().data_dir.as_path(), None).unwrap();
    let binding = zeroclaw_runtime::rpc::auth::OidcBinding::of(&f.state.config.read().oidc["corp"]);
    ledger
        .reconcile_refresh_provider_bindings(&[
            zeroclaw_security::security::cert_ledger::RefreshProviderBinding {
                alias: "corp".into(),
                issuer: binding.issuer.clone(),
                client_id: binding.client_id.clone(),
            },
        ])
        .unwrap();
    let original = ledger
        .lookup_refresh_provider_binding(
            &zeroclaw_security::security::cert_ledger::RefreshProviderBinding {
                alias: "corp".into(),
                issuer: binding.issuer.clone(),
                client_id: binding.client_id,
            },
        )
        .unwrap()
        .expect("the flow starts against a current incarnation");
    f.enable_device_refresh();
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let router = super::routes(f.inbound.clone(), Some(f.audit.clone()), Some(handoff))
        .with_state(f.state.clone());
    device_start(&router).await;

    let mut changed = f.state.config.read().clone();
    changed.oidc.get_mut("corp").unwrap().issuer = "https://other.example".into();
    ledger
        .reconcile_refresh_provider_bindings(&[
            zeroclaw_security::security::cert_ledger::RefreshProviderBinding {
                alias: "corp".into(),
                issuer: changed.oidc["corp"].issuer.clone(),
                client_id: changed.oidc["corp"].effective_client_id().to_owned(),
            },
        ])
        .unwrap();
    let restored = f.state.config.read().clone();
    ledger
        .reconcile_refresh_provider_bindings(&[
            zeroclaw_security::security::cert_ledger::RefreshProviderBinding {
                alias: "corp".into(),
                issuer: restored.oidc["corp"].issuer.clone(),
                client_id: restored.oidc["corp"].effective_client_id().to_owned(),
            },
        ])
        .unwrap();
    let current = ledger
        .lookup_refresh_provider_binding(
            &zeroclaw_security::security::cert_ledger::RefreshProviderBinding {
                alias: "corp".into(),
                issuer: restored.oidc["corp"].issuer.clone(),
                client_id: restored.oidc["corp"].effective_client_id().to_owned(),
            },
        )
        .unwrap()
        .unwrap();
    assert_ne!(original, current, "restoration must mint a new incarnation");

    device_poll(&router).await;
    let id = f.issue(&router, "at-laptop").await;
    assert!(
        f.ledger().refresh_grant("corp", &id).unwrap().is_none(),
        "the old pending sign-in must not inherit the restored incarnation"
    );
}

#[tokio::test]
async fn a_signed_in_refresh_grant_is_claimed_sealed_and_never_returned() {
    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let issuer = f._idp.uri();
    let principal = zeroclaw_api::principal::PrincipalId::for_oidc(&issuer, "new-user");
    assert!(handoff.pending.hold(
        "synthetic-access-token",
        PendingGrant::new(
            GrantBinding {
                alias: "corp".into(),
                issuer: issuer.clone(),
                client_id: "gateway".into(),
                principal: principal.clone(),
            },
            ClientAuthentication::ClientSecretPost,
            "synthetic-refresh-token".into(),
            current_incarnation(&f).as_str(),
        ),
        std::time::Duration::from_secs(300),
    ));
    let router = routes(
        f.inbound.clone(),
        Some(f.audit.clone()),
        Some(handoff.clone()),
    )
    .with_state(f.state.clone());
    let response = router
        .clone()
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&text).unwrap();
    // The client never receives a refresh token; only the daemon holds it.
    assert!(body.get("refresh_token").is_none());
    assert!(!String::from_utf8_lossy(&text).contains("synthetic-refresh-token"));
    // The grant was stored for the issued device in the issuance transaction.
    let device_id = body["device_id"].as_str().unwrap();
    let stored = f
        .ledger()
        .refresh_grant("corp", device_id)
        .unwrap()
        .expect("the claimed grant is stored with the certificate");
    assert_eq!(stored.binding().principal, principal);
    assert_eq!(stored.binding().issuer, issuer);
    // The stored value is sealed, and unseals through the daemon's store,
    // which is rooted at the installation directory rather than the data dir.
    let install_root = f.state.config.read().install_root_dir();
    let data_dir = f.state.config.read().data_dir.clone();
    assert_ne!(
        install_root, data_dir,
        "fixture must keep the install root separate from the data dir"
    );
    let store = SecretStore::new(&install_root, true);
    assert_eq!(
        stored.unseal(&store).unwrap().as_str(),
        "synthetic-refresh-token"
    );
    // The sealing key lives beside the config, never in the data dir.
    assert!(
        install_root.join(".secret_key").is_file(),
        "sealing key is created under the installation root"
    );
    assert!(
        !data_dir.join(".secret_key").exists(),
        "the data dir must not hold the sealing key"
    );
    assert!(
        handoff.pending.is_empty(),
        "the claim spends the pending grant"
    );

    // Claimed once: the same bearer cannot attach a grant to a second device.
    let second = router
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let second_body: serde_json::Value =
        serde_json::from_slice(&second.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let second_device = second_body["device_id"].as_str().unwrap();
    assert_ne!(second_device, device_id);
    assert!(
        f.ledger()
            .refresh_grant("corp", second_device)
            .unwrap()
            .is_none(),
        "a spent grant must not be reissued to another device"
    );
}

#[tokio::test]
async fn a_pending_grant_for_another_principal_is_dropped_certificate_only() {
    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let issuer = f._idp.uri();
    assert!(handoff.pending.hold(
        "synthetic-access-token",
        PendingGrant::new(
            GrantBinding {
                alias: "corp".into(),
                issuer: issuer.clone(),
                client_id: "gateway".into(),
                // Same provider and client, different subject: not this bearer.
                principal: zeroclaw_api::principal::PrincipalId::for_oidc(&issuer, "someone-else"),
            },
            ClientAuthentication::ClientSecretPost,
            "synthetic-refresh-token".into(),
            current_incarnation(&f).as_str(),
        ),
        std::time::Duration::from_secs(300),
    ));
    let router = routes(
        f.inbound.clone(),
        Some(f.audit.clone()),
        Some(handoff.clone()),
    )
    .with_state(f.state.clone());
    let response = router
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let device_id = body["device_id"].as_str().unwrap();
    assert!(
        f.ledger()
            .refresh_grant("corp", device_id)
            .unwrap()
            .is_none()
    );
    // The mismatch fails closed by dropping the grant rather than keeping it.
    assert!(handoff.pending.is_empty());
}

#[tokio::test]
async fn refusing_to_store_plaintext_leaves_a_certificate_without_a_grant() {
    let f = Fixture::new(true, false).await;
    f.enable_device_refresh();
    let handoff = Arc::new(RefreshHandoff::new(f.inbound.clone()));
    let issuer = f._idp.uri();
    assert!(handoff.pending.hold(
        "synthetic-access-token",
        PendingGrant::new(
            GrantBinding {
                alias: "corp".into(),
                issuer: issuer.clone(),
                client_id: "gateway".into(),
                principal: zeroclaw_api::principal::PrincipalId::for_oidc(&issuer, "new-user"),
            },
            ClientAuthentication::ClientSecretPost,
            "synthetic-refresh-token".into(),
            current_incarnation(&f).as_str(),
        ),
        std::time::Duration::from_secs(300),
    ));
    let mut cfg = f.state.config.read().clone();
    cfg.secrets.encrypt = false;
    let mut state = crate::api::tests::test_state(cfg.clone());
    state.pairing = f.state.pairing.clone();
    let router = routes(f.inbound.clone(), Some(f.audit.clone()), Some(handoff)).with_state(state);
    let response = router
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert!(
        f.ledger()
            .refresh_grant("corp", body["device_id"].as_str().unwrap())
            .unwrap()
            .is_none(),
        "a refresh token must never be stored unencrypted"
    );
}

#[tokio::test]
async fn missing_credentials_insufficient_grants_and_service_tokens_cannot_issue() {
    for (allow, service, token, status) in [
        (true, false, None, StatusCode::UNAUTHORIZED),
        (
            true,
            false,
            Some("native-or-invalid-token"),
            StatusCode::UNAUTHORIZED,
        ),
        (
            false,
            false,
            Some("synthetic-access-token"),
            StatusCode::FORBIDDEN,
        ),
        (
            true,
            true,
            Some("synthetic-access-token"),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let f = Fixture::new(allow, service).await;
        let response = f.router.clone().oneshot(f.request(token)).await.unwrap();
        assert_eq!(response.status(), status);
        assert!(f.ledger().list_active().unwrap().is_empty());
    }
}

#[tokio::test]
async fn provider_revocation_static_pins_and_unavailable_audit_fail_closed() {
    let f = Fixture::new(true, false).await;
    let mut cfg = f.state.config.read().clone();
    cfg.oidc.clear();
    f.inbound.publish_persisted(&cfg).unwrap();
    let response = f
        .router
        .clone()
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(f.ledger().list_active().unwrap().is_empty());

    let f = Fixture::new(true, false).await;
    let mut pinned = f.state.config.read().clone();
    pinned.wss.client_auth = Some(zeroclaw_config::schema::WssClientAuthConfig {
        pinned_certs: vec!["test-static-pin".into()],
        ..Default::default()
    });
    let state = crate::api::tests::test_state(pinned);
    let router = routes(f.inbound.clone(), Some(f.audit.clone()), None).with_state(state);
    let response = router
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(f.ledger().list_active().unwrap().is_empty());

    let f = Fixture::new(true, false).await;
    let no_audit = routes(f.inbound.clone(), None, None).with_state(f.state.clone());
    let response = no_audit
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(f.ledger().list_active().unwrap().is_empty());
}

#[tokio::test]
async fn provider_revoked_during_verification_cannot_publish_a_certificate() {
    let f = Fixture::new(true, false).await;
    let began = Arc::new(tokio::sync::Notify::new());
    let notify = began.clone();
    Mock::given(method("POST")).and(path("/introspect"))
        .respond_with(move |_: &wiremock::Request| {
            notify.notify_one();
            ResponseTemplate::new(200).set_delay(std::time::Duration::from_millis(100))
                .set_body_json(serde_json::json!({
                    "active":true,"token_type":"Bearer", "aud":"zeroclaw", "client_id":"desktop", "sub":"new-user", "groups":["users"], "exp":chrono::Utc::now().timestamp()+600
                }))
        }).with_priority(1).mount(&f._idp).await;
    let router = f.router.clone();
    let request = f.request(Some("synthetic-access-token"));
    let result = zeroclaw_spawn::spawn!(async move { router.oneshot(request).await.unwrap() });
    began.notified().await;
    let mut revoked = f.state.config.read().clone();
    revoked.oidc.clear();
    f.inbound.publish_persisted(&revoked).unwrap();
    let response = result.await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(f.ledger().list_active().unwrap().is_empty());
}

#[tokio::test]
async fn remote_cleartext_cannot_obtain_a_device_even_with_a_valid_bearer() {
    let f = Fixture::new(true, false).await;
    let mut request = f.request(Some("synthetic-access-token"));
    request
        .headers_mut()
        .insert(header::HOST, "daemon.example".parse().unwrap());
    request
        .headers_mut()
        .insert("x-forwarded-proto", "https".parse().unwrap());
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([203, 0, 113, 9], 12345))));
    let response = f.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        f._idp.received_requests().await.unwrap().is_empty(),
        "must refuse before disclosing bearer to IdP"
    );
    assert!(f.ledger().list_active().unwrap().is_empty());
}

#[tokio::test]
async fn session_creator_needs_an_agent_selector_to_bootstrap() {
    let f = Fixture::new(true, false).await;
    let mut config = f.state.config.read().clone();
    config
        .permission_profiles
        .get_mut("desktop")
        .unwrap()
        .allowed_agents
        .clear();
    f.inbound.publish_persisted(&config).unwrap();
    let response = f
        .router
        .clone()
        .oneshot(f.request(Some("synthetic-access-token")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(f.ledger().list_active().unwrap().is_empty());
}

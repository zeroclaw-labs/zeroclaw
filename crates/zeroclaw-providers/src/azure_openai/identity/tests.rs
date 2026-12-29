use super::*;
use axum::{Json, Router, body::Bytes, http::HeaderMap, routing::post};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn managed_identity_uses_the_expected_app_service_and_imds_requests() -> Result<()> {
    let server = MockServer::start().await;
    for (version, name, value, client_id) in [
        (
            "2019-08-01",
            "X-IDENTITY-HEADER",
            "test-header",
            Some("test-client"),
        ),
        ("2018-02-01", "Metadata", "true", None),
    ] {
        let mut mock = Mock::given(method("GET"))
            .and(path("/token"))
            .and(header(name, value))
            .and(query_param("api-version", version))
            .and(query_param("resource", RESOURCE));
        if let Some(client_id) = client_id {
            mock = mock.and(query_param("client_id", client_id));
        }
        mock.respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": "synthetic-token",
            "expires_on": (Utc::now().timestamp() + 3600).to_string(),
        })))
        .expect(1)
        .mount(&server)
        .await;

        let endpoint = if name == "X-IDENTITY-HEADER" {
            format!("http://localhost:{}/token", server.address().port())
        } else {
            format!("{}/token", server.uri())
        };
        let token = managed_token(
            &endpoint,
            version,
            (name, HeaderValue::from_static(value)),
            client_id,
            MANAGED_TOKEN_TIMEOUT,
        )
        .await?;
        assert_eq!(token.header, "Bearer synthetic-token");
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let imds_url = &requests[1].url;
    assert!(imds_url.query_pairs().all(|(key, _)| key != "client_id"));
    assert!(!requests[1].headers.contains_key("X-IDENTITY-HEADER"));
    assert!(!requests[0].headers.contains_key("Metadata"));
    Ok(())
}

#[tokio::test]
async fn token_response_body_is_capped() -> Result<()> {
    let cap = usize::try_from(MAX_TOKEN_RESPONSE_BYTES)?;
    for (route, padding) in [("/under", cap - 1024), ("/over", cap)] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "synthetic-token",
                "expires_on": (Utc::now().timestamp() + 3600).to_string(),
                "padding": "x".repeat(padding),
            })))
            .mount(&server)
            .await;

        let result = managed_token(
            &format!("{}{route}", server.uri()),
            "2018-02-01",
            ("Metadata", HeaderValue::from_static("true")),
            None,
            MANAGED_TOKEN_TIMEOUT,
        )
        .await;
        if route == "/under" {
            assert_eq!(result?.header, "Bearer synthetic-token");
        } else {
            let error = result
                .err()
                .expect("a body past the cap is not a token response");
            assert!(error.to_string().contains("Invalid Azure"), "{error:#}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn managed_identity_retries_a_transient_status_and_refuses_redirects() -> Result<()> {
    let server = MockServer::start().await;
    let count = AtomicUsize::new(0);
    Mock::given(path("/retry"))
        .respond_with(move |_: &wiremock::Request| {
            if count.fetch_add(1, Ordering::Relaxed) == 0 {
                ResponseTemplate::new(429)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "synthetic-token",
                    "expires_on": (Utc::now().timestamp() + 3600).to_string(),
                }))
            }
        })
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(path("/redirect"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/target"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/target"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;

    let fetch = |path: &str| {
        let endpoint = format!("{}{}", server.uri(), path);
        async move {
            managed_token(
                &endpoint,
                "2019-08-01",
                ("X-IDENTITY-HEADER", HeaderValue::from_static("test-header")),
                None,
                MANAGED_TOKEN_TIMEOUT,
            )
            .await
        }
    };
    assert_eq!(fetch("/retry").await?.header, "Bearer synthetic-token");
    let error = fetch("/redirect").await.err().unwrap();
    assert_eq!(
        error
            .downcast_ref::<crate::reliable::ProviderHttpError>()
            .unwrap()
            .status(),
        302
    );
    Ok(())
}

#[tokio::test]
async fn managed_identity_deadline_covers_retry_backoff_and_requests() -> Result<()> {
    let server = MockServer::start().await;
    let count = AtomicUsize::new(0);
    Mock::given(path("/token"))
        .respond_with(move |_: &wiremock::Request| {
            if count.fetch_add(1, Ordering::Relaxed) == 0 {
                ResponseTemplate::new(429)
            } else {
                ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
            }
        })
        .expect(2)
        .mount(&server)
        .await;

    let endpoint = format!("{}/token", server.uri());
    let error = tokio::time::timeout(
        Duration::from_millis(3750),
        managed_token(
            &endpoint,
            "2019-08-01",
            ("X-IDENTITY-HEADER", HeaderValue::from_static("test-header")),
            None,
            Duration::from_secs(3),
        ),
    )
    .await?
    .err()
    .unwrap();
    assert!(
        error
            .downcast_ref::<tokio::time::error::Elapsed>()
            .is_some()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    Ok(())
}

#[test]
fn managed_identity_endpoint_restricts_plaintext_to_local_addresses() {
    for endpoint in [
        IMDS,
        "http://169.254.170.2:8080/token",
        "http://127.0.0.1:8080/token",
        "http://localhost:8080/token",
        "http://[::1]:8080/token",
        "http://[fe80::1]:8080/token",
        "https://identity.example/token",
    ] {
        assert!(managed_endpoint(endpoint).is_ok(), "{endpoint}");
    }
    for endpoint in [
        "http://identity.example/token",
        "http://localhost.example/token",
        "http://10.0.0.1/token",
        "http://[fc00::1]/token",
        "ftp://127.0.0.1/token",
        "https://user@identity.example/token",
        "http://localhost/token#fragment",
        "/token",
    ] {
        let error = managed_endpoint(endpoint).unwrap_err();
        assert!(error.to_string().contains("IDENTITY_ENDPOINT"));
        assert!(!error.to_string().contains(endpoint));
    }
}

#[tokio::test]
async fn workload_exchange_rereads_the_rotated_assertion() -> Result<()> {
    let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/tenant/oauth2/v2.0/token",
        post(move |headers: HeaderMap, body: Bytes| {
            let observed_tx = observed_tx.clone();
            async move {
                observed_tx.send((headers, body)).unwrap();
                Json(json!({"access_token": "synthetic-token", "expires_in": 3600}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!(
        "http://{}/tenant/oauth2/v2.0/token",
        listener.local_addr()?
    ))?;
    let server = zeroclaw_spawn::spawn!(async move { axum::serve(listener, app).await });
    let _server = scopeguard::guard(server, |server| server.abort());
    let client = token_client().no_proxy().build()?;
    let file = tempfile::NamedTempFile::new()?;

    for assertion in ["before+rotation", "after+rotation"] {
        std::fs::write(file.path(), assertion)?;
        let token = workload_token(&client, url.clone(), "test-client", file.path()).await?;
        assert_eq!(token.header, "Bearer synthetic-token");
        let (headers, body) = observed_rx.try_recv()?;
        assert_eq!(headers["content-type"], "application/x-www-form-urlencoded");
        let mut form = Url::parse("https://example.invalid")?;
        form.set_query(Some(std::str::from_utf8(&body)?));
        let form: std::collections::HashMap<_, _> = form.query_pairs().into_owned().collect();
        assert_eq!(form["client_id"], "test-client");
        assert_eq!(form["scope"], SCOPE);
        assert_eq!(form["grant_type"], "client_credentials");
        assert_eq!(
            form["client_assertion_type"],
            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer"
        );
        assert_eq!(form["client_assertion"], assertion);
    }
    assert!(workload_url(Some("http://example.invalid"), "tenant").is_err());
    assert_eq!(
        workload_url(None, "tenant")?.as_str(),
        "https://login.microsoftonline.com/tenant/oauth2/v2.0/token"
    );
    Ok(())
}

#[tokio::test]
async fn concurrent_requests_share_an_alias_refresh() -> Result<()> {
    struct CountingSource(Arc<AtomicUsize>);

    #[async_trait]
    impl TokenSource for CountingSource {
        async fn fetch(&self) -> Result<AccessToken> {
            tokio::task::yield_now().await;
            let number = self.0.fetch_add(1, Ordering::Relaxed) + 1;
            AccessToken::new(
                &format!("synthetic-token-{number}"),
                Utc::now().timestamp() + 3600,
            )
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let cache = TokenCache::new(Box::new(CountingSource(Arc::clone(&calls))));
    assert_eq!(cache.header("test").await?, "Bearer synthetic-token-1");
    assert_eq!(cache.header("test").await?, "Bearer synthetic-token-1");
    {
        let mut cached = cache.cached();
        let token = cached.as_mut().unwrap();
        token.expires_at = Utc::now().timestamp() - 1;
        token.refresh_at = token.expires_at;
    }

    let (first, second, third) = tokio::try_join!(
        cache.header("test"),
        cache.header("test"),
        cache.header("test")
    )?;
    for header in [first, second, third] {
        assert_eq!(header, "Bearer synthetic-token-2");
        assert!(header.is_sensitive());
    }
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let second_alias = TokenCache::new(Box::new(CountingSource(Arc::clone(&calls))));
    assert_eq!(
        second_alias.header("test").await?,
        "Bearer synthetic-token-3"
    );
    Ok(())
}

#[tokio::test]
async fn a_slow_refresh_does_not_block_callers_with_an_unexpired_token() -> Result<()> {
    struct GatedSource {
        calls: AtomicUsize,
        gate: tokio::sync::Notify,
    }

    #[async_trait]
    impl TokenSource for Arc<GatedSource> {
        async fn fetch(&self) -> Result<AccessToken> {
            let number = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
            if number > 1 {
                self.gate.notified().await;
            }
            AccessToken::new(
                &format!("synthetic-token-{number}"),
                Utc::now().timestamp() + 3600,
            )
        }
    }

    let source = Arc::new(GatedSource {
        calls: AtomicUsize::new(0),
        gate: tokio::sync::Notify::new(),
    });
    let cache = Arc::new(TokenCache::new(Box::new(Arc::clone(&source))));
    assert_eq!(cache.header("test").await?, "Bearer synthetic-token-1");
    cache.cached().as_mut().unwrap().refresh_at = Utc::now().timestamp() - 1;

    let refreshing = {
        let cache = Arc::clone(&cache);
        ::zeroclaw_spawn::spawn!(async move { cache.header("test").await })
    };
    while source.calls.load(Ordering::Relaxed) < 2 {
        tokio::task::yield_now().await;
    }
    let waiting = tokio::time::timeout(Duration::from_secs(1), cache.header("test")).await??;
    assert_eq!(waiting, "Bearer synthetic-token-1");

    source.gate.notify_one();
    assert_eq!(refreshing.await??, "Bearer synthetic-token-2");
    assert_eq!(cache.header("test").await?, "Bearer synthetic-token-2");
    assert_eq!(source.calls.load(Ordering::Relaxed), 2);
    Ok(())
}

#[tokio::test]
async fn invalidate_drops_only_the_rejected_token() -> Result<()> {
    struct CountingSource(AtomicUsize);

    #[async_trait]
    impl TokenSource for CountingSource {
        async fn fetch(&self) -> Result<AccessToken> {
            let number = self.0.fetch_add(1, Ordering::Relaxed) + 1;
            AccessToken::new(
                &format!("synthetic-token-{number}"),
                Utc::now().timestamp() + 3600,
            )
        }
    }

    let cache = TokenCache::new(Box::new(CountingSource(AtomicUsize::new(0))));
    let first = cache.header("test").await?;
    cache.invalidate(&first);
    let second = cache.header("test").await?;
    assert_eq!(second, "Bearer synthetic-token-2");

    cache.invalidate(&first);
    assert_eq!(cache.header("test").await?, second);
    Ok(())
}

#[tokio::test]
async fn token_cache_backs_off_after_transient_refresh_failure_until_expiry() -> Result<()> {
    struct FailingRefresh(AtomicUsize);

    #[async_trait]
    impl TokenSource for FailingRefresh {
        async fn fetch(&self) -> Result<AccessToken> {
            let status = match self.0.fetch_add(1, Ordering::Relaxed) {
                0 => return AccessToken::new("synthetic-token", Utc::now().timestamp() + 3600),
                1 | 3 => reqwest::StatusCode::SERVICE_UNAVAILABLE,
                _ => reqwest::StatusCode::UNAUTHORIZED,
            };
            Err(crate::reliable::ProviderHttpError::new(status, "synthetic error").into())
        }
    }

    let cache = TokenCache::new(Box::new(FailingRefresh(AtomicUsize::new(0))));
    assert_eq!(cache.header("test").await?, "Bearer synthetic-token");
    cache.cached().as_mut().unwrap().refresh_at = Utc::now().timestamp() - 1;
    assert_eq!(cache.header("test").await?, "Bearer synthetic-token");
    assert_eq!(cache.header("test").await?, "Bearer synthetic-token");

    cache.cached().as_mut().unwrap().refresh_at = Utc::now().timestamp() - 1;
    let error = cache.header("test").await.unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<crate::reliable::ProviderHttpError>()
            .unwrap()
            .status(),
        401
    );

    {
        let mut cached = cache.cached();
        let token = cached.as_mut().unwrap();
        token.expires_at = Utc::now().timestamp();
        token.refresh_at = token.expires_at + 60;
    }
    let error = cache.header("test").await.unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<crate::reliable::ProviderHttpError>()
            .unwrap()
            .status(),
        503
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn azure_cli_requests_the_cognitive_services_scope_and_times_out() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let binary = directory.path().join("az");
    let expires_on = Utc::now().timestamp() + 3600;
    let script = format!(
        r#"#!/bin/sh
[ "$#" -eq 6 ] && [ "$1" = account ] && [ "$2" = get-access-token ] &&
[ "$3" = --scope ] && [ "$4" = https://cognitiveservices.azure.com/.default ] &&
[ "$5" = -o ] && [ "$6" = json ] || exit 1
printf '%s\n' '{{"accessToken":"synthetic-token","expires_on":{expires_on}}}'
"#
    );
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 700 "$2""#, "sh"])
        .arg(script)
        .arg(&binary)
        .status()?;
    assert!(written.success(), "writing fake az failed: {written}");
    assert_eq!(
        cli_token(&binary, TOKEN_TIMEOUT).await?.header,
        "Bearer synthetic-token"
    );

    let rewritten = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf '%s' "$1" > "$2" && chmod 700 "$2""#, "sh"])
        .arg("#!/bin/sh\nexec sleep 5\n")
        .arg(&binary)
        .status()?;
    assert!(rewritten.success(), "rewriting fake az failed: {rewritten}");
    let error = cli_token(&binary, Duration::from_millis(50))
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("timed out"));
    Ok(())
}

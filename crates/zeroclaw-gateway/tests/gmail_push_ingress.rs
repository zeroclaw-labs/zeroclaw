#![cfg(feature = "channel-email")]

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use std::{sync::Arc, time::Duration};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};
use zeroclaw_api::channel::{Channel, ChannelMessage};
use zeroclaw_channels::gmail_push::{
    GmailPushChannel, GmailPushConfig, GmailPushDirectory, GmailPushGeneration,
};
use zeroclaw_config::schema::{
    AliasedAgentConfig, Config, CustomModelProviderConfig, ModelProviderConfig,
};
use zeroclaw_runtime::LiveConfigAuthority;

const WAIT: Duration = Duration::from_secs(30);
fn settings(alias: &str) -> GmailPushConfig {
    GmailPushConfig {
        enabled: true,
        webhook_secret: format!("test-{alias}"),
        oauth_token: format!("fixture-{alias}"),
        ..Default::default()
    }
}

struct Gateway {
    url: String,
    client: reqwest::Client,
    authority: LiveConfigAuthority,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    _root: tempfile::TempDir,
}

impl Gateway {
    async fn start(directory: GmailPushDirectory, aliases: &[&str]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config {
            data_dir: root.path().join("data"),
            config_path: root.path().join("config.toml"),
            ..Default::default()
        };
        std::fs::create_dir_all(&config.data_dir).unwrap();
        config.memory.backend = "none".into();
        config.memory.auto_save = false;
        config.channels.session_persistence = false;
        config.providers.models.custom.insert(
            "startup".into(),
            CustomModelProviderConfig {
                base: ModelProviderConfig {
                    uri: Some("http://127.0.0.1:1/v1".into()),
                    model: Some("fixture".into()),
                    ..Default::default()
                },
            },
        );
        config
            .risk_profiles
            .insert("default".into(), Default::default());
        config
            .runtime_profiles
            .insert("default".into(), Default::default());
        config.agents.clear();
        let mut agent = AliasedAgentConfig {
            enabled: true,
            model_provider: "custom.startup".into(),
            risk_profile: "default".into(),
            runtime_profile: "default".into(),
            ..Default::default()
        };
        for alias in aliases {
            agent.channels.push(format!("gmail_push.{alias}").into());
            config
                .channels
                .gmail_push
                .insert((*alias).into(), settings(alias));
        }
        config.agents.insert("mail".into(), agent);
        let authority = LiveConfigAuthority::new_owned(config.clone()).unwrap();
        let (shutdown, _) = watch::channel(false);
        let (reload, _) = watch::channel(false);
        let controls =
            zeroclaw_runtime::daemon::GatewayReloadControls::standalone(shutdown.clone(), reload);
        let (ready, mut bound) = watch::channel(None);
        let reporter = zeroclaw_runtime::daemon::GatewayReadinessReporter::new(move |addr| {
            let _ = ready.send(Some(addr));
        });
        let services = zeroclaw_gateway::GatewaySupervision::new(
            Some(reporter),
            Arc::default(),
            authority.clone(),
            None,
        )
        .with_gmail_directory(directory);
        let task = zeroclaw_spawn::spawn!(Box::pin(
            zeroclaw_gateway::run_gateway_with_plugin_webhooks(
                "127.0.0.1",
                0,
                config,
                None,
                Some(controls),
                None,
                None,
                None,
                None,
                None,
                services
            )
        ));
        let addr = tokio::time::timeout(WAIT, async {
            *bound.wait_for(Option::is_some).await.unwrap()
        })
        .await
        .unwrap()
        .unwrap();
        Self {
            url: format!("http://{addr}/webhook/gmail"),
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(WAIT)
                .build()
                .unwrap(),
            authority,
            shutdown,
            task,
            _root: root,
        }
    }
    async fn post(&self, suffix: &str, key: &str, id: u64) -> u16 {
        let payload =
            serde_json::json!({"emailAddress":"alice@example.invalid","historyId":id.to_string()});
        self.client.post(format!("{}{suffix}",self.url)).bearer_auth(format!("test-{key}"))
            .json(&serde_json::json!({"message":{"messageId":format!("event-{id}"),"data":STANDARD.encode(payload.to_string())}}))
            .send().await.unwrap().status().as_u16()
    }
    async fn stop(self) {
        let _ = self.shutdown.send(true);
        tokio::time::timeout(WAIT, self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

async fn listener(
    generation: &GmailPushGeneration,
    alias: &str,
    server: &MockServer,
) -> (
    Arc<GmailPushChannel>,
    mpsc::Receiver<ChannelMessage>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    listener_with_settings(generation, alias, server, settings(alias), "mail").await
}

async fn listener_with_settings(
    generation: &GmailPushGeneration,
    alias: &str,
    server: &MockServer,
    config: GmailPushConfig,
    owner: &str,
) -> (
    Arc<GmailPushChannel>,
    mpsc::Receiver<ChannelMessage>,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let channel = generation.register(
        GmailPushChannel::new(
            config,
            alias,
            Arc::new(|| vec!["alice@example.invalid".into()]),
        )
        .with_test_mailbox(*server.address()),
        Some(owner),
    );
    let (send, recv) = mpsc::channel(2);
    let actual = Arc::clone(&channel);
    let task = zeroclaw_spawn::spawn!(async move { actual.listen(send).await });
    tokio::time::timeout(WAIT, async {
        while channel.tx.lock().await.is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (channel, recv, task)
}

fn mailbox_message(id: &str, labels: &[&str]) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "id": id, "threadId": "t", "labelIds": labels,
        "payload": {
            "headers": [{"name": "From", "value": "alice@example.invalid"}],
            "mimeType": "text/plain", "body": {"data": URL_SAFE_NO_PAD.encode(id)}
        }
    }))
}

#[tokio::test]
async fn gmail_router_delivers_only_to_the_live_selected_listener() {
    let dir = GmailPushDirectory::default();
    let gateway = Gateway::start(dir.clone(), &["work", "other"]).await;
    assert_eq!(gateway.post("/work", "work", 10).await, 503);
    let generation = Arc::new(GmailPushGeneration::default());
    let mail = MockServer::start().await;
    let empty = MockServer::start().await;
    let (_other, mut other, other_task) = listener(&generation, "other", &empty).await;
    let (_work, mut work, work_task) = listener(&generation, "work", &mail).await;
    dir.publish(&generation);
    assert_eq!(gateway.post("/work", "other", 10).await, 401);
    assert_eq!(gateway.post("", "work", 10).await, 409);
    assert_eq!(gateway.post("/absent", "work", 10).await, 404);
    assert_eq!(gateway.post("/work", "work", 10).await, 200);
    // One push can cover both an archived message and inbox mail from the same sender.
    Mock::given(method("GET"))
        .and(path("/history"))
        .and(query_param("startHistoryId", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "historyId": "20",
            "history": [{"messagesAdded": [
                {"message": {"id": "archived"}}, {"message": {"id": "m1"}}
            ]}]
        })))
        .expect(1)
        .mount(&mail)
        .await;
    for (id, labels) in [("archived", &["UNREAD"][..]), ("m1", &["UNREAD", "INBOX"])] {
        Mock::given(method("GET"))
            .and(path(format!("/messages/{id}")))
            .respond_with(mailbox_message(id, labels))
            .expect(1)
            .mount(&mail)
            .await;
    }
    assert_eq!(gateway.post("/work", "work", 20).await, 200);
    let message = work.try_recv().unwrap();
    assert_eq!(message.id, "gmail_m1");
    assert_eq!(message.content, "Subject: \n\nm1");
    assert_eq!(message.channel_alias.as_deref(), Some("work"));
    assert!(matches!(
        work.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(other.try_recv().is_err());
    assert_eq!(gateway.post("/work", "work", 20).await, 200);
    assert!(matches!(
        work.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    work_task.abort();
    assert!(work_task.await.unwrap_err().is_cancelled());
    assert_eq!(gateway.post("/work", "work", 21).await, 503);
    assert_eq!(gateway.post("/other", "other", 30).await, 200);
    let successor = Arc::new(GmailPushGeneration::default());
    dir.publish(&successor);
    drop(generation);
    assert_eq!(gateway.post("/other", "other", 30).await, 503);
    other_task.abort();
    let _ = other_task.await;
    mail.verify().await;
    assert!(empty.received_requests().await.unwrap().is_empty());
    gateway.stop().await;
}

#[tokio::test]
async fn gmail_slow_delivery_survives_the_http_deadline_and_retry() {
    let directory = GmailPushDirectory::default();
    let gateway = Gateway::start(directory.clone(), &["work"]).await;
    let generation = Arc::new(GmailPushGeneration::default());
    let mail = MockServer::start().await;
    let (_channel, mut output, task) = listener(&generation, "work", &mail).await;
    directory.publish(&generation);
    assert_eq!(gateway.post("", "work", 10).await, 200);
    Mock::given(method("GET")).and(path("/history")).and(query_param("startHistoryId", "10"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(10))
            .set_body_json(serde_json::json!({"historyId":"20","history":[{"messagesAdded":[{"message":{"id":"m1"}}]}]})))
        .expect(1).mount(&mail).await;
    Mock::given(method("GET"))
        .and(path("/messages/m1"))
        .respond_with(mailbox_message("m1", &["INBOX"]))
        .expect(1)
        .mount(&mail)
        .await;
    assert_eq!(gateway.post("", "work", 20).await, 503);
    assert_eq!(
        gateway.post("", "work", 20).await,
        200,
        "retry must observe the original delivery"
    );
    let message = tokio::time::timeout(WAIT, output.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.id, "gmail_m1");
    assert!(matches!(
        output.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    mail.verify().await;
    task.abort();
    let _ = task.await;
    gateway.stop().await;
}

#[tokio::test]
async fn gmail_supervisor_registers_and_retires_its_real_listener() {
    let directory = GmailPushDirectory::default();
    let gateway = Gateway::start(directory.clone(), &["work"]).await;
    assert_eq!(gateway.post("", "work", 10).await, 503);
    let cancel = CancellationToken::new();
    let authority = gateway.authority.clone();
    let worker_cancel = cancel.clone();
    let services = zeroclaw_channels::orchestrator::ChannelWebhookServices::default()
        .with_gmail(directory.clone());
    let task = zeroclaw_spawn::spawn!(Box::pin(
        zeroclaw_channels::orchestrator::start_channels_with_webhook_services(
            authority,
            None,
            worker_cancel,
            None,
            None,
            services,
            None
        )
    ));
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(channel) = directory.get("work")
                && channel.tx.lock().await.is_some()
            {
                break;
            }
            assert!(
                !task.is_finished(),
                "channel startup exited before publishing the listener"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("supervisor starts the registered alias");
    assert_eq!(gateway.post("", "work", 10).await, 200);
    cancel.cancel();
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(directory.get("work").is_none());
    assert_eq!(gateway.post("", "work", 10).await, 503);
    gateway.stop().await;
}

#[tokio::test]
async fn gmail_retries_from_the_same_cursor_until_history_reaches_the_notification() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let directory = GmailPushDirectory::default();
    let generation = Arc::new(GmailPushGeneration::default());
    let gateway = Gateway::start(directory.clone(), &["work"]).await;
    let mail = MockServer::start().await;
    let (_channel, mut output, task) = listener(&generation, "work", &mail).await;
    directory.publish(&generation);
    assert_eq!(gateway.post("", "work", 10).await, 200);

    let reads = AtomicUsize::new(0);
    Mock::given(method("GET"))
        .and(path("/history"))
        .and(query_param("startHistoryId", "10"))
        .respond_with(move |_: &wiremock::Request| {
            let page = if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                serde_json::json!({"historyId": "14"})
            } else {
                serde_json::json!({
                    "historyId": "20",
                    "history": [{"messagesAdded": [{"message": {"id": "m1"}}]}]
                })
            };
            ResponseTemplate::new(200).set_body_json(page)
        })
        .expect(2)
        .mount(&mail)
        .await;
    Mock::given(method("GET"))
        .and(path("/messages/m1"))
        .respond_with(mailbox_message("m1", &["INBOX"]))
        .expect(1)
        .mount(&mail)
        .await;

    assert_eq!(
        gateway.post("", "work", 20).await,
        503,
        "mailbox has only reached 14"
    );
    assert!(matches!(
        output.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(
        gateway.post("", "work", 20).await,
        200,
        "retry must read from 10"
    );
    assert_eq!(output.try_recv().unwrap().id, "gmail_m1");
    assert_eq!(gateway.post("", "work", 14).await, 200);
    assert_eq!(gateway.post("", "work", 20).await, 200);
    assert!(matches!(
        output.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    mail.verify().await;
    drop(output);
    tokio::time::timeout(WAIT, task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    gateway.stop().await;
}

#[tokio::test]
async fn gmail_redelivery_survives_webhook_secret_rotation() {
    let dir = GmailPushDirectory::default();
    let gateway = Gateway::start(dir.clone(), &["work"]).await;
    let mail = MockServer::start().await;
    let checkpoints = dir.for_reload(&gateway.authority.snapshot_config());
    let original = checkpoints.generation();
    let (old, mut old_output, old_task) = listener(&original, "work", &mail).await;
    dir.publish(&original);
    assert_eq!(gateway.post("/work", "work", 10).await, 200);
    Mock::given(method("GET"))
        .and(path("/history"))
        .and(query_param("startHistoryId", "10"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .expect(1)
        .mount(&mail)
        .await;
    assert_eq!(gateway.post("/work", "work", 20).await, 503);
    assert!(old_output.try_recv().is_err());

    let mut config = gateway.authority.snapshot_config();
    let mailbox = config.channels.gmail_push.get_mut("work").unwrap();
    mailbox.webhook_secret = "test-rotated".into();
    let settings = mailbox.clone();
    gateway.authority.publish_for_test(config);
    assert_eq!(gateway.post("/work", "work", 20).await, 401);
    assert_eq!(gateway.post("/work", "rotated", 20).await, 503);
    old_task.abort();
    let _ = old_task.await;
    drop(old);
    drop(original);

    let successor = checkpoints
        .for_reload(&gateway.authority.snapshot_config())
        .generation();
    let (next, mut output, task) =
        listener_with_settings(&successor, "work", &mail, settings, "mail").await;
    dir.publish(&successor);
    // A watch renewal can report the new history ID before Pub/Sub retries.
    Mock::given(method("POST"))
        .and(path("/watch"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "historyId": "20"
        })))
        .expect(1)
        .mount(&mail)
        .await;
    assert_eq!(next.register_watch().await.unwrap().history_id, 20);
    Mock::given(method("GET"))
        .and(path("/history"))
        .and(query_param("startHistoryId", "10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "historyId": "20",
            "history": [{"messagesAdded": [{"message": {"id": "m1"}}]}]
        })))
        .expect(1)
        .mount(&mail)
        .await;
    Mock::given(method("GET"))
        .and(path("/messages/m1"))
        .respond_with(mailbox_message("m1", &["INBOX"]))
        .expect(1)
        .mount(&mail)
        .await;
    assert_eq!(gateway.post("/work", "rotated", 20).await, 200);
    let delivered = output
        .try_recv()
        .expect("acknowledged retry must deliver m1");
    assert_eq!(delivered.id, "gmail_m1");
    assert_eq!(delivered.channel_alias.as_deref(), Some("work"));
    assert_eq!(gateway.post("/work", "rotated", 20).await, 200);
    assert!(output.try_recv().is_err());
    assert!(old_output.try_recv().is_err());
    mail.verify().await;
    task.abort();
    let _ = task.await;
    drop(next);
    gateway.stop().await;
}

#[tokio::test]
async fn gmail_reassignment_waits_for_the_new_owner() {
    let dir = GmailPushDirectory::default();
    let gateway = Gateway::start(dir.clone(), &["work"]).await;
    let mail = MockServer::start().await;
    let generation = dir.generation();
    let (_old, mut old_output, task) = listener(&generation, "work", &mail).await;
    dir.publish(&generation);
    assert_eq!(gateway.post("/work", "work", 10).await, 200);

    // Publish only the owner change. The old listener must not read the new batch.
    let mut config = gateway.authority.snapshot_config();
    let agent = config.agents.remove("mail").unwrap();
    config.agents.insert("replacement".into(), agent);
    gateway.authority.publish_for_test(config);
    Mock::given(method("GET"))
        .and(path("/history"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "historyId": "20"
        })))
        .mount(&mail)
        .await;
    assert_eq!(gateway.post("/work", "work", 20).await, 503);
    assert!(old_output.try_recv().is_err());
    assert!(mail.received_requests().await.unwrap().is_empty());
    task.abort();
    let _ = task.await;
    let successor = dir.generation();
    let (_new, _output, task) =
        listener_with_settings(&successor, "work", &mail, settings("work"), "replacement").await;
    dir.publish(&successor);
    assert_eq!(gateway.post("/work", "work", 20).await, 200);
    task.abort();
    let _ = task.await;
    gateway.stop().await;
}

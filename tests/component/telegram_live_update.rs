//! Telegram settings changed in a running `zeroclaw daemon`, against a loopback
//! Bot API.
//!
//! A daemon reload closes every RPC connection. These tests hold one open
//! across an edit made on another, so they fail when the edit reloads the
//! daemon instead of reaching the running listener.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{any, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::config_auth_publication_cli::{Daemon, Fixture};

const OLD: &str = "41:FIXTURE-TOKEN-OLD";
const NEW: &str = "41:FIXTURE-TOKEN-NEW";
/// Another bot beside it.
const SECOND: &str = "42:FIXTURE-TOKEN-SECOND";
/// Looks like the same bot, but Telegram answers for another one.
const UNCONFIRMED: &str = "41:FIXTURE-TOKEN-UNCONFIRMED";

/// A Bot API with no messages. As Telegram does, it holds a long poll.
async fn bot_api() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path_regex("/getMe$"))
        .respond_with(|request: &Request| {
            let path = request.url.path().trim_start_matches("/bot");
            let own: i64 = path.split(':').next().unwrap().parse().unwrap();
            let id = if path.contains(UNCONFIRMED) {
                -own
            } else {
                own
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": {"id": id, "is_bot": true, "username": "fixture"}
            }))
        })
        .mount(&server)
        .await;
    Mock::given(path_regex("/getUpdates$"))
        .respond_with(|request: &Request| {
            let poll: Value = request.body_json().expect("a JSON poll");
            let hold = Duration::from_secs(poll["timeout"].as_u64().expect("a timeout"));
            ResponseTemplate::new(200)
                .set_delay(hold)
                .set_body_json(json!({"ok": true, "result": []}))
        })
        .mount(&server)
        .await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})))
        .mount(&server)
        .await;
    server
}

/// An admin's config dir whose agent owns the given bots, as alias and token.
fn fixture(telegram: &MockServer, bots: &[(&str, &str)]) -> Fixture {
    let fixture = Fixture::new("admin");
    let channels: Vec<_> = bots
        .iter()
        .map(|(alias, _)| format!("telegram.{alias}"))
        .collect();
    let server = telegram.uri();
    let mut config = fixture.config_text();
    config.push_str(&format!(
        r#"
[memory]
backend = "none"

[channels]
session_persistence = false

[providers.models.custom.local]
uri = "{server}/v1"
model = "fixture"

[risk_profiles.default]

[runtime_profiles.default]

[agents.worker]
enabled = true
model_provider = "custom.local"
risk_profile = "default"
runtime_profile = "default"
channels = {channels:?}
"#
    ));
    for (alias, token) in bots {
        config.push_str(&format!(
            "\n[channels.telegram.{alias}]\nenabled = true\nbot_token = \"{token}\"\napi_base_url = \"{server}\"\n",
        ));
    }
    fixture.write_config_text(&config);
    fixture
}

async fn wait_for_poll(telegram: &MockServer, token: &str) {
    let path = format!("/bot{token}/getUpdates");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let requests = telegram.received_requests().await.expect("recorded");
            if requests.iter().any(|request| request.url.path() == path) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no poll was sent to {path}"));
}

/// How often the listener of `token` started: its first poll asks for an
/// answer at once.
async fn starts(telegram: &MockServer, token: &str) -> usize {
    let path = format!("/bot{token}/getUpdates");
    let requests = telegram.received_requests().await.expect("recorded");
    requests
        .iter()
        .filter(|request| request.url.path() == path)
        .filter(|request| request.body_json::<Value>().unwrap()["timeout"] == 0)
        .count()
}

/// Turn a bot on or off over a new connection, and wait until the daemon
/// reports that its listener has followed.
async fn switch(daemon: &Daemon, alias: &str, on: bool) {
    let path = ["channels", "telegram", alias, "enabled"];
    let mut probe = daemon.probe();
    probe
        .config_set(&path.join("."), &on.to_string())
        .expect("the switch is saved");
    let outcome = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = probe.call("config/status", json!({})).expect("status");
            let records = status["application"]["records"].as_array().unwrap();
            let record = records.iter().find(|record| record["path"] == json!(path));
            let outcome = &record.expect("a record of the switch")["outcome"];
            if outcome != "pending" {
                return outcome.clone();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the switch stayed pending");
    assert_eq!(outcome, "applied_live", "{alias}: {on}");
}

/// The daemon generation's identity: a reload starts a new epoch.
fn epoch(status: &Value) -> &Value {
    let epoch = &status["application"]["published_revision"]["epoch"];
    assert!(!epoch.is_null(), "{status}");
    epoch
}

/// Every regular file under `dir`, with its contents.
fn files(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read the config dir") {
        let entry = entry.expect("directory entry");
        let kind = entry.file_type().expect("file type");
        if kind.is_dir() {
            found.extend(files(&entry.path()));
        } else if kind.is_file()
            && let Ok(bytes) = std::fs::read(entry.path())
        {
            found.push((entry.path(), String::from_utf8_lossy(&bytes).into_owned()));
        }
    }
    found
}

/// The daemon wrote no bot token anywhere, its log included. The config file is
/// the test's own.
fn assert_no_token_written(fixture: &Fixture) {
    for (path, text) in files(fixture.path()) {
        let clean = path.ends_with("config.toml") || !text.contains("FIXTURE-TOKEN");
        assert!(clean, "{}", path.display());
    }
}

#[tokio::test]
async fn one_bot_is_switched_beside_another_on_an_open_connection() {
    let telegram = bot_api().await;
    let fixture = fixture(&telegram, &[("news", OLD), ("alerts", SECOND)]);
    let daemon = Daemon::start(&fixture);
    let mut held = daemon.probe();
    let before = held.call("config/status", json!({})).expect("status");
    wait_for_poll(&telegram, OLD).await;
    wait_for_poll(&telegram, SECOND).await;

    switch(&daemon, "alerts", false).await;
    assert_eq!(starts(&telegram, SECOND).await, 1);
    switch(&daemon, "alerts", true).await;
    assert_eq!(starts(&telegram, SECOND).await, 2);

    assert_eq!(starts(&telegram, OLD).await, 1, "the other bot restarted");
    let after = held.call("config/status", json!({})).expect("status");
    assert_eq!(epoch(&after), epoch(&before));
    assert_no_token_written(&fixture);
}

/// The daemon starts with every channel off.
#[tokio::test]
async fn the_first_and_the_last_bot_are_switched_on_an_open_connection() {
    let telegram = bot_api().await;
    let fixture = fixture(&telegram, &[("news", OLD)]);
    let on = "enabled = true\nbot_token";
    let config = fixture.config_text();
    assert_eq!(config.matches(on).count(), 1);
    fixture.write_config_text(&config.replace(on, "enabled = false\nbot_token"));
    let daemon = Daemon::start(&fixture);
    let mut held = daemon.probe();
    let before = held.call("config/status", json!({})).expect("status");

    switch(&daemon, "news", true).await;
    assert_eq!(starts(&telegram, OLD).await, 1);
    switch(&daemon, "news", false).await;
    switch(&daemon, "news", true).await;
    assert_eq!(starts(&telegram, OLD).await, 2);

    let after = held.call("config/status", json!({})).expect("status");
    assert_eq!(epoch(&after), epoch(&before));
    assert_no_token_written(&fixture);
}

#[tokio::test]
async fn a_bot_token_rotation_keeps_open_connections_and_writes_no_token() {
    const PROP: &str = "channels.telegram.news.bot_token";
    let telegram = bot_api().await;
    let fixture = fixture(&telegram, &[("news", OLD)]);
    let daemon = Daemon::start(&fixture);
    let mut held = daemon.probe();
    let before = held.call("config/status", json!({})).expect("status");
    wait_for_poll(&telegram, OLD).await;

    let saved = fixture.config_text();
    let refused = daemon.probe().config_set(PROP, UNCONFIRMED).unwrap_err();
    assert_eq!(
        refused["message"],
        zeroclaw_runtime::i18n::get_english_cli_string_with_args(
            "channel-update-refused",
            &[("channel", "telegram.news")],
        )
    );
    assert_eq!(fixture.config_text(), saved);

    daemon
        .probe()
        .config_set(PROP, NEW)
        .expect("the same bot's token is accepted");
    // A reload would lead here too, after closing every connection.
    wait_for_poll(&telegram, NEW).await;
    let after = held.call("config/status", json!({})).expect("status");
    assert_eq!(epoch(&after), epoch(&before));
    assert_eq!(
        after["application"]["records"][0]["outcome"],
        "applied_live"
    );

    let files = files(fixture.path());
    assert!(
        files
            .iter()
            .any(|(_, text)| text.contains("channel change refused")),
        "the refusal must be in the daemon's own log"
    );
    for (path, text) in files {
        assert!(!text.contains("FIXTURE-TOKEN"), "{}", path.display());
    }
}

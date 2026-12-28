//! Keep this test in its own process. Registration is intentionally one-shot.

use zeroclaw_api::channel::{LinkUnfurl, PeerAddressing};
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::{announcement, cron::scheduler};

#[tokio::test]
async fn scheduler_and_peer_paths_share_one_delivery_handler() {
    let config = Config::default();
    announcement::deliver_announcement(
        &config,
        "channel",
        "peer",
        None,
        LinkUnfurl::default(),
        "before registration",
    )
    .await
    .expect("missing handlers remain a successful no-op");

    let (tx, rx) = std::sync::mpsc::channel();
    let handler: scheduler::DeliveryFn =
        Box::new(move |_, channel, target, thread, _, output, addressing| {
            let tx = tx.clone();
            Box::pin(async move {
                let fail = thread.is_some();
                assert_eq!(
                    addressing,
                    if fail {
                        PeerAddressing::Peer
                    } else {
                        PeerAddressing::Direct
                    }
                );
                tx.send((channel, target, thread, output)).unwrap();
                anyhow::ensure!(!fail, "delivery failed");
                Ok(())
            })
        });
    scheduler::register_delivery_fn(handler);
    announcement::register_delivery_fn(Box::new(|_, _, _, _, _, _, _| {
        panic!("a second registration must not replace the first")
    }));

    let error = announcement::deliver_announcement_addressed(
        &config,
        "channel",
        "peer",
        Some("thread"),
        LinkUnfurl::default(),
        "threaded",
        PeerAddressing::Peer,
    )
    .await
    .expect_err("the caller must see delivery failures");
    assert_eq!(error.to_string(), "delivery failed");
    scheduler::deliver_announcement(
        &config,
        "channel",
        "peer",
        None,
        LinkUnfurl::default(),
        "plain",
    )
    .await
    .expect("the scheduler still uses the shared handler");
    let calls: Vec<_> = rx.try_iter().collect();
    assert_eq!(
        calls,
        [
            (
                "channel".into(),
                "peer".into(),
                Some("thread".into()),
                "threaded".into()
            ),
            ("channel".into(), "peer".into(), None, "plain".into()),
        ]
    );
}

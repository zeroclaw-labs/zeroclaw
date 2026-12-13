//! Shared announcement delivery for scheduled jobs, the daemon and peer messages.
//! The application supplies the channel implementation at startup.

use anyhow::{Context, Result};
use zeroclaw_config::schema::Config;

/// Delivery function type — takes owned values so the returned future is 'static.
/// The fourth `Option<String>` is the optional thread/conversation id propagated
/// to channels whose outbound `thread_id` is distinct from the recipient (webhook).
pub type DeliveryFn = Box<
    dyn Fn(
            Config,
            String,
            String,
            Option<String>,
            String,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
        + Send
        + Sync,
>;

/// Global delivery function, injected by the binary crate at startup.
static DELIVERY_FN: std::sync::OnceLock<DeliveryFn> = std::sync::OnceLock::new();

/// Register the process-wide delivery handler at startup. The first registration wins.
pub fn register_delivery_fn(f: DeliveryFn) {
    let _ = DELIVERY_FN.set(f);
}

/// A notification receipt must never treat a skipped dispatch as delivery.
/// Unlike legacy cron announcements, a watchdog requires an installed handler.
/// This is still an adapter acknowledgement, not a destination readback.
pub(crate) async fn deliver_required_announcement(
    config: &Config,
    channel: &str,
    target: &str,
    thread_id: Option<&str>,
    output: &str,
) -> Result<()> {
    let deliver = DELIVERY_FN
        .get()
        .context("Required announcement delivery handler is unavailable")?;
    deliver(
        config.clone(),
        channel.to_string(),
        target.to_string(),
        thread_id.map(str::to_string),
        output.to_string(),
    )
    .await
}

/// Forward the channel, recipient, optional thread and payload to the registered handler.
/// Without a handler, preserve the existing warning and successful no-op.
pub async fn deliver_announcement(
    config: &Config,
    channel: &str,
    target: &str,
    thread_id: Option<&str>,
    output: &str,
) -> Result<()> {
    if let Some(f) = DELIVERY_FN.get() {
        f(
            config.clone(),
            channel.to_string(),
            target.to_string(),
            thread_id.map(str::to_string),
            output.to_string(),
        )
        .await
    } else {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({"channel": channel, "target": target})),
            "Cron delivery skipped: no delivery handler registered \
             (register_delivery_fn was not called by the binary)"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn required_announcement_rejects_absent_handler_in_fresh_process() {
        // The delivery registry is process-global and other tests install one.
        // A subprocess proves the actual absent-handler boundary independently
        // of test order, without resetting or replacing the production registry.
        if std::env::var_os("ZEROCLAW_TEST_REQUIRED_DELIVERY_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "announcement::tests::required_announcement_rejects_absent_handler_in_fresh_process", "--nocapture"])
                .env("ZEROCLAW_TEST_REQUIRED_DELIVERY_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let config = Config::default();
        assert!(DELIVERY_FN.get().is_none());
        let result =
            deliver_required_announcement(&config, "fixture", "recipient", None, "alert").await;
        assert!(
            result.is_err(),
            "a skipped dispatch cannot confirm delivery"
        );
        // Ordinary cron still treats a missing handler as a logged no-op.
        deliver_announcement(&config, "fixture", "recipient", None, "alert")
            .await
            .unwrap();

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = calls.clone();
        register_delivery_fn(Box::new(
            move |_config, channel, _target, _thread, _output| {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async move {
                    if channel == "fixture-failure" {
                        anyhow::bail!("synthetic delivery error");
                    }
                    Ok(())
                })
            },
        ));
        deliver_required_announcement(&config, "fixture", "recipient", None, "alert")
            .await
            .unwrap();
        assert!(
            deliver_required_announcement(&config, "fixture-failure", "recipient", None, "alert")
                .await
                .is_err()
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}

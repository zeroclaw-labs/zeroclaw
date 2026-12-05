//! Capture an interaction around the protocol's existing request future.
//! The scoped port owns identity and current authority; this helper retains
//! neither a store nor a second pending-request registry.

use crate::jsonrpc::JsonRpcError;
use crate::session_events::capture::{capture_stopped, current_session_execution};
use serde_json::{Value, json};
use std::future::Future;
use std::time::Duration;

/// Persist the prompt before sending and the unmodified response before the
/// adapter decodes it. A dropped request stays unresolved until owner-loss
/// recovery; timeout and transport errors receive explicit resolutions.
pub async fn observe_elicitation(
    prompt: &str,
    schema: &Value,
    timeout: Duration,
    request: impl Future<Output = Result<Value, JsonRpcError>>,
) -> anyhow::Result<Value> {
    let deadline = tokio::time::Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| anyhow::Error::msg("elicitation deadline exceeds timer range"))?;
    let capture = if let Some(port) = current_session_execution() {
        let expires_at = chrono::Utc::now()
            .timestamp_millis()
            .checked_add(i64::try_from(timeout.as_millis())?)
            .ok_or_else(|| anyhow::Error::msg("elicitation deadline exceeds timestamp range"))?;
        let id = uuid::Uuid::new_v4().to_string();
        port.request_elicitation(&id, prompt, schema, expires_at)
            .await
            .map_err(capture_stopped)?;
        Some((port, id))
    } else {
        None
    };
    let result = tokio::time::timeout_at(deadline, request).await;
    if let Some((port, id)) = capture {
        let resolution = match &result {
            Ok(Ok(response)) => json!({"state":"responded", "response":response}),
            Ok(Err(error)) => json!({"state":"failed", "error":error}),
            Err(_) => json!({"state":"timed_out"}),
        };
        port.resolve_elicitation(&id, &resolution)
            .await
            .map_err(capture_stopped)?;
    }
    match result {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => anyhow::bail!(
            "elicitation request failed: {} ({})",
            error.message,
            error.code
        ),
        Err(error) => Err(anyhow::Error::new(error)
            .context(format!("elicitation request timed out after {timeout:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_events::capture::{
        EngineTurnFuture, EngineTurnInput, SessionContextPort, SessionControlPort,
        SessionExecutionPort, is_capture_stopped, scope_session_execution,
    };
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Audit {
        observations: Mutex<Vec<Value>>,
        fail_request: bool,
        fail_resolution: bool,
    }

    #[async_trait::async_trait]
    impl SessionContextPort for Audit {}
    #[async_trait::async_trait]
    impl SessionControlPort for Audit {}
    #[async_trait::async_trait]
    impl SessionExecutionPort for Audit {
        async fn request_elicitation(
            &self,
            request_id: &str,
            prompt: &str,
            schema: &Value,
            expires_at: i64,
        ) -> anyhow::Result<()> {
            if self.fail_request {
                return Err(std::io::Error::other("request storage unavailable").into());
            }
            self.observations.lock().unwrap().push(json!({
                "kind":"request", "id":request_id, "prompt":prompt, "schema":schema,
                "expires_at":expires_at,
            }));
            Ok(())
        }

        async fn resolve_elicitation(&self, id: &str, resolution: &Value) -> anyhow::Result<()> {
            if self.fail_resolution {
                return Err(std::io::Error::other("resolution storage unavailable").into());
            }
            self.observations
                .lock()
                .unwrap()
                .push(json!({"kind":"resolution", "id":id, "value":resolution}));
            Ok(())
        }

        async fn execute(
            &self,
            _input: EngineTurnInput,
            _engine: EngineTurnFuture<'_>,
        ) -> anyhow::Result<String> {
            unreachable!("interaction tests do not execute turns")
        }
    }

    #[tokio::test]
    async fn response_is_recorded_before_decoding_and_returning() {
        for response in [
            json!({"action":"accept", "content":{"choice":"choice-0"}}),
            json!({"action":"decline"}),
            json!({"action":"cancel"}),
            json!({"unexpected":"malformed response remains original"}),
        ] {
            let audit = Arc::new(Audit::default());
            let schema = json!({"type":"object", "properties":{"choice":{"type":"string"}}});
            let observed = scope_session_execution(
                audit.clone(),
                observe_elicitation("original prompt", &schema, Duration::from_secs(5), async {
                    assert_eq!(audit.observations.lock().unwrap().len(), 1);
                    Ok(response.clone())
                }),
            )
            .await
            .unwrap();
            assert_eq!(observed, response);
            let records = audit.observations.lock().unwrap();
            assert_eq!(records.len(), 2);
            assert_eq!(records[0]["prompt"], "original prompt");
            assert_eq!(records[0]["schema"], schema);
            assert_eq!(records[0]["id"], records[1]["id"]);
            assert_eq!(records[1]["value"]["response"], response);
        }
    }

    #[tokio::test]
    async fn timeout_and_protocol_error_have_distinct_resolutions() {
        for timed_out in [false, true] {
            let audit = Arc::new(Audit::default());
            let error = JsonRpcError {
                code: -32603,
                message: "original protocol error".into(),
                data: Some(json!({"detail":"original failure"})),
            };
            let result = scope_session_execution(
                audit.clone(),
                observe_elicitation(
                    "prompt",
                    &Value::Null,
                    if timed_out {
                        Duration::from_millis(1)
                    } else {
                        Duration::from_secs(5)
                    },
                    async {
                        if timed_out {
                            std::future::pending::<()>().await;
                        }
                        Err(error.clone())
                    },
                ),
            )
            .await;
            assert!(result.is_err());
            let records = audit.observations.lock().unwrap();
            let resolution = &records[1]["value"];
            if timed_out {
                assert_eq!(resolution["state"], "timed_out");
            } else {
                assert_eq!(resolution["state"], "failed");
                assert_eq!(resolution["error"], serde_json::to_value(error).unwrap());
            }
        }
    }

    #[tokio::test]
    async fn capture_failure_stops_delivery_without_masking_the_source() {
        for fail_request in [false, true] {
            let audit = Arc::new(Audit {
                fail_request,
                fail_resolution: !fail_request,
                ..Audit::default()
            });
            let polled = std::sync::atomic::AtomicBool::new(false);
            let error = scope_session_execution(
                audit,
                observe_elicitation("prompt", &Value::Null, Duration::from_secs(5), async {
                    polled.store(true, std::sync::atomic::Ordering::Relaxed);
                    Ok(json!({"action":"accept"}))
                }),
            )
            .await
            .unwrap_err();
            assert!(is_capture_stopped(&error));
            assert!(error.chain().any(|cause| cause.is::<std::io::Error>()));
            assert_eq!(
                polled.load(std::sync::atomic::Ordering::Relaxed),
                !fail_request
            );
        }
    }

    #[tokio::test]
    async fn rpc_publication_and_delivery_share_the_observed_request_lifetime() {
        let audit = Arc::new(Audit::default());
        let (writer, mut frames) = tokio::sync::mpsc::channel(1);
        let rpc = crate::jsonrpc::RpcOutbound::new(writer);
        let schema = super::super::single_select_schema(&["First".into(), "Second".into()]);
        let original = json!({"action":"accept", "content":{"choice":"choice-1"}});
        let interaction = scope_session_execution(
            audit.clone(),
            observe_elicitation(
                "Choose",
                &schema,
                Duration::from_secs(5),
                rpc.request("elicitation/create", json!({"message":"Choose"})),
            ),
        );
        let client = async {
            let frame: Value = serde_json::from_str(&frames.recv().await.unwrap()).unwrap();
            assert_eq!(audit.observations.lock().unwrap().len(), 1);
            rpc.dispatch_response(frame["id"].as_str().unwrap(), Some(original.clone()), None);
        };
        let (response, ()) = tokio::join!(interaction, client);
        assert_eq!(response.unwrap(), original);
        assert_eq!(rpc.pending_count(), 0);
        let records = audit.observations.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[1]["value"]["response"], original);
    }

    #[tokio::test]
    async fn abandoned_rpc_request_is_left_for_owner_loss_recovery() {
        let audit = Arc::new(Audit::default());
        let (writer, mut frames) = tokio::sync::mpsc::channel(1);
        let rpc = crate::jsonrpc::RpcOutbound::new(writer);
        let schema = Value::Null;
        {
            let interaction = scope_session_execution(
                audit.clone(),
                observe_elicitation(
                    "Choose",
                    &schema,
                    Duration::from_secs(5),
                    rpc.request("elicitation/create", json!({"message":"Choose"})),
                ),
            );
            tokio::pin!(interaction);
            tokio::select! {
                result = &mut interaction => panic!("request ended before reply: {result:?}"),
                frame = frames.recv() => assert!(frame.is_some()),
            }
            assert_eq!(rpc.pending_count(), 1);
        }
        assert_eq!(rpc.pending_count(), 0);
        let records = audit.observations.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["kind"], "request");
    }
}

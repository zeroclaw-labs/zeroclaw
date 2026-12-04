//! Observation and shared outcome of the existing engine effect executor.
use anyhow::Result;
use std::{future::Future, sync::Arc, time::Duration};
use zeroclaw_api::{
    session_events::{
        EventData, PayloadRecord, StoredPayloadRef,
        capture::{self, ToolObservationPort},
    },
    tool::{ToolExecutionCancelled, ToolResult},
};

/// A panic proves that the adapter stopped reporting, not that its effect
/// failed. The panic payload is deliberately excluded from history.
#[derive(Debug, thiserror::Error)]
#[error("tool_adapter_panic")]
pub struct ToolAdapterPanicked;

/// Observe the existing physical future under an admitted effect handle.
/// Outer errors stop native execution; a cancelled waiter remains a typed
/// tool cancellation for the host's existing presentation path.
pub async fn observe_tool_execution<F>(
    port: Arc<dyn ToolObservationPort>,
    execute: F,
) -> Result<Result<ToolResult>>
where
    F: Future<Output = Result<ToolResult>>,
{
    use futures_util::FutureExt;

    let result = capture::scope_tool_observation(
        Arc::clone(&port),
        std::panic::AssertUnwindSafe(execute).catch_unwind(),
    )
    .await;
    match result {
        Err(_) => {
            observe_unknown(port.as_ref(), "tool_adapter_panic", None).await?;
            Err(capture::capture_stopped(ToolAdapterPanicked.into()))
        }
        Ok(Err(error)) if error.is::<ToolExecutionCancelled>() => {
            observe_unknown(port.as_ref(), "tool_wait_cancelled", None).await?;
            Ok(Err(error))
        }
        Ok(Err(error)) => {
            let detail = PayloadRecord::json(
                "session.error-detail/v1",
                &serde_json::json!({"error_key":"tool_execution_error","detail":format!("{error:#}")}),
            ).map_err(|error| capture::capture_stopped(anyhow::Error::new(error)))?;
            observe_unknown(
                port.as_ref(),
                "tool_external_outcome_unverified",
                Some(detail),
            )
            .await?;
            Err(capture::capture_stopped(error))
        }
        Ok(Ok(result)) => {
            if !port.has_outcome().await.map_err(|error| capture::capture_stopped(anyhow::Error::new(error)))? {
                // Preserve raw facts before host receipts or display handling.
                let raw = PayloadRecord::json(
                    "session.tool-result/v1",
                    &serde_json::json!({"output":result.output.as_str(),"data":result.output.data(),
                        "attachments":result.output.attachments(),"success":result.success,"error":result.error}),
                ).map_err(|error| capture::capture_stopped(anyhow::Error::new(error)))?;
                let result_ref = StoredPayloadRef::from(&raw);
                let (data, payloads) = if result.success {
                    (
                        EventData::ToolEffectCompleted {
                            result_ref,
                            raw_result_ref: None,
                            transformation_ref: None,
                            receipt_ref: None,
                        },
                        vec![raw],
                    )
                } else {
                    let error = PayloadRecord::json("session.error-detail/v1",
                        &serde_json::json!({"error_key":"tool_reported_failure","detail":result.error}),
                    ).map_err(|error| capture::capture_stopped(anyhow::Error::new(error)))?;
                    (
                        EventData::ToolEffectFailed {
                            error_ref: StoredPayloadRef::from(&error),
                            partial_result_ref: Some(result_ref),
                            receipt_ref: None,
                        },
                        vec![raw, error],
                    )
                };
                port.observe(data, payloads)
                    .await
                    .map_err(|error| capture::capture_stopped(anyhow::Error::new(error)))?;
            }
            Ok(Ok(result))
        }
    }
}

async fn observe_unknown(
    port: &dyn ToolObservationPort,
    reason: &str,
    error: Option<PayloadRecord>,
) -> Result<()> {
    if !port.has_outcome().await.map_err(|error| capture::capture_stopped(anyhow::Error::new(error)))? {
        port.observe(
            EventData::InvocationOutcomeUnknown {
                last_observed_event_id: port.started_event_id(),
                reason_key: reason.into(),
                observed_partial_ref: None,
                error_ref: error.as_ref().map(StoredPayloadRef::from),
            },
            error.into_iter().collect(),
        )
        .await
        .map_err(|error| capture::capture_stopped(anyhow::Error::new(error)))?;
    }
    Ok(())
}

#[cfg(test)]
mod capture_tests;

pub struct ToolExecutionOutcome {
    /// Text handed to the model and persisted to provider history. The
    /// success path carries raw bytes; the failure paths of `execute_one_tool`
    /// fold a tool's detailed error body (which can reflect a token or signed
    /// URL) into this text and credential-scrub it before storing it here.
    pub output: String,
    /// Attachments the tool declared for this result (`ToolOutput::attachments`).
    /// They reach history as structured fields and are never recovered
    /// by scanning `output`.
    pub attachments: Vec<zeroclaw_api::media::AttachmentReference>,
    /// Structured output when the tool declared one (`ToolOutput::data`).
    /// Feeds SOP step capture and data-flow surfaces; the LLM sees only
    /// `output`. Stored raw — consumers scrub at their own rendering boundary.
    pub output_data: Option<serde_json::Value>,
    pub success: bool,
    /// Raw, unscrubbed failure text for trusted in-process consumers (SOP step
    /// capture, data-flow surfaces). Credential scrubbing is a rendering
    /// concern applied at each human-facing surface (observer events,
    /// post-execution log line, CLI progress) and, unlike this field, on the
    /// model-visible `output`.
    pub error_reason: Option<String>,
    pub duration: Duration,
    /// Cryptographic HMAC receipt proving this tool actually executed.
    /// Present only when tool receipts are enabled in config.
    pub receipt: Option<String>,
}

//! Bind the current prepared action to the kernel's effect observer. Current
//! approval grants and localized host errors stay at this runtime boundary.

use anyhow::{Context, Result};
use std::future::Future;
use zeroclaw_api::{session_events::capture, tool::ToolResult};

pub(super) async fn execute<F>(
    name: &str,
    call_id: Option<&str>,
    arguments: &serde_json::Value,
    execute: F,
) -> Result<Result<ToolResult>>
where
    F: Future<Output = Result<ToolResult>>,
{
    if capture::current_tool_admission().is_none() {
        return Ok(execute.await);
    }
    let call_id = call_id
        .with_context(|| crate::i18n::get_required_cli_string("turn-tool-capture-missing-call"))
        .map_err(capture::capture_stopped)?;
    let prepared = capture::prepared_tool_for_call(call_id)
        .with_context(|| {
            crate::i18n::get_required_cli_string("turn-tool-capture-missing-preparation")
        })
        .map_err(capture::capture_stopped)?;
    // The approval owner adds this one-use host grant after preparation.
    // Compare the unapproved form used to prepare the semantic action.
    let mut semantic_arguments = arguments.clone();
    crate::agent::set_runtime_approved_arg(name, &mut semantic_arguments, false);
    prepared
        .verify_action(name, &semantic_arguments)
        .await
        .map_err(capture::capture_stopped)?;
    let port = prepared.start().await.map_err(capture::capture_stopped)?;
    zeroclaw_kernel::tool_execution::observe_tool_execution(port, execute)
        .await
        .map_err(|error| {
            if error
                .chain()
                .any(|cause| cause.is::<zeroclaw_kernel::tool_execution::ToolAdapterPanicked>())
            {
                error.context(crate::i18n::get_required_cli_string(
                    "turn-tool-capture-panicked",
                ))
            } else {
                error
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    struct Admission;
    #[async_trait::async_trait]
    impl capture::ToolAdmissionPort for Admission {
        async fn prepare(
            &self,
            _: capture::ToolPreparationIntent,
        ) -> Result<Arc<dyn capture::PreparedToolPort>> {
            anyhow::bail!("the turn admission owner prepares actions before execution")
        }
    }

    #[tokio::test]
    async fn absent_identity_or_preparation_never_polls_the_tool() {
        for call_id in [None, Some("call-missing")] {
            let polled = AtomicBool::new(false);
            let result = capture::scope_tool_capture(
                Arc::new(Admission),
                execute("fixture", call_id, &serde_json::json!({}), async {
                    polled.store(true, Ordering::SeqCst);
                    anyhow::bail!("must not run")
                }),
            )
            .await;
            assert!(capture::is_capture_stopped(&result.unwrap_err()));
            assert!(!polled.load(Ordering::SeqCst));
        }
    }
}

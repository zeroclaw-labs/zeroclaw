//! Turn-local delivery context supplied by the RPC transport.

use zeroclaw_api::model_provider::ChatMessage;
use zeroclaw_tools::sessions::SessionMessageSender;

pub type Delivery = Box<dyn FnMut(bool) -> anyhow::Result<Option<ChatMessage>> + Send>;

pub struct SessionMailContext {
    pub sender: SessionMessageSender,
    pub delivery: std::sync::Mutex<Delivery>,
}

tokio::task_local! {
    pub static SESSION_MAIL: Option<SessionMailContext>;
}

/// Stage provider-only untrusted context after asynchronous preparation and
/// hooks. This does not acknowledge the pending message.
pub(crate) fn context() -> anyhow::Result<Option<ChatMessage>> {
    access(false)
}

/// Record dispatch under the store's mutation boundary and fresh authority.
/// The caller must poll the provider immediately after this synchronous call.
#[derive(Debug, thiserror::Error)]
#[error("Session message dispatch admission failed: {0}")]
pub(crate) struct AdmissionError(#[source] anyhow::Error);

pub(crate) fn admit() -> anyhow::Result<()> {
    access(true)
        .map(|_| ())
        .map_err(|error| AdmissionError(error).into())
}

fn access(commit: bool) -> anyhow::Result<Option<ChatMessage>> {
    SESSION_MAIL
        .try_with(|context| match context {
            Some(context) => (context.delivery.lock().unwrap_or_else(|e| e.into_inner()))(commit),
            None => Ok(None),
        })
        .unwrap_or(Ok(None))
}

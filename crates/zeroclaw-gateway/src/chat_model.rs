//! Operator choices for one web chat prompt. The browser owns the temporary
//! choice. Persistent defaults only change through the existing config API.

use serde::Deserialize;
use serde_json::Value;
use zeroclaw_config::live::{ConfigRevision, LiveConfigHandle};
use zeroclaw_config::pairing::{PairedTokenSubject, PairingGuard};
use zeroclaw_runtime::agent::agent::{Agent, PreparedChatProvider};

#[derive(Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case", deny_unknown_fields)]
enum Choice {
    Conversation { provider: String },
    Agent {},
}

pub(super) fn allowed(pairing: &PairingGuard, subject: Option<&str>, admin: bool) -> bool {
    pairing.require_pairing()
        && (admin
            || subject.and_then(|hash| pairing.subject_for_hash(hash))
                == Some(PairedTokenSubject::SharedOperator))
}

/// Call only under the admitted turn's permit. No credential-bearing provider
/// error or rejected reference goes on the wire.
pub(super) fn prepare(
    agent: &Agent,
    config: &LiveConfigHandle,
    installed: Option<ConfigRevision>,
    choice: &Value,
    authorized: bool,
) -> Result<(PreparedChatProvider, ConfigRevision), &'static str> {
    if !authorized {
        return Err("Model selection requires an operator");
    }
    let choice: Choice =
        serde_json::from_value(choice.clone()).map_err(|_| "Invalid chat model selection")?;
    let pin = match &choice {
        Choice::Conversation { provider } => Some(provider.as_str()),
        Choice::Agent {} => None,
    };
    let published = config.read();
    let revision = published.revision();
    let update = agent
        .prepare_chat_provider(&published, pin, installed == Some(revision))
        .map_err(|_| "The selected chat model is unavailable")?;
    Ok((update, revision))
}

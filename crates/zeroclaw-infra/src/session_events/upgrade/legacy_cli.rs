//! Read master's interactive JSON state once during native-session import.
//! New conversations never write this format.
use crate::session_events::import::{LegacySnapshot, TimestampedMessage};
use serde::Deserialize;
use std::io::Read;
use zeroclaw_api::{model_provider::ChatMessage, session_events::AppendError};

#[derive(Deserialize)]
struct InteractiveState {
    version: u32,
    history: Vec<ChatMessage>,
    #[serde(default)]
    history_has_trim_breadcrumb: bool,
}

pub fn read_snapshot(
    reader: impl Read,
    localized_breadcrumb: &str,
) -> Result<LegacySnapshot, AppendError> {
    let state: InteractiveState =
        serde_json::from_reader(reader).map_err(|error| AppendError::Corrupt(error.to_string()))?;
    let crumb = if state.version >= 2 || state.history_has_trim_breadcrumb {
        Some(state.history_has_trim_breadcrumb)
    } else {
        state
            .history
            .iter()
            .find(|message| message.role != "system")
            .map(|message| {
                message.role == "user"
                    && (message.content == "[earlier turns omitted to fit the context window]"
                        || message.content == localized_breadcrumb)
            })
    };
    Ok(LegacySnapshot {
        messages: state
            .history
            .into_iter()
            .map(|message| TimestampedMessage {
                message,
                created_at: None,
            })
            .collect(),
        history_has_trim_breadcrumb: crumb,
        metadata: vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_versions_preserve_explicit_provenance_and_original_text() {
        for (version, text, explicit, expected) in [
            (
                1,
                "[earlier turns omitted to fit the context window]",
                false,
                true,
            ),
            (1, "localized breadcrumb", false, true),
            (1, "ordinary message", true, true),
            (
                2,
                "[earlier turns omitted to fit the context window]",
                false,
                false,
            ),
            (2, "ordinary message [IMAGE:literal]", true, true),
        ] {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "version":version,"history":[{"role":"user","content":text}],
                "history_has_trim_breadcrumb":explicit,
            }))
            .expect("fixture");
            let snapshot = read_snapshot(bytes.as_slice(), "localized breadcrumb").expect("import");
            assert_eq!(snapshot.history_has_trim_breadcrumb, Some(expected));
            assert_eq!(snapshot.messages[0].message.content, text);
        }
        assert!(read_snapshot(b"invalid".as_slice(), "localized breadcrumb").is_err());
    }
}

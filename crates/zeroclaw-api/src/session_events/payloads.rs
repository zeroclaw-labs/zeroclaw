//! Payload availability states. The event history owns erasure intent and completion.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum PayloadDisposition {
    Present,
    ErasurePending,
    Redacted,
}

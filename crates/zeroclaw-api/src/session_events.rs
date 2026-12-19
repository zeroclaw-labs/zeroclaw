//! Coordinates for reading a contiguous prefix of one durable session stream.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A root agent and its derived agents have separate ordering domains, even
/// when their streams belong to the same logical conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct SessionStreamId(pub Uuid);

/// Position after the last event consumed. Zero denotes the empty prefix and
/// the first committed event has sequence one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct EventCursor {
    pub stream_id: SessionStreamId,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CursorError {
    #[error("expected session stream {}, received {}", .expected.0, .received.0)]
    WrongStream {
        expected: SessionStreamId,
        received: SessionStreamId,
    },
    /// A received sequence at or below the previous one repeats an already
    /// consumed position. A larger, nonadjacent sequence leaves a gap.
    #[error("event sequence {received} does not follow {previous}")]
    Discontinuous { previous: u64, received: u64 },
}

impl EventCursor {
    pub fn beginning(stream_id: SessionStreamId) -> Self {
        Self {
            stream_id,
            sequence: 0,
        }
    }

    /// Accept exactly the next event. A rejected event leaves the last valid
    /// cursor intact so the reader can report the gap or request the page again.
    pub fn advance(&mut self, next: Self) -> Result<(), CursorError> {
        if self.stream_id != next.stream_id {
            return Err(CursorError::WrongStream {
                expected: self.stream_id,
                received: next.stream_id,
            });
        }
        if self.sequence.checked_add(1) != Some(next.sequence) {
            return Err(CursorError::Discontinuous {
                previous: self.sequence,
                received: next.sequence,
            });
        }
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips_with_the_stream_and_advances_one_event() {
        let stream_id = SessionStreamId(Uuid::from_u128(1));
        let mut cursor = EventCursor::beginning(stream_id);
        cursor
            .advance(EventCursor {
                stream_id,
                sequence: 1,
            })
            .unwrap();
        let wire =
            serde_json::json!({"stream_id":"00000000-0000-0000-0000-000000000001","sequence":1});
        assert_eq!(serde_json::to_value(cursor).unwrap(), wire);
        assert_eq!(serde_json::from_value::<EventCursor>(wire).unwrap(), cursor);
    }

    #[test]
    fn a_gap_duplicate_wrong_stream_or_wraparound_preserves_the_cursor() {
        let stream_id = SessionStreamId(Uuid::from_u128(1));
        let original = EventCursor {
            stream_id,
            sequence: 2,
        };
        for sequence in [0, 1, 2, 4] {
            let mut cursor = original;
            assert_eq!(
                cursor.advance(EventCursor {
                    stream_id,
                    sequence
                }),
                Err(CursorError::Discontinuous {
                    previous: 2,
                    received: sequence
                })
            );
            assert_eq!(cursor, original);
        }
        let mut cursor = original;
        assert_eq!(
            cursor.advance(EventCursor {
                stream_id: SessionStreamId(Uuid::from_u128(2)),
                sequence: 3
            }),
            Err(CursorError::WrongStream {
                expected: stream_id,
                received: SessionStreamId(Uuid::from_u128(2)),
            })
        );
        assert_eq!(cursor, original);
        let mut last = EventCursor {
            stream_id,
            sequence: u64::MAX - 1,
        };
        last.advance(EventCursor {
            stream_id,
            sequence: u64::MAX,
        })
        .unwrap();
        assert!(last.advance(EventCursor::beginning(stream_id)).is_err());
        assert_eq!(last.sequence, u64::MAX);
    }

    #[test]
    fn rejects_malformed_stream_identity_on_the_wire() {
        let wire = serde_json::json!({"stream_id":"invalid","sequence":1});
        assert!(serde_json::from_value::<EventCursor>(wire).is_err());
    }
}

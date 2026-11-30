//! Coordinates for reading a contiguous prefix of one durable session stream.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A root agent and its derived agents have separate ordering domains, even
/// when their streams belong to the same logical conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionStreamId(pub Uuid);

/// Position after the last event consumed. Sequence zero is the empty prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventCursor {
    pub stream_id: SessionStreamId,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CursorError {
    #[error("event belongs to a different session stream")]
    WrongStream,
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
            return Err(CursorError::WrongStream);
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
            Err(CursorError::WrongStream)
        );
        assert_eq!(cursor, original);
        let mut last = EventCursor {
            stream_id,
            sequence: u64::MAX,
        };
        assert!(last.advance(EventCursor::beginning(stream_id)).is_err());
        assert_eq!(last.sequence, u64::MAX);
    }
}

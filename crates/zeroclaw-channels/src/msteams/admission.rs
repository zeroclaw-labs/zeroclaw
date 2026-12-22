//! Once-only admission of delivered activities.
//!
//! Bot Framework redelivers an activity whose HTTP acknowledgement it did not
//! receive, under the same activity id. Queuing the redelivery would start a
//! second turn that repeats the first one's replies and tool calls. The
//! listener reserves each admitted activity id here before it enqueues the
//! message; a later delivery of the same id is acknowledged without being
//! queued again.
//!
//! The ids exist only in the deliveries Teams makes, so this set is their
//! record. It is per channel handle, and so per alias. Entries outlive the
//! turn they started, because a redelivery can arrive after that turn has
//! finished; the set is bounded instead, evicting the oldest reservation at
//! the cap.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

/// Upper bound on remembered activities. Teams redelivers within seconds of a
/// lost acknowledgement, so the oldest reservations are the ones a redelivery
/// can no longer target.
const MAX_ACCEPTED_ACTIVITIES: usize = 4096;

/// Conversation id (without any `;messageid=` suffix) and activity id.
type ActivityKey = (String, String);

/// Size-capped set of activities already admitted to a turn.
#[derive(Default)]
pub struct AcceptedActivities {
    inner: Mutex<AcceptedInner>,
}

#[derive(Default)]
struct AcceptedInner {
    keys: HashSet<ActivityKey>,
    /// Reservation order for FIFO eviction at the cap.
    order: VecDeque<ActivityKey>,
}

impl AcceptedActivities {
    /// Reserve `activity_id` in `conversation_id`. Returns `false` when the
    /// activity was already reserved, meaning this delivery is a repeat.
    pub fn reserve(&self, conversation_id: &str, activity_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (conversation_id.to_string(), activity_id.to_string());
        if !inner.keys.insert(key.clone()) {
            return false;
        }
        inner.order.push_back(key);
        while inner.keys.len() > MAX_ACCEPTED_ACTIVITIES {
            let Some(evicted) = inner.order.pop_front() else {
                break;
            };
            inner.keys.remove(&evicted);
        }
        true
    }

    /// Drop a reservation whose message never reached the queue, so the
    /// platform's redelivery is admitted instead of acknowledged and lost.
    pub fn release(&self, conversation_id: &str, activity_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = (conversation_id.to_string(), activity_id.to_string());
        if inner.keys.remove(&key) {
            inner.order.retain(|reserved| reserved != &key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_activity_is_refused() {
        let accepted = AcceptedActivities::default();
        assert!(accepted.reserve("a:1", "100"));
        assert!(!accepted.reserve("a:1", "100"));
    }

    #[test]
    fn the_same_activity_id_in_another_conversation_is_distinct() {
        let accepted = AcceptedActivities::default();
        assert!(accepted.reserve("a:1", "100"));
        assert!(accepted.reserve("a:2", "100"));
    }

    #[test]
    fn a_released_reservation_admits_the_redelivery() {
        let accepted = AcceptedActivities::default();
        assert!(accepted.reserve("a:1", "100"));
        accepted.release("a:1", "100");
        assert!(accepted.reserve("a:1", "100"));
        assert_eq!(accepted.inner.lock().unwrap().order.len(), 1);
    }

    #[test]
    fn eviction_drops_the_oldest_reservation_at_the_cap() {
        let accepted = AcceptedActivities::default();
        for i in 0..=MAX_ACCEPTED_ACTIVITIES {
            assert!(accepted.reserve("a:1", &i.to_string()));
        }
        let inner = accepted.inner.lock().unwrap();
        assert_eq!(inner.keys.len(), MAX_ACCEPTED_ACTIVITIES);
        assert!(!inner.keys.contains(&("a:1".to_string(), "0".to_string())));
        drop(inner);
        assert!(!accepted.reserve("a:1", &MAX_ACCEPTED_ACTIVITIES.to_string()));
    }
}

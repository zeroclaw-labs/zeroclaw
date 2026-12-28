//! In-memory `ConversationReference` store.
//!
//! Teams delivers the `serviceUrl` + conversation id pair on every inbound
//! activity; proactive (outbound) sends need them back. The pair exists
//! nowhere else in the codebase, so this map is the source of truth —
//! created here from platform data, not copied from config. The store is
//! in memory only: after a daemon restart, proactive sends fail until the
//! peer messages the bot again (see `docs/msteams-channel-design.md`).

use std::collections::{HashMap, VecDeque};
use std::sync::RwLock;

/// Everything needed to address a conversation proactively.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationReference {
    /// Bot Connector base URL for this conversation (e.g.
    /// `https://smba.trafficmanager.net/teams/`). Never hardcoded; Teams
    /// sends it on every activity.
    pub service_url: String,
    /// Raw conversation id as delivered by Teams, including any
    /// `;messageid=` thread suffix.
    pub conversation_id: String,
    /// `personal`, `groupChat`, or `channel` (absent on some activities).
    pub conversation_type: Option<String>,
}

impl ConversationReference {
    /// Whether this is a personal (1:1) conversation with the bot.
    #[must_use]
    pub fn is_personal(&self) -> bool {
        self.conversation_type.as_deref() == Some("personal")
    }

    /// Whether this is a channel in a team, as opposed to a personal or
    /// group chat. Threads and the typing indicator both turn on this:
    /// only a channel has threads, and only a channel lacks the indicator.
    #[must_use]
    pub fn is_team_channel(&self) -> bool {
        self.conversation_type.as_deref() == Some("channel")
    }
}

/// Upper bound on stored references. A bot serving thousands of distinct
/// conversations legitimately grows this map; beyond the cap the
/// oldest-recorded conversation is evicted (its next inbound message
/// re-records it).
const MAX_CONVERSATIONS: usize = 4096;

/// Upper bound on peer ids resolved to a personal conversation. Each person
/// arrives under up to two ids (Entra object id and `29:` id).
const MAX_PERSONAL_PEER_IDS: usize = 2 * MAX_CONVERSATIONS;

/// Size-capped conversation-reference map keyed by raw conversation id.
#[derive(Default)]
pub struct ConversationStore {
    inner: RwLock<StoreInner>,
}

#[derive(Default)]
struct StoreInner {
    map: HashMap<String, ConversationReference>,
    /// Insertion order for FIFO eviction at the cap.
    order: VecDeque<String>,
    /// Lowercased peer id → id of that peer's personal conversation with the
    /// bot. Filled only from admitted personal messages, so a group chat or
    /// team channel never stands in for a private destination.
    personal_by_peer: HashMap<String, String>,
    /// Insertion order for FIFO eviction at the cap.
    peer_order: VecDeque<String>,
}

impl ConversationStore {
    /// Record (or refresh) the reference for its conversation id.
    pub fn record(&self, reference: ConversationReference) {
        let Ok(mut inner) = self.inner.write() else {
            return;
        };
        let key = reference.conversation_id.clone();
        if inner.map.insert(key.clone(), reference).is_none() {
            inner.order.push_back(key);
            while inner.map.len() > MAX_CONVERSATIONS {
                let Some(evicted) = inner.order.pop_front() else {
                    break;
                };
                inner.map.remove(&evicted);
            }
        }
    }

    /// Look up the reference for a raw conversation id.
    #[must_use]
    pub fn get(&self, conversation_id: &str) -> Option<ConversationReference> {
        self.inner
            .read()
            .ok()
            .and_then(|inner| inner.map.get(conversation_id).cloned())
    }

    /// Record (or refresh) `peer_id`'s personal conversation. Callers pass
    /// only ids of a sender admitted in a personal chat; every such message
    /// refreshes the entry, so a changed conversation id is picked up.
    pub fn record_personal_peer(&self, peer_id: &str, conversation_id: &str) {
        let Ok(mut inner) = self.inner.write() else {
            return;
        };
        let key = peer_id.to_ascii_lowercase();
        if inner
            .personal_by_peer
            .insert(key.clone(), conversation_id.to_string())
            .is_none()
        {
            inner.peer_order.push_back(key);
            while inner.personal_by_peer.len() > MAX_PERSONAL_PEER_IDS {
                let Some(evicted) = inner.peer_order.pop_front() else {
                    break;
                };
                inner.personal_by_peer.remove(&evicted);
            }
        }
    }

    /// Resolve a peer id (case-insensitive) to the reference of that peer's
    /// personal conversation. Returns `None` unless the stored conversation is
    /// still present and personal.
    #[must_use]
    pub fn personal_for_peer(&self, peer_id: &str) -> Option<ConversationReference> {
        let inner = self.inner.read().ok()?;
        let conversation_id = inner.personal_by_peer.get(&peer_id.to_ascii_lowercase())?;
        inner
            .map
            .get(conversation_id)
            .filter(|reference| reference.is_personal())
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(id: &str) -> ConversationReference {
        ConversationReference {
            service_url: "https://smba.trafficmanager.net/teams/".to_string(),
            conversation_id: id.to_string(),
            conversation_type: Some("personal".to_string()),
        }
    }

    #[test]
    fn record_and_get_roundtrip() {
        let store = ConversationStore::default();
        assert!(store.get("a:1").is_none());
        store.record(reference("a:1"));
        assert_eq!(store.get("a:1").unwrap().conversation_id, "a:1");
    }

    #[test]
    fn rerecord_updates_without_duplicating_order() {
        let store = ConversationStore::default();
        store.record(reference("a:1"));
        let updated = ConversationReference {
            service_url: "https://smba.trafficmanager.net/emea/".to_string(),
            ..reference("a:1")
        };
        store.record(updated.clone());
        assert_eq!(store.get("a:1").unwrap(), updated);
        assert_eq!(store.inner.read().unwrap().order.len(), 1);
    }

    #[test]
    fn eviction_drops_oldest_at_cap() {
        let store = ConversationStore::default();
        for i in 0..=MAX_CONVERSATIONS {
            store.record(reference(&format!("a:{i}")));
        }
        assert!(store.get("a:0").is_none(), "oldest entry must be evicted");
        assert!(store.get(&format!("a:{MAX_CONVERSATIONS}")).is_some());
        assert_eq!(store.inner.read().unwrap().map.len(), MAX_CONVERSATIONS);
    }

    #[test]
    fn a_peer_id_resolves_to_its_personal_conversation_case_insensitively() {
        let store = ConversationStore::default();
        store.record(reference("a:1"));
        store.record_personal_peer("00000000-0000-0000-0000-00000000FEED", "a:1");
        let resolved = store
            .personal_for_peer("00000000-0000-0000-0000-00000000feed")
            .unwrap();
        assert_eq!(resolved.conversation_id, "a:1");
        assert!(store.personal_for_peer("29:someone-else").is_none());
    }

    #[test]
    fn a_peer_never_resolves_to_a_conversation_that_is_not_personal() {
        let store = ConversationStore::default();
        store.record(ConversationReference {
            conversation_type: Some("groupChat".to_string()),
            ..reference("19:group@thread.v2")
        });
        store.record_personal_peer("29:user-x", "19:group@thread.v2");
        assert!(store.personal_for_peer("29:user-x").is_none());
    }

    #[test]
    fn a_newer_personal_conversation_replaces_the_peers_old_one() {
        let store = ConversationStore::default();
        store.record(reference("a:old"));
        store.record(reference("a:new"));
        store.record_personal_peer("29:user-x", "a:old");
        store.record_personal_peer("29:user-x", "a:new");
        assert_eq!(
            store
                .personal_for_peer("29:user-x")
                .unwrap()
                .conversation_id,
            "a:new"
        );
        assert_eq!(store.inner.read().unwrap().peer_order.len(), 1);
    }

    #[test]
    fn peer_eviction_drops_the_oldest_id_at_cap() {
        let store = ConversationStore::default();
        store.record(reference("a:1"));
        for i in 0..=MAX_PERSONAL_PEER_IDS {
            store.record_personal_peer(&format!("29:user-{i}"), "a:1");
        }
        assert!(store.personal_for_peer("29:user-0").is_none());
        assert!(
            store
                .personal_for_peer(&format!("29:user-{MAX_PERSONAL_PEER_IDS}"))
                .is_some()
        );
        assert_eq!(
            store.inner.read().unwrap().personal_by_peer.len(),
            MAX_PERSONAL_PEER_IDS
        );
    }

    #[test]
    fn is_personal_tracks_conversation_type() {
        assert!(reference("a:1").is_personal());
        let channel = ConversationReference {
            conversation_type: Some("channel".to_string()),
            ..reference("19:x@thread.tacv2")
        };
        assert!(!channel.is_personal());
        let unknown = ConversationReference {
            conversation_type: None,
            ..reference("a:2")
        };
        assert!(!unknown.is_personal());
    }

    #[test]
    fn is_team_channel_separates_channels_from_group_chats() {
        let channel = ConversationReference {
            conversation_type: Some("channel".to_string()),
            ..reference("19:x@thread.tacv2")
        };
        assert!(channel.is_team_channel());
        // A group chat is not a channel: it has no threads and, unlike a
        // channel, Teams does render a typing indicator in it.
        let group = ConversationReference {
            conversation_type: Some("groupChat".to_string()),
            ..reference("19:y@thread.v2")
        };
        assert!(!group.is_team_channel());
        assert!(!reference("a:1").is_team_channel());
        let unknown = ConversationReference {
            conversation_type: None,
            ..reference("a:2")
        };
        assert!(!unknown.is_team_channel());
    }
}

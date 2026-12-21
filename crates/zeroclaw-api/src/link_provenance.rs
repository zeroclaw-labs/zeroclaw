//! Per-conversation record of where fetchable addresses came from.
//!
//! A fetch tool that sends a model-built address can leak conversation data
//! in its path or query. The provenance rule allows an address only when it
//! did not come from the model: an exact link that arrived from outside (a
//! principal message, a search result, a fetched page), a host the trusted
//! principal named, or a host on the operator's list. This store holds the
//! first two facts. The runtime owns one per session key and scopes it over
//! the turn through [`crate::TOOL_LOOP_LINK_PROVENANCE`]; tools that read
//! outside content add the links they returned, and fetch tools check
//! against it.
//!
//! Entries are already normalised by the caller (see the tools crate's
//! `link_provenance` helpers). Nothing here learns a host from content: only
//! [`LinkProvenance::record_principal_hosts`] adds hosts, and the runtime
//! calls it for trusted principal input alone.

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;

/// Most links one conversation keeps. The oldest are dropped first, so a
/// long research session only loses links it saw long ago; a dropped link is
/// refused, never allowed.
pub const MAX_LINKS_PER_CONVERSATION: usize = 2048;

/// Most principal-named hosts one conversation keeps.
pub const MAX_HOSTS_PER_CONVERSATION: usize = 512;

#[derive(Default)]
struct BoundedSet {
    order: VecDeque<String>,
    members: HashSet<String>,
}

impl BoundedSet {
    fn insert(&mut self, value: String, cap: usize) {
        if self.members.contains(&value) {
            return;
        }
        if self.order.len() >= cap
            && let Some(oldest) = self.order.pop_front()
        {
            self.members.remove(&oldest);
        }
        self.members.insert(value.clone());
        self.order.push_back(value);
    }

    fn contains(&self, value: &str) -> bool {
        self.members.contains(value)
    }
}

#[derive(Default)]
struct Inner {
    links: BoundedSet,
    principal_hosts: BoundedSet,
}

/// Seen links and principal-named hosts for one conversation.
#[derive(Default)]
pub struct LinkProvenance {
    inner: Mutex<Inner>,
}

impl LinkProvenance {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // The sets stay consistent across a panic in another holder: each
        // insert completes before the guard drops.
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record normalised link keys that arrived from outside the model.
    pub fn record_links(&self, keys: impl IntoIterator<Item = String>) {
        let mut inner = self.lock();
        for key in keys {
            inner.links.insert(key, MAX_LINKS_PER_CONVERSATION);
        }
    }

    /// Record normalised hosts named by the trusted principal.
    pub fn record_principal_hosts(&self, hosts: impl IntoIterator<Item = String>) {
        let mut inner = self.lock();
        for host in hosts {
            inner
                .principal_hosts
                .insert(host, MAX_HOSTS_PER_CONVERSATION);
        }
    }

    /// Forget everything, for a conversation its owner clears.
    pub fn clear(&self) {
        *self.lock() = Inner::default();
    }

    pub fn has_link(&self, key: &str) -> bool {
        self.lock().links.contains(key)
    }

    pub fn has_principal_host(&self, host: &str) -> bool {
        self.lock().principal_hosts.contains(host)
    }

    /// The store a fetch tool should consult for the current turn, if the
    /// runtime scoped one.
    pub fn current() -> Option<std::sync::Arc<Self>> {
        crate::TOOL_LOOP_LINK_PROVENANCE
            .try_with(Clone::clone)
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_answers_links_and_hosts_separately() {
        let store = LinkProvenance::new();
        store.record_links(["example.com/a".to_string()]);
        store.record_principal_hosts(["bailii.org".to_string()]);

        assert!(store.has_link("example.com/a"));
        assert!(!store.has_link("example.com/b"));
        assert!(store.has_principal_host("bailii.org"));
        // A seen link never makes its host principal-named.
        assert!(!store.has_principal_host("example.com"));

        store.clear();
        assert!(!store.has_link("example.com/a"));
        assert!(!store.has_principal_host("bailii.org"));
    }

    #[test]
    fn oldest_links_are_dropped_past_the_cap() {
        let store = LinkProvenance::new();
        store.record_links((0..=MAX_LINKS_PER_CONVERSATION).map(|i| format!("h.example/{i}")));

        assert!(!store.has_link("h.example/0"));
        assert!(store.has_link("h.example/1"));
        assert!(store.has_link(&format!("h.example/{MAX_LINKS_PER_CONVERSATION}")));
    }

    #[test]
    fn duplicate_links_do_not_evict() {
        let store = LinkProvenance::new();
        store.record_links(["a.example/".to_string()]);
        store.record_links(std::iter::repeat_n(
            "a.example/".to_string(),
            MAX_LINKS_PER_CONVERSATION + 5,
        ));
        store.record_links(["b.example/".to_string()]);

        assert!(store.has_link("a.example/"));
        assert!(store.has_link("b.example/"));
    }

    #[tokio::test]
    async fn current_reads_the_scoped_store_only() {
        assert!(LinkProvenance::current().is_none());
        let store = std::sync::Arc::new(LinkProvenance::new());
        store.record_links(["x.example/".to_string()]);
        let seen = crate::TOOL_LOOP_LINK_PROVENANCE
            .scope(Some(store), async {
                LinkProvenance::current().is_some_and(|s| s.has_link("x.example/"))
            })
            .await;
        assert!(seen);
    }
}

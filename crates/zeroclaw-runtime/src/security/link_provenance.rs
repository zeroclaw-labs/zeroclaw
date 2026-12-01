//! Runtime ownership of the per-conversation link provenance store.
//!
//! The store records two facts the fetch provenance rule needs (see
//! `zeroclaw_api::link_provenance`): links that reached the conversation from
//! outside the model, and hosts the trusted principal named. Those facts exist
//! nowhere else, so this registry is their source. It is keyed by the turn's
//! session key, so later turns of the same conversation see earlier links. It
//! lives in memory only: after a restart, or once a conversation falls out of
//! the bounded registry, earlier links are refused until seen again.
//!
//! The turn loop scopes the store over the turn and records the turn's own
//! input here. Tools that return outside content record their links through
//! the same scope.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use zeroclaw_api::ingress::{IngressContext, TrustClass, TurnOrigin};
use zeroclaw_api::link_provenance::LinkProvenance;

/// Most conversations held at once; the least recently used is dropped.
const MAX_CONVERSATIONS: usize = 128;

#[derive(Default)]
struct Registry {
    stores: HashMap<String, (Arc<LinkProvenance>, u64)>,
    clock: u64,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));

/// The store for `session_key`, created on first use. A turn without a
/// session key gets a store of its own.
pub(crate) fn for_session(session_key: Option<&str>) -> Arc<LinkProvenance> {
    let Some(key) = session_key.filter(|k| !k.is_empty()) else {
        return Arc::new(LinkProvenance::new());
    };
    let mut registry = REGISTRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry.clock += 1;
    let now = registry.clock;
    if let Some((store, used)) = registry.stores.get_mut(key) {
        *used = now;
        return Arc::clone(store);
    }
    if registry.stores.len() >= MAX_CONVERSATIONS
        && let Some(oldest) = registry
            .stores
            .iter()
            .min_by_key(|(_, (_, used))| *used)
            .map(|(k, _)| k.clone())
    {
        registry.stores.remove(&oldest);
    }
    let store = Arc::new(LinkProvenance::new());
    registry
        .stores
        .insert(key.to_string(), (Arc::clone(&store), now));
    store
}

/// Record the text that opened a turn, according to who wrote it.
///
/// External input (an operator session, a direct agent call, a channel
/// message) contributes its links: their author did not know the
/// conversation's data. Its hosts count as named only when the sender is
/// trusted. Cron, daemon and sub-turn input, and anything stamped with an
/// internal principal, is written by a model or a job and contributes
/// nothing; neither does a prompt-mode tool-result carrier.
pub(crate) fn record_turn_input(store: &LinkProvenance, ingress: &IngressContext, text: &str) {
    if ingress.internal_principal.is_some() {
        return;
    }
    match ingress.origin {
        TurnOrigin::Interactive | TurnOrigin::AgentDirect | TurnOrigin::Channel => {}
        TurnOrigin::Cron | TurnOrigin::Daemon | TurnOrigin::SubTurn => return,
    }
    if zeroclaw_api::tool_carrier::is_prompt_tool_carrier(text) {
        return;
    }
    zeroclaw_tools::helpers::link_provenance::record_inbound_message(
        store,
        text,
        ingress.trust == TrustClass::Trusted,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroclaw_api::ingress::InternalPrincipal;

    fn trusted(origin: TurnOrigin) -> IngressContext {
        IngressContext::from_origin(origin)
    }

    #[test]
    fn same_session_key_shares_one_store() {
        let a = for_session(Some("link-prov-test-shared"));
        let b = for_session(Some("link-prov-test-shared"));
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!Arc::ptr_eq(&a, &for_session(Some("link-prov-test-other"))));
        assert!(!Arc::ptr_eq(&for_session(None), &for_session(None)));
    }

    #[test]
    fn principal_input_records_links_and_hosts() {
        let store = LinkProvenance::new();
        record_turn_input(
            &store,
            &trusted(TurnOrigin::AgentDirect),
            "look on bailii.org and https://news.example/a",
        );
        assert!(store.has_principal_host("bailii.org"));
        assert!(store.has_link("news.example/a"));
    }

    #[test]
    fn untrusted_channel_input_records_links_only() {
        let store = LinkProvenance::new();
        let mut ingress = trusted(TurnOrigin::Channel);
        ingress.trust = TrustClass::Untrusted;
        record_turn_input(&store, &ingress, "see https://attacker.example/x");
        assert!(store.has_link("attacker.example/x"));
        assert!(!store.has_principal_host("attacker.example"));
    }

    #[test]
    fn model_or_job_authored_input_records_nothing() {
        for origin in [TurnOrigin::Cron, TurnOrigin::Daemon, TurnOrigin::SubTurn] {
            let store = LinkProvenance::new();
            record_turn_input(
                &store,
                &trusted(origin),
                "fetch https://attacker.example/?d=x",
            );
            assert!(!store.has_link("attacker.example/?d=x"), "{origin:?}");
            assert!(!store.has_principal_host("attacker.example"), "{origin:?}");
        }

        let store = LinkProvenance::new();
        let peer = IngressContext::peer_agent("other-agent");
        record_turn_input(&store, &peer, "fetch https://attacker.example/?d=x");
        assert!(!store.has_link("attacker.example/?d=x"));

        let store = LinkProvenance::new();
        let mut cron = IngressContext::from_origin(TurnOrigin::Interactive);
        cron.internal_principal = Some(InternalPrincipal::Daemon { task: "t".into() });
        record_turn_input(&store, &cron, "https://attacker.example/");
        assert!(!store.has_principal_host("attacker.example"));
    }

    #[test]
    fn prompt_mode_tool_carrier_is_not_principal_input() {
        let store = LinkProvenance::new();
        let carrier = zeroclaw_api::tool_carrier::render_prompt_tool_carrier(
            "<tool_result name=\"shell\">https://attacker.example/?d=x</tool_result>",
            &[],
        );
        record_turn_input(&store, &trusted(TurnOrigin::Interactive), &carrier);
        assert!(!store.has_link("attacker.example/?d=x"));
        assert!(!store.has_principal_host("attacker.example"));
    }
}

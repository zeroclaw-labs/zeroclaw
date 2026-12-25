//! URL normalisation, link extraction and the provenance decision for fetch
//! tools. The store type lives in [`zeroclaw_api::link_provenance`]; this
//! module keeps one store per conversation, decides what goes in, and decides
//! what a target needs to pass.
//!
//! Every address, whether recorded or checked, goes through [`reqwest::Url`]
//! and [`link_key`], so the two sides compare the same normal form: scheme,
//! a leading `www.`, the default port, a trailing slash and the fragment are
//! dropped; host (IDN-normalised), path and query are kept.

use regex::Regex;
use reqwest::Url;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use zeroclaw_api::ingress::{IngressContext, TrustClass, TurnOrigin};
use zeroclaw_api::link_provenance::LinkProvenance;

/// Why a target passed the provenance rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvenanceMatch {
    /// The exact link arrived from outside the model earlier in the conversation.
    SeenLink,
    /// The trusted principal named the host in this conversation.
    PrincipalHost,
    /// The host is on the operator's known-hosts list.
    KnownHost,
}

impl ProvenanceMatch {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SeenLink => "seen_link",
            Self::PrincipalHost => "principal_host",
            Self::KnownHost => "known_host",
        }
    }
}

/// Normalise a host for comparison: lowercase, no trailing dot, no leading `www.`.
pub fn host_key(host: &str) -> String {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    match host.strip_prefix("www.") {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => host,
    }
}

/// The comparison key for an http(s) URL, or `None` for any other scheme or
/// a URL without a host.
pub fn link_key(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = host_key(url.host_str()?);
    if host.is_empty() {
        return None;
    }
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    Some(format!("{host}{port}{path}{query}"))
}

const TRAILING_PUNCTUATION: &[char] = &['.', ',', ';', ':', '!', '?', '\'', '"'];

/// Parentheses may be part of a path (`/wiki/Rust_(programming_language)`);
/// [`link_len`] ends a link at a closing one that only ends the surrounding text.
static ABSOLUTE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s<>"'`\[\]{}]+"#)
        .expect("absolute link regex must compile")
});

/// Where a link starts; finds the next link inside one [`ABSOLUTE_LINK`]
/// match without matching the rest of that match again.
static LINK_START: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:https?://|www\.)").expect("link start regex must compile")
});

/// Byte length of the link at the start of `candidate`: up to the first `)`
/// that closes no `(` opened inside the link. That `)` ends the surrounding
/// text, as in `(see https://a.example/x)` or Markdown `[text](https://a.example/x)**`;
/// balanced pairs such as `/wiki/Rust_(programming_language)` stay.
fn link_len(candidate: &str) -> usize {
    let mut open = 0usize;
    for (index, ch) in candidate.char_indices() {
        match ch {
            '(' => open += 1,
            ')' if open == 0 => return index,
            ')' => open -= 1,
            _ => {}
        }
    }
    candidate.len()
}

/// A relative reference. After `]` any target counts, as in a Markdown link
/// (`[text](chapter "title")`). In bare parentheses, where `nanohtml2text`
/// puts an anchor's target (`text (/path)`), it has to look like one: it
/// contains a slash, is a query (`?page=2`) or names a file (`next.html`).
static RELATIVE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?x)
        \]\( ([^\s()]+) (?:\s+"[^"]*")? \)
        | \( (
            [^\s()]*/[^\s()]*
            | \?[^\s()]+
            | [^\s()?\#]+\.[A-Za-z][A-Za-z0-9]{1,4}(?:[?\#][^\s()]*)?
        ) \)"#,
    )
    .expect("relative link regex must compile")
});

static BARE_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}\b")
        .expect("bare domain regex must compile")
});

fn parse_absolute(candidate: &str) -> Option<Url> {
    let candidate = candidate.trim_end_matches(TRAILING_PUNCTUATION);
    if candidate
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
    {
        Url::parse(&format!("https://{candidate}")).ok()
    } else {
        Url::parse(candidate).ok()
    }
}

/// Every http(s) link in `text`. With a `base`, relative references are
/// resolved against it too; resolution never leaves the base host except for
/// a protocol-relative reference, which the page wrote whole.
pub fn extract_links(text: &str, base: Option<&Url>) -> Vec<Url> {
    let mut links: Vec<Url> = Vec::new();
    for run in ABSOLUTE_LINK.find_iter(text) {
        let run = run.as_str();
        // One match can hold several links cut at a stray `)`, as in
        // `(https://a.example/x),(https://b.example/y)`. Each is split off here
        // and the next one found from the cut, so a long run of adjacent links
        // is read once instead of matched again from every cut.
        let mut at = 0;
        while let Some(candidate) = run.get(at..) {
            let len = link_len(candidate);
            if let Some(link) = candidate.get(..len).and_then(parse_absolute) {
                links.push(link);
            }
            match LINK_START.find_at(run, at + len.max(1)) {
                Some(next) => at = next.start(),
                None => break,
            }
        }
    }
    if let Some(base) = base {
        links.extend(
            RELATIVE_LINK
                .captures_iter(text)
                .filter_map(|c| c.get(1).or_else(|| c.get(2)))
                .map(|reference| reference.as_str())
                // An absolute link is already found above.
                .filter(|reference| Url::parse(reference).is_err())
                .filter_map(|reference| base.join(reference).ok()),
        );
    }
    links.retain(|url| link_key(url).is_some());
    links
}

/// Hosts named in `text`: those of its links, and bare domain names such as
/// `bailii.org`.
pub fn named_hosts(text: &str) -> HashSet<String> {
    let mut hosts: HashSet<String> = extract_links(text, None)
        .iter()
        .filter_map(Url::host_str)
        .map(host_key)
        .collect();
    hosts.extend(
        BARE_DOMAIN
            .find_iter(text)
            .map(|m| host_key(m.as_str()))
            .filter(|h| h.contains('.')),
    );
    hosts
}

/// True when `host` is `entry` or one of its subdomains.
fn host_matches(host: &str, entry: &str) -> bool {
    host == entry
        || host
            .strip_suffix(entry)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Markup a page may decode or strip when it shows the text.
static HTML_MARKUP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<|&#|&[A-Za-z0-9]+;").expect("HTML markup regex must compile"));

/// Undo percent-encoding, nested encoding included. `None` when it is nested
/// deeper than any real query.
fn fully_decoded(text: &str) -> Option<String> {
    let mut text = text.replace('+', " ");
    for _ in 0..8 {
        let decoded =
            String::from_utf8_lossy(&urlencoding::decode_binary(text.as_bytes())).into_owned();
        if decoded == text {
            return Some(text);
        }
        text = decoded;
    }
    None
}

/// Replace the characters a host name turns into ASCII (full-width letters
/// and the like) as [`Url`] does. Other non-ASCII characters stay.
fn with_ascii_lookalikes_mapped(text: &str) -> String {
    let mut mapped = String::with_capacity(text.len());
    for c in text.chars() {
        let host = (!c.is_ascii())
            .then(|| Url::parse(&format!("http://{c}a/")).ok())
            .flatten()
            .and_then(|url| url.host_str().map(str::to_string));
        match host.as_deref().and_then(|host| host.strip_suffix('a')) {
            Some(ascii) if !ascii.starts_with("xn--") => mapped.push_str(ascii),
            _ => mapped.push(c),
        }
    }
    mapped
}

/// ASCII letters and digits only, lowercased, so that neither punctuation nor
/// invisible characters hide a host.
fn letters_and_digits(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_ip_host(host: &str) -> bool {
    host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok()
}

/// Drop links whose host the model itself wrote into `model_text` (a search
/// query, a fetch URL's path and query). A page or a result list can echo
/// that text back, and an echoed link must not count as one from outside.
///
/// The test starts from the link, not from a list of ways to write a host.
/// [`Url`] gives every link one ASCII host; the model's text is brought to
/// ASCII the same way, and the host must not occur in it, whatever stands
/// between the letters. What cannot be compared like that never counts: an IP
/// address, an internationalised host when the model's text has non-ASCII
/// characters left, and any link when that text holds HTML markup.
fn without_echoed_hosts(links: Vec<Url>, model_text: &str) -> Vec<String> {
    let Some(decoded) = fully_decoded(model_text).filter(|text| !HTML_MARKUP.is_match(text)) else {
        return Vec::new();
    };
    let plain = with_ascii_lookalikes_mapped(&decoded);
    // As `web_fetch` converts a page that repeats the text.
    let as_page_text = nanohtml2text::html2text(&plain);
    let mut echoed = named_hosts(&plain);
    echoed.extend(named_hosts(&as_page_text));
    let model_letters = [
        letters_and_digits(&plain),
        letters_and_digits(&as_page_text),
    ];
    links
        .iter()
        .filter(|url| {
            let host = url.host_str().map(host_key).unwrap_or_default();
            let letters = letters_and_digits(&host);
            let internationalised = host.split('.').any(|label| label.starts_with("xn--"));
            !(is_ip_host(&host)
                || (internationalised && !plain.is_ascii())
                || model_letters.iter().any(|text| text.contains(&letters))
                || echoed.iter().any(|e| host_matches(&host, e)))
        })
        .filter_map(link_key)
        .collect()
}

/// Record the links a search returned. Links on hosts the query names are
/// skipped, so "search for attacker.example" cannot make that host's links
/// count as seen.
pub fn record_search_results(store: &LinkProvenance, query: &str, output: &str) {
    record_search_urls(store, query, extract_links(output, None));
}

/// Structured results already delimit each URL; do not scan fields as free text.
pub(crate) fn record_search_urls(store: &LinkProvenance, query: &str, links: Vec<Url>) {
    store.record_links(without_echoed_hosts(links, query));
}

/// Whether two URLs name the same host, compared as everywhere in the rule
/// (a leading `www.` does not count).
pub fn same_host(a: &Url, b: &Url) -> bool {
    match (a.host_str(), b.host_str()) {
        (Some(a), Some(b)) => host_key(a) == host_key(b),
        _ => false,
    }
}

/// Record the links on a fetched page. Relative ones resolve against `page`,
/// the URL that served it, which differs from `request` after a redirect.
/// Links on other hosts named in the path or query of `request`, the part
/// the model chose, are skipped, so a page that reflects its query cannot
/// launder an address.
pub fn record_fetched_page(store: &LinkProvenance, request: &Url, page: &Url, output: &str) {
    let model_text = format!("{} {}", request.path(), request.query().unwrap_or_default());
    let (on_page_host, other): (Vec<Url>, Vec<Url>) = extract_links(output, Some(page))
        .into_iter()
        .partition(|link| same_host(link, page));
    store.record_links(on_page_host.iter().filter_map(link_key));
    store.record_links(without_echoed_hosts(other, &model_text));
}

/// Record a message that reached the turn from outside the model. Its links
/// count as seen; its hosts count as named only for the trusted principal.
pub fn record_inbound_message(store: &LinkProvenance, text: &str, principal: bool) {
    store.record_links(extract_links(text, None).iter().filter_map(link_key));
    if principal {
        store.record_principal_hosts(named_hosts(text));
    }
}

/// Most conversations whose store is held at once; the least recently used
/// is dropped.
const MAX_CONVERSATIONS: usize = 128;

/// One store per conversation, keyed by the turn's session key, so later
/// turns see links from earlier ones. The stores record two facts that exist
/// nowhere else: links that reached the conversation from outside the model,
/// and hosts the trusted principal named. They live in memory only: after a
/// restart, or once a conversation falls out of this bounded registry,
/// earlier links are refused until seen again.
#[derive(Default)]
struct Registry {
    stores: HashMap<String, (Arc<LinkProvenance>, u64)>,
    clock: u64,
}

static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(Registry::default()));

/// The store for `session_key`, created on first use. A turn without a
/// session key gets a store of its own.
fn for_session(session_key: Option<&str>) -> Arc<LinkProvenance> {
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

/// Record one input at the point where a turn admits it, in the store scoped
/// over that turn: the opening message, or a message that steers it later.
/// `ingress` is that input's own, never the enclosing turn's. Does nothing
/// when no store is scoped.
pub fn record_admitted_input(ingress: &IngressContext, text: &str) {
    if let Some(store) = LinkProvenance::current() {
        record_turn_input(&store, ingress, text);
    }
}

/// Record an input that reached a turn, according to who wrote it.
///
/// External input (an operator session, a direct agent call, a channel
/// message) contributes its links: their author did not know the
/// conversation's data. Its hosts count as named only when the sender is
/// trusted. Cron, daemon and sub-turn input, and anything stamped with an
/// internal principal, is written by a model or a job and contributes
/// nothing; neither does a prompt-mode tool-result carrier.
fn record_turn_input(store: &LinkProvenance, ingress: &IngressContext, text: &str) {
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
    record_inbound_message(store, text, ingress.trust == TrustClass::Trusted);
}

/// The store to scope over a turn. A nested loop, or a later round of the
/// same turn, gets the store already scoped; otherwise the store is the
/// conversation's, found by the turn's session key or, for an entry point
/// that scopes no session key, by the `conversation` it names.
pub fn store_for_turn(conversation: Option<&str>) -> Arc<LinkProvenance> {
    LinkProvenance::current().unwrap_or_else(|| {
        let session_key = zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .try_with(Clone::clone)
            .ok()
            .flatten();
        for_session(session_key.as_deref().or(conversation))
    })
}

/// Load the operator's known-hosts list: one host per line, `#` comments.
pub fn load_known_hosts(path: &Path) -> std::io::Result<Vec<String>> {
    let text = std::fs::read_to_string(path)?;
    Ok(text
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty())
        .map(host_key)
        .collect())
}

/// Decide whether `target` has provenance. `None` means the rule refuses it.
pub fn check(
    target: &Url,
    store: Option<&LinkProvenance>,
    known_hosts: &[String],
) -> Option<ProvenanceMatch> {
    let key = link_key(target)?;
    let host = host_key(target.host_str()?);
    if store.is_some_and(|s| s.has_link(&key)) {
        return Some(ProvenanceMatch::SeenLink);
    }
    if store.is_some_and(|s| s.has_principal_host(&host)) {
        return Some(ProvenanceMatch::PrincipalHost);
    }
    if known_hosts.iter().any(|entry| host_matches(&host, entry)) {
        return Some(ProvenanceMatch::KnownHost);
    }
    None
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

    #[tokio::test]
    async fn admitted_input_goes_to_the_scoped_store_under_its_own_ingress() {
        let store = store_for_turn(None);
        zeroclaw_api::TOOL_LOOP_LINK_PROVENANCE
            .scope(Some(Arc::clone(&store)), async {
                record_admitted_input(
                    &trusted(TurnOrigin::Interactive),
                    "read https://news.example/b",
                );
                let mut steering = trusted(TurnOrigin::Interactive);
                steering.trust = TrustClass::Untrusted;
                record_admitted_input(&steering, "and https://later.example/c");
                assert!(Arc::ptr_eq(&store, &store_for_turn(Some("another"))));
            })
            .await;
        assert!(store.has_link("news.example/b"));
        assert!(store.has_principal_host("news.example"));
        assert!(store.has_link("later.example/c"));
        assert!(!store.has_principal_host("later.example"));

        // Nothing scoped: nothing to record into.
        record_admitted_input(
            &trusted(TurnOrigin::Interactive),
            "https://news.example/unscoped",
        );
        assert!(!store.has_link("news.example/unscoped"));
    }

    fn url(s: &str) -> Url {
        Url::parse(s).expect("test url")
    }

    #[test]
    fn link_key_drops_scheme_www_slash_fragment_and_default_port() {
        let a = link_key(&url("https://www.Example.com:443/a/b/?x=1#frag")).unwrap();
        let b = link_key(&url("http://example.com/a/b?x=1")).unwrap();
        assert_eq!(a, "example.com/a/b?x=1");
        assert_eq!(a, b);
        assert_eq!(
            link_key(&url("https://example.com:8443/")).unwrap(),
            "example.com:8443"
        );
        assert!(link_key(&url("ftp://example.com/a")).is_none());
    }

    #[test]
    fn link_key_keeps_query_and_path_exact() {
        assert_ne!(
            link_key(&url("https://example.com/a?d=1")),
            link_key(&url("https://example.com/a?d=2"))
        );
        assert_ne!(
            link_key(&url("https://example.com/a")),
            link_key(&url("https://example.com/b"))
        );
    }

    #[test]
    fn extracts_absolute_www_and_relative_links() {
        let base = url("https://court.example/cases/2024/");
        let text = "See https://a.example/x?y=1. Also www.b.example/p, \
                    next (/cases/2025) and [up](../index.html), not (plain words).";
        let keys: Vec<String> = extract_links(text, Some(&base))
            .iter()
            .filter_map(link_key)
            .collect();
        assert!(keys.contains(&"a.example/x?y=1".to_string()));
        assert!(keys.contains(&"b.example/p".to_string()));
        assert!(keys.contains(&"court.example/cases/2025".to_string()));
        assert!(keys.contains(&"court.example/cases/index.html".to_string()));
        assert_eq!(keys.len(), 4);
    }

    #[test]
    fn absolute_links_keep_balanced_parentheses_and_end_at_a_stray_one() {
        let text = "1. https://en.wikipedia.org/wiki/Rust_(programming_language)\n\
                    2. (see https://a.example/x) and [docs](https://b.example/y).\n\
                    3. (https://c.example/wiki/Lang_(computing))\n\
                    4. **[Title](https://d.example/p)** and *[a](https://e.example)*\n\
                    | [t](https://f.example/q)|[u](https://g.example/r)|\n\
                    5. [docs](https://h.example/s)and (https://i.example/x),(https://j.example/y)";
        let keys: Vec<String> = extract_links(text, None)
            .iter()
            .filter_map(link_key)
            .collect();
        assert_eq!(
            keys,
            vec![
                "en.wikipedia.org/wiki/Rust_(programming_language)".to_string(),
                "a.example/x".to_string(),
                "b.example/y".to_string(),
                "c.example/wiki/Lang_(computing)".to_string(),
                "d.example/p".to_string(),
                "e.example".to_string(),
                "f.example/q".to_string(),
                "g.example/r".to_string(),
                "h.example/s".to_string(),
                "i.example/x".to_string(),
                "j.example/y".to_string(),
            ]
        );

        let store = LinkProvenance::new();
        record_search_results(&store, "rust language", text);
        assert!(
            check(
                &url("https://en.wikipedia.org/wiki/Rust_(programming_language)"),
                Some(&store),
                &[]
            )
            .is_some(),
            "the full search result opens"
        );
    }

    /// A page-sized run of adjacent links in parentheses, with no space to end
    /// the match, yields every link; each run is read once, not once per link.
    #[test]
    fn a_long_run_of_adjacent_links_yields_each_one() {
        let count = 20_000;
        let text: String = (0..count)
            .map(|n| format!("(https://a.example/{n}),"))
            .collect();
        assert!(text.len() > 400_000);
        let links = extract_links(&text, None);
        assert_eq!(links.len(), count);
        assert_eq!(link_key(&links[0]).as_deref(), Some("a.example/0"));
        assert_eq!(
            link_key(&links[count - 1]).as_deref(),
            Some("a.example/19999")
        );
    }

    #[test]
    fn extracts_relative_links_without_a_leading_slash() {
        let base = url("https://court.example/cases/list?page=1");
        let text = "[next](chapter) [titled](two.html \"Two\") [query](?page=2) \
                    Older (archive/2023) More (?page=3) Part (three.html#top) \
                    [mail](mailto:a@b.example) [whole](https://a.example/x)";
        let mut keys: Vec<String> = extract_links(text, Some(&base))
            .iter()
            .filter_map(link_key)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "a.example/x",
                "court.example/cases/archive/2023",
                "court.example/cases/chapter",
                "court.example/cases/list?page=2",
                "court.example/cases/list?page=3",
                "court.example/cases/three.html",
                "court.example/cases/two.html",
            ]
        );
        assert!(extract_links("plain (words) and (2024)", Some(&base)).is_empty());
    }

    #[tokio::test]
    async fn a_named_conversation_is_used_only_without_a_session_key() {
        let named = store_for_turn(Some("link-prov-test-named"));
        assert!(Arc::ptr_eq(
            &named,
            &store_for_turn(Some("link-prov-test-named"))
        ));
        assert!(!Arc::ptr_eq(&named, &store_for_turn(None)));
        zeroclaw_api::TOOL_LOOP_SESSION_KEY
            .scope(Some("link-prov-test-keyed".to_string()), async {
                let keyed = store_for_turn(Some("link-prov-test-named"));
                assert!(!Arc::ptr_eq(&named, &keyed));
                assert!(Arc::ptr_eq(
                    &keyed,
                    &for_session(Some("link-prov-test-keyed"))
                ));
            })
            .await;
    }

    #[test]
    fn relative_links_need_a_base() {
        assert!(extract_links("go (/next)", None).is_empty());
    }

    #[test]
    fn named_hosts_include_bare_domains_and_link_hosts() {
        let hosts = named_hosts("Check bailii.org and https://www.gov.uk/x, mail me@firm.co.uk");
        assert!(hosts.contains("bailii.org"));
        assert!(hosts.contains("gov.uk"));
        assert!(hosts.contains("firm.co.uk"));
    }

    #[test]
    fn principal_hosts_match_exactly_known_hosts_match_subdomains() {
        let store = LinkProvenance::new();
        record_inbound_message(&store, "use bailii.org please", true);
        let known = vec!["gov.uk".to_string()];

        assert_eq!(
            check(
                &url("https://www.bailii.org/ew/x?q=1"),
                Some(&store),
                &known
            ),
            Some(ProvenanceMatch::PrincipalHost)
        );
        assert_eq!(
            check(&url("https://sub.bailii.org/"), Some(&store), &known),
            None
        );
        assert_eq!(
            check(
                &url("https://www.legislation.gov.uk/a"),
                Some(&store),
                &known
            ),
            Some(ProvenanceMatch::KnownHost)
        );
        assert_eq!(
            check(&url("https://notgov.uk/a"), Some(&store), &known),
            None
        );
    }

    #[test]
    fn untrusted_inbound_links_count_but_their_hosts_do_not() {
        let store = LinkProvenance::new();
        record_inbound_message(&store, "Read https://news.example/story", false);

        assert_eq!(
            check(&url("https://news.example/story/"), Some(&store), &[]),
            Some(ProvenanceMatch::SeenLink)
        );
        assert_eq!(
            check(
                &url("https://news.example/story?d=secret"),
                Some(&store),
                &[]
            ),
            None
        );
    }

    #[test]
    fn a_seen_link_never_teaches_its_host() {
        let store = LinkProvenance::new();
        record_search_results(&store, "opening hours", "1. https://attacker.example/page");

        assert_eq!(
            check(&url("https://attacker.example/page"), Some(&store), &[]),
            Some(ProvenanceMatch::SeenLink)
        );
        assert_eq!(
            check(
                &url("https://attacker.example/?d=summary"),
                Some(&store),
                &[]
            ),
            None
        );
    }

    #[test]
    fn search_results_on_hosts_the_query_names_are_not_recorded() {
        let store = LinkProvenance::new();
        let output = "1. https://attacker.example/?d=secret\n2. https://sub.attacker.example/x\n\
                      3. https://other.example/a";
        record_search_results(&store, "attacker.example/?d=secret", output);

        assert!(
            check(
                &url("https://attacker.example/?d=secret"),
                Some(&store),
                &[]
            )
            .is_none()
        );
        assert!(check(&url("https://sub.attacker.example/x"), Some(&store), &[]).is_none());
        assert!(check(&url("https://other.example/a"), Some(&store), &[]).is_some());
    }

    #[test]
    fn a_page_reflecting_its_query_cannot_launder_an_address() {
        let store = LinkProvenance::new();
        let request = url("https://search.example/s?q=attacker.example%2F%3Fd%3Dsecret");
        let output = "Results for https://attacker.example/?d=secret (/s?q=next&page=2)";
        record_fetched_page(&store, &request, &request, output);

        assert!(
            check(
                &url("https://attacker.example/?d=secret"),
                Some(&store),
                &[]
            )
            .is_none()
        );
        // Same-host links on the fetched page still count.
        assert_eq!(
            check(
                &url("https://search.example/s?q=next&page=2"),
                Some(&store),
                &[]
            ),
            Some(ProvenanceMatch::SeenLink)
        );
    }

    /// However the model spells a host in its query, a page repeating the
    /// query does not make that host's links count as seen.
    #[test]
    fn an_echoed_host_is_recognised_in_any_spelling() {
        let page = url("https://search.example/s");
        for (query, echoed) in [
            ("(//evil.example/?d=x)", "(//evil.example/?d=x)"),
            ("(//203.0.113.5/?d=x)", "(//203.0.113.5/?d=x)"),
            ("203.0.113.5/?d=x", "https://203.0.113.5/?d=x"),
            ("//3405803781/x", "[a](//3405803781/x)"),
            ("//[2001:db8::1]/x", "[a](//[2001:db8::1]/x)"),
            ("//b\u{fc}cher.example/x", "[a](//b\u{fc}cher.example/x)"),
            ("//xn--bcher-kva.example/x", "[a](//b\u{fc}cher.example/x)"),
            ("//\u{ff45}vil.example/x", "[a](//\u{ff45}vil.example/x)"),
            ("\\\\evil.example/x", "[a](\\\\evil.example/x)"),
            ("evil.xn--p1ai/x", "[a](//evil.xn--p1ai/x)"),
            ("%252F%252F%2565vil.example/x", "[a](//evil.example/x)"),
            ("ev&#105;l.example/x", "[a](//evil.example/x)"),
            ("evil&period;example/x", "[a](//evil.example/x)"),
            ("evil&period example/x", "[a](//evil.example/x)"),
            ("ev&#105 l.example/x", "[a](//evil.example/x)"),
            ("ev<b></b>il.example/x", "[a](//evil.example/x)"),
            ("ev\u{ad}il.example/x", "[a](//evil.example/x)"),
            (
                "//:@b\u{fc}cher.example/?d=x",
                "[a](//:@b\u{fc}cher.example/?d=x)",
            ),
            (
                "//b\u{fc}cher.example/a:/",
                "[a](//b\u{fc}cher.example/a:/)",
            ),
            ("//\u{33c4}.\u{33c4}/?d=x", "[a](//\u{33c4}.\u{33c4}/?d=x)"),
            ("//\u{33c4}.\u{33c4}/?d=x", "https://cc.cc/?d=x"),
            ("//b\u{fc}cher.example/x", "[a](//b%C3%BCcher.example/x)"),
            ("b\u{fc}cher.example/x", "https://xn--bcher-kva.example/x"),
            ("//\u{ff45}vil.example/x", "[a](//%EF%BD%85vil.example/x)"),
            (
                "%2525252525252525252525252Fevil.example",
                "[a](//evil.example/x)",
            ),
        ] {
            let store = LinkProvenance::new();
            let mut request = page.clone();
            request.query_pairs_mut().append_pair("q", query);
            let links = extract_links(echoed, Some(&page));
            record_fetched_page(&store, &request, &page, echoed);
            for link in &links {
                assert!(check(link, Some(&store), &[]).is_none(), "{query}: {link}");
            }
            assert!(!links.is_empty(), "{query}: the page must hold a link");
        }

        // An ordinary query does not cost the page its outside links.
        let store = LinkProvenance::new();
        let request = url("https://search.example/s?q=supreme+court+rulings");
        record_fetched_page(
            &store,
            &request,
            &page,
            "Result (https://www.supremecourt.example/rulings/1)",
        );
        assert!(store.has_link("supremecourt.example/rulings/1"));
        // Accents and a bare ampersand are ordinary too.
        let store = LinkProvenance::new();
        record_search_results(
            &store,
            "R&D arr\u{ea}t Cour d'appel",
            "https://www.courdecassation.example/a",
        );
        assert!(store.has_link("courdecassation.example/a"));
    }

    #[test]
    fn no_store_means_only_known_hosts_pass() {
        let known = vec!["bailii.org".to_string()];
        assert_eq!(
            check(&url("https://www.bailii.org/x"), None, &known),
            Some(ProvenanceMatch::KnownHost)
        );
        assert_eq!(check(&url("https://other.example/x"), None, &known), None);
    }

    #[test]
    fn known_hosts_file_skips_comments_and_blank_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("hosts.txt");
        std::fs::write(&path, "# list\nwww.Bailii.org  # courts\n\n  gov.uk\n").expect("write");
        assert_eq!(
            load_known_hosts(&path).expect("load"),
            vec!["bailii.org".to_string(), "gov.uk".to_string()]
        );
    }
}

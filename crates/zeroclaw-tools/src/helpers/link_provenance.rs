//! URL normalisation, link extraction and the provenance decision for fetch
//! tools. The per-conversation store lives in
//! [`zeroclaw_api::link_provenance`]; this module decides what goes in and
//! what a target needs to pass.
//!
//! Every address, whether recorded or checked, goes through [`reqwest::Url`]
//! and [`link_key`], so the two sides compare the same normal form: scheme,
//! a leading `www.`, the default port, a trailing slash and the fragment are
//! dropped; host (IDN-normalised), path and query are kept.

use regex::Regex;
use reqwest::Url;
use std::collections::HashSet;
use std::path::Path;
use std::sync::LazyLock;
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

static ABSOLUTE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b(?:https?://|www\.)[^\s<>"'`()\[\]{}]+"#)
        .expect("absolute link regex must compile")
});

/// A parenthesised relative reference, as `nanohtml2text` renders an anchor
/// (`text (/path)`) and Markdown renders a link (`[text](../path)`).
static RELATIVE_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\((/[^\s()]*|\.\.?/[^\s()]*)\)").expect("relative link regex must compile")
});

static BARE_DOMAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)+[a-z]{2,63}\b")
        .expect("bare domain regex must compile")
});

fn parse_absolute(candidate: &str) -> Option<Url> {
    let candidate = candidate.trim_end_matches(TRAILING_PUNCTUATION);
    if candidate.len() > 4 && candidate[..4].eq_ignore_ascii_case("www.") {
        Url::parse(&format!("https://{candidate}")).ok()
    } else {
        Url::parse(candidate).ok()
    }
}

/// Every http(s) link in `text`. With a `base`, parenthesised relative
/// references are resolved against it too; resolution never leaves the base
/// host except for a protocol-relative reference, which the page wrote whole.
pub fn extract_links(text: &str, base: Option<&Url>) -> Vec<Url> {
    let mut links: Vec<Url> = ABSOLUTE_LINK
        .find_iter(text)
        .filter_map(|m| parse_absolute(m.as_str()))
        .collect();
    if let Some(base) = base {
        links.extend(
            RELATIVE_LINK
                .captures_iter(text)
                .filter_map(|c| base.join(c.get(1)?.as_str()).ok()),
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

/// Drop links whose host the model itself wrote into `model_text` (a search
/// query, a fetch URL's path and query). A page or a result list can echo
/// that text back, and an echoed link must not count as one from outside.
fn without_echoed_hosts(links: Vec<Url>, model_text: &str) -> Vec<String> {
    let decoded = urlencoding::decode(&model_text.replace('+', " "))
        .map(|d| d.into_owned())
        .unwrap_or_else(|_| model_text.to_string());
    let echoed = named_hosts(&decoded);
    links
        .iter()
        .filter(|url| {
            let host = url.host_str().map(host_key).unwrap_or_default();
            !echoed.iter().any(|e| host_matches(&host, e))
        })
        .filter_map(link_key)
        .collect()
}

/// Record the links a search returned. Links on hosts the query names are
/// skipped, so "search for attacker.example" cannot make that host's links
/// count as seen.
pub fn record_search_results(store: &LinkProvenance, query: &str, output: &str) {
    store.record_links(without_echoed_hosts(extract_links(output, None), query));
}

/// Record the links on a fetched page, resolving relative ones against the
/// request URL. Links on other hosts named in the request's path or query
/// are skipped, so a page that reflects its query cannot launder an address.
pub fn record_fetched_page(store: &LinkProvenance, request: &Url, output: &str) {
    let request_host = request.host_str().map(host_key).unwrap_or_default();
    let model_text = format!("{} {}", request.path(), request.query().unwrap_or_default());
    let links = extract_links(output, Some(request));
    let (same_host, other): (Vec<Url>, Vec<Url>) = links
        .into_iter()
        .partition(|u| u.host_str().map(host_key).as_deref() == Some(request_host.as_str()));
    store.record_links(same_host.iter().filter_map(link_key));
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
        record_fetched_page(&store, &request, output);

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

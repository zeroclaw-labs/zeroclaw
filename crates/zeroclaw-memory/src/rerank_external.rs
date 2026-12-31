//! Client for an operator-configured rerank endpoint, used by the memory
//! injection path when `rerank_strategy = "external"`.
//!
//! The endpoint receives the recall query and the text of each candidate
//! memory, and answers with a relevance order. It speaks the `/v1/rerank`
//! shape that llama.cpp's `--reranking` server serves, which the Cohere- and
//! Jina-style APIs share: a request `{query, documents, top_n, model?}` and a
//! reply `{results: [{index, relevance_score}]}`.
//!
//! The client only orders. [`ExternalRerankSettings::rerank_pool`] runs the
//! whole external strategy over a recall pool and falls back to the local
//! order on any failure; nothing here logs memory text.
//!
//! Every call resolves the endpoint's host, checks the answer with the shared
//! network guard ([`zeroclaw_infra::net_guard::ResolvedDestination`]) and
//! dials only the addresses that passed, with redirects off. Cloud metadata
//! addresses are refused always; private and local ones only pass with
//! `allow_private_endpoint`. An address under one of the deployment's
//! `security.nat64_prefixes` is judged by the IPv4 destination it translates
//! to as well.
//!
//! An API key, when set, goes in the `Authorization` header: over `https`, or
//! over plain `http` to loopback only. A custom CA certificate is trusted in
//! addition to the default roots: the public roots and the operating system's
//! trust store.

use crate::rerank::{self, RerankConfig};
use crate::traits::MemoryEntry;
use std::collections::{BTreeSet, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use zeroclaw_infra::net_guard::{
    Nat64Prefix, PrivateNetworkAccess, ResolvedDestination, normalize_host, parse_nat64_prefixes,
};

/// A rerank call behind a trait object, so the HTTP client's deep future
/// stays out of the type of every turn future that awaits it.
type BoxedRerank<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<T, RerankFailure>> + Send + 'a>>;

/// Longest text sent for the query or for one candidate, in characters.
pub const MAX_RERANK_TEXT_CHARS: usize = 1_500;

/// Largest reply body accepted from the endpoint.
const MAX_RESPONSE_BYTES: usize = 1 << 20;

/// Largest CA certificate file read.
const MAX_CA_BYTES: u64 = 1 << 20;

/// The endpoint's API key. `Debug` never shows it.
#[derive(Clone, PartialEq, Eq)]
pub struct RerankApiKey(String);

impl RerankApiKey {
    /// `None` for a blank value.
    #[must_use]
    pub fn new(key: &str) -> Option<Self> {
        let key = key.trim();
        (!key.is_empty()).then(|| Self(key.to_string()))
    }
}

impl std::fmt::Debug for RerankApiKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[redacted]")
    }
}

/// Resolved settings for one rerank endpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct ExternalRerankSettings {
    /// Base URL, or the full URL of the rerank route.
    pub endpoint: String,
    /// Model name passed through in the request; empty omits it.
    pub model: String,
    /// Whole-request timeout, name resolution included.
    pub timeout: Duration,
    /// Most candidates sent per call.
    pub max_candidates: usize,
    /// Whether the endpoint may resolve to private, loopback or local
    /// addresses. Cloud metadata addresses are refused either way, including
    /// through a configured NAT64 translation.
    pub allow_private_endpoint: bool,
    /// The deployment's `security.nat64_prefixes`, parsed when the settings
    /// are built (see [`Self::parse_nat64_prefixes`]). `Err` means the
    /// configured list did not parse: every call is then refused, so a typo
    /// cannot quietly turn the translation check off.
    pub nat64_prefixes: Result<Vec<Nat64Prefix>, InvalidNat64Prefixes>,
    /// Keep only candidates the endpoint scores at or above this, in the
    /// endpoint's own units. `Some` also makes a failed call keep nothing
    /// instead of the local order. See `memory.external_rerank.min_score`.
    pub min_score: Option<f64>,
    /// Sent as a bearer token. See `memory.external_rerank.api_key`.
    pub api_key: Option<RerankApiKey>,
    /// PEM file of certificates to trust besides the default roots. See
    /// `memory.external_rerank.tls_ca_cert_path`.
    pub tls_ca_cert_path: Option<PathBuf>,
}

/// What the external stage did for one turn.
#[derive(Debug, Clone, Default)]
pub struct ExternalRerankOutcome {
    /// The candidates to inject, most relevant first, trimmed to the final
    /// limit.
    pub entries: Vec<MemoryEntry>,
    /// The endpoint's score for each kept entry it scored, by entry key.
    pub scores: Vec<(String, f64)>,
    /// Prepared candidates the score floor left out: scored below it, left
    /// out of the reply, or past the most the endpoint is sent.
    pub below_floor: usize,
    /// Why the call failed, when it did.
    pub failure: Option<RerankFailure>,
}

/// The configured `security.nat64_prefixes` list did not parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidNat64Prefixes;

/// Why a rerank call produced no usable order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RerankFailure {
    /// The request did not complete within the timeout.
    Timeout,
    /// The request could not be sent or the reply not read.
    Transport,
    /// The endpoint answered with a non-success status.
    Status(u16),
    /// The reply was not the expected shape, or was too large.
    Malformed,
    /// The reply named a candidate index out of range, or one twice.
    InvalidIndex,
    /// The network guard refused the endpoint's address, so nothing was sent.
    Refused,
    /// The configured CA certificate file could not be read or used.
    CaCertificate,
    /// The request would have gone in plain `http` although it needs TLS: an
    /// API key would have crossed the network, or a CA certificate is
    /// configured. Nothing was sent.
    InsecureTransport,
}

impl RerankFailure {
    /// Stable reason label for logs and records.
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Status(_) => "status",
            Self::Malformed => "malformed",
            Self::InvalidIndex => "invalid_index",
            Self::Refused => "refused",
            Self::CaCertificate => "ca_certificate",
            Self::InsecureTransport => "insecure_transport",
        }
    }
}

impl ExternalRerankSettings {
    /// Parse the deployment's `security.nat64_prefixes` for
    /// [`Self::nat64_prefixes`]. One bad entry rejects the whole list, as the
    /// other egress paths do; the rejection is logged with the entries the
    /// operator has to fix.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidNat64Prefixes`] when any configured entry is not an
    /// RFC 6052 prefix.
    pub fn parse_nat64_prefixes(
        configured: &[String],
    ) -> Result<Vec<Nat64Prefix>, InvalidNat64Prefixes> {
        parse_nat64_prefixes(configured, "security.nat64_prefixes").map_err(|error| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_category(::zeroclaw_log::EventCategory::Memory)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({ "error": error.to_string() })),
                "memory external rerank refuses every call: security.nat64_prefixes did not parse"
            );
            InvalidNat64Prefixes
        })
    }

    /// The URL the request goes to. An endpoint whose path already ends in
    /// `/rerank` is used as given; one with another explicit path gets
    /// `/rerank` appended; a bare origin gets `/v1/rerank`. Only the path
    /// changes, so a query string stays where it was.
    #[must_use]
    pub fn rerank_url(&self) -> String {
        let endpoint = self.endpoint.trim();
        let Ok(mut url) = reqwest::Url::parse(endpoint) else {
            // Config validation rejects this; the request then fails as a
            // transport error and the local order is kept.
            return endpoint.to_string();
        };
        let path = url.path().trim_end_matches('/').to_string();
        let route = if path.ends_with("/rerank") {
            path
        } else if path.is_empty() {
            "/v1/rerank".to_string()
        } else {
            format!("{path}/rerank")
        };
        url.set_path(&route);
        url.to_string()
    }

    /// The external strategy over a recall pool: prepare it as
    /// [`rerank::run`] does (floor included), send the head to the endpoint,
    /// and select from the returned order. Without [`Self::min_score`], any
    /// failure keeps the prepared order, which is what the `none` strategy
    /// returns. With it, only candidates scored at or above the floor are
    /// kept, and a failure keeps nothing. The record names the reason and the
    /// candidate count, never memory text.
    pub async fn rerank_pool(
        &self,
        pool: Vec<MemoryEntry>,
        config: &RerankConfig,
        is_eligible: impl Fn(&MemoryEntry) -> bool,
        query: &str,
        turn_id: &str,
    ) -> ExternalRerankOutcome {
        let prepared = rerank::prepare_for_external(pool, config, is_eligible);
        if prepared.is_empty() {
            return ExternalRerankOutcome::default();
        }
        // Without a floor there is nothing to order with fewer than two
        // candidates, and the strategy runs only once the pool reaches the
        // configured threshold, as `run` does. With a floor every candidate
        // needs a score before it may be kept.
        if self.min_score.is_none() && (prepared.len() < 2 || prepared.len() < config.threshold) {
            return ExternalRerankOutcome {
                entries: rerank::finish(prepared, config),
                ..ExternalRerankOutcome::default()
            };
        }
        let sent = prepared
            .len()
            .min(self.max_candidates)
            .min(rerank::bounded_pool_cap(
                config.final_limit,
                config.candidate_pool_cap,
            ));
        let documents: Vec<&str> = prepared[..sent]
            .iter()
            .map(|entry| entry.content.as_str())
            .collect();

        let head_keys: Vec<String> = prepared[..sent]
            .iter()
            .map(|entry| entry.key.clone())
            .collect();

        let started = Instant::now();
        // The HTTP client's future is deep; behind a trait object it does not
        // add its depth to every turn future that awaits this one, which
        // would otherwise push callers such as the gateway over the
        // compiler's recursion limit when it checks `Send`.
        let call: BoxedRerank<'_, Vec<(usize, f64)>> = Box::pin(self.rerank(query, &documents));
        match call.await {
            Ok(scored) => {
                let outcome = match self.min_score {
                    None => {
                        let order: Vec<usize> = scored.iter().map(|(index, _)| *index).collect();
                        let entries = rerank::finish(
                            rerank::apply_external_order(prepared, sent, &order),
                            config,
                        );
                        ExternalRerankOutcome {
                            scores: kept_scores(&entries, &head_keys, &scored),
                            entries,
                            ..ExternalRerankOutcome::default()
                        }
                    }
                    Some(min_score) => keep_at_or_above(prepared, &scored, min_score, config),
                };
                ::zeroclaw_log::record!(
                    DEBUG,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Memory)
                        .with_outcome(::zeroclaw_log::EventOutcome::Success)
                        .with_attrs(::serde_json::json!({
                            "candidates": sent,
                            "ranked": scored.len(),
                            "below_floor": outcome.below_floor,
                            "elapsed_ms": started.elapsed().as_millis(),
                            "turn_id": turn_id,
                        })),
                    "memory external rerank applied"
                );
                outcome
            }
            Err(failure) => {
                let status = match failure {
                    RerankFailure::Status(code) => Some(code),
                    _ => None,
                };
                let attrs = ::serde_json::json!({
                    "reason": failure.reason(),
                    "status": status,
                    "candidates": sent,
                    "elapsed_ms": started.elapsed().as_millis(),
                    "turn_id": turn_id,
                });
                let event =
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_category(::zeroclaw_log::EventCategory::Memory)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(attrs);
                if self.min_score.is_some() {
                    ::zeroclaw_log::record!(
                        WARN,
                        event,
                        "memory external rerank failed; kept nothing because min_score is set"
                    );
                    ExternalRerankOutcome {
                        below_floor: prepared.len(),
                        failure: Some(failure),
                        ..ExternalRerankOutcome::default()
                    }
                } else {
                    ::zeroclaw_log::record!(
                        WARN,
                        event,
                        "memory external rerank failed; kept the local order"
                    );
                    ExternalRerankOutcome {
                        entries: rerank::finish(prepared, config),
                        failure: Some(failure),
                        ..ExternalRerankOutcome::default()
                    }
                }
            }
        }
    }

    /// Ask the endpoint to score `documents` for `query`. Returns positions
    /// into `documents` with the endpoint's score, most relevant first. The
    /// caller sends at most `max_candidates` documents; this method does not
    /// trim them.
    pub async fn rerank(
        &self,
        query: &str,
        documents: &[&str],
    ) -> Result<Vec<(usize, f64)>, RerankFailure> {
        if documents.is_empty() {
            return Ok(Vec::new());
        }
        let mut body = serde_json::json!({
            "query": clip(query),
            "documents": documents.iter().map(|doc| clip(doc)).collect::<Vec<_>>(),
            "top_n": documents.len(),
        });
        if !self.model.trim().is_empty() {
            body["model"] = serde_json::Value::String(self.model.trim().to_string());
        }

        let deadline = Instant::now() + self.timeout;
        let mut url =
            reqwest::Url::parse(&self.rerank_url()).map_err(|_| RerankFailure::Refused)?;
        let client = self
            .pinned_client(&mut url, deadline, &LAST_HTTPS_CLIENT)
            .await?;
        let mut request = client
            .post(url)
            .timeout(deadline.saturating_duration_since(Instant::now()))
            .json(&body);
        if let Some(key) = &self.api_key {
            // `bearer_auth` marks the header as sensitive.
            request = request.bearer_auth(&key.0);
        }
        let mut response = request.send().await.map_err(classify_error)?;
        let status = response.status();
        if !status.is_success() {
            return Err(RerankFailure::Status(status.as_u16()));
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_RESPONSE_BYTES as u64)
        {
            return Err(RerankFailure::Malformed);
        }
        // Read in chunks so a reply without a length, or with a false one,
        // is refused before it grows past the cap.
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(classify_error)? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(RerankFailure::Malformed);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_scores(&bytes, documents.len())
    }

    /// A client that can reach only the endpoint's checked addresses: the
    /// host is resolved once, the answer goes through the network guard, and
    /// the client dials exactly those addresses, with no proxy (which would
    /// resolve the host again) and no redirects. `url` is rewritten to the
    /// host spelling the guard checked, so the pinned addresses apply to it.
    async fn pinned_client(
        &self,
        url: &mut reqwest::Url,
        deadline: Instant,
        last_https: &LastClient,
    ) -> Result<reqwest::Client, RerankFailure> {
        // A list that did not parse refuses before anything is resolved.
        let nat64_prefixes = self
            .nat64_prefixes
            .as_deref()
            .map_err(|_| RerankFailure::Refused)?;
        let host = url.host_str().ok_or(RerankFailure::Refused)?.to_string();
        let port = url.port_or_known_default().ok_or(RerankFailure::Refused)?;
        let bare_host = host.trim_start_matches('[').trim_end_matches(']');
        let literal = bare_host.parse::<IpAddr>().ok();
        let addresses: Vec<SocketAddr> = match literal {
            Some(ip) => vec![SocketAddr::new(ip, port)],
            None => {
                // Resolve the spelling the guard checks below, so the lookup,
                // the check and the request all name one host.
                let checked = normalize_host(bare_host).map_err(|_| RerankFailure::Refused)?;
                tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    tokio::net::lookup_host((checked.as_str(), port)),
                )
                .await
                .map_err(|_| RerankFailure::Timeout)?
                .map_err(|_| RerankFailure::Transport)?
                .collect()
            }
        };
        let access = if self.allow_private_endpoint {
            PrivateNetworkAccess::Allow
        } else {
            PrivateNetworkAccess::Deny
        };
        let destination = ResolvedDestination::new(&host, port, addresses, access, nat64_prefixes)
            .map_err(|_| RerankFailure::Refused)?;
        // Checked against the addresses that will be dialled, not the name.
        if url.scheme() == "http"
            && self.api_key.is_some()
            && !destination
                .addresses()
                .iter()
                .all(|address| address.ip().to_canonical().is_loopback())
        {
            return Err(RerankFailure::InsecureTransport);
        }
        // With redirects off, an `http` endpoint never uses TLS, so it does not
        // need the system's certificates.
        let tls = url.scheme() != "http";
        // Loading the config only warns about this, so it is checked here too.
        if !tls && self.tls_ca_cert_path.is_some() {
            return Err(RerankFailure::InsecureTransport);
        }
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .tls_built_in_root_certs(tls)
            // Only the client's setup is reused, never a connection.
            .pool_max_idle_per_host(0);
        if literal.is_none() {
            // The guard's spelling drops a trailing dot. A request that kept
            // `rank.example.` would miss the `rank.example` override below and
            // be resolved again, unchecked.
            url.set_host(Some(destination.host()))
                .map_err(|_| RerankFailure::Refused)?;
            if url.host_str() != Some(destination.host()) {
                return Err(RerankFailure::Refused);
            }
            builder = builder.resolve_to_addrs(destination.host(), destination.addresses());
        }
        if !tls {
            return builder.build().map_err(|_| RerankFailure::Transport);
        }
        // Read on every call, so a changed or removed file takes effect.
        let ca = match &self.tls_ca_cert_path {
            Some(path) => Some(
                tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    read_ca(path),
                )
                .await
                .map_err(|_| RerankFailure::Timeout)??,
            ),
            None => None,
        };
        let pinned_to = PinnedTo {
            host: literal.is_none().then(|| destination.host().to_string()),
            addresses: destination.addresses().iter().copied().collect(),
            ca: ca.clone(),
        };
        reuse_or_build(last_https, pinned_to, || {
            let Some(pem) = &ca else {
                return builder.build().map_err(|_| RerankFailure::Transport);
            };
            // No falling back to the default roots alone.
            let certificates = reqwest::Certificate::from_pem_bundle(pem)
                .ok()
                .filter(|certificates| !certificates.is_empty())
                .ok_or(RerankFailure::CaCertificate)?;
            certificates
                .into_iter()
                .fold(builder, reqwest::ClientBuilder::add_root_certificate)
                .build()
                .map_err(|_| RerankFailure::CaCertificate)
        })
    }
}

/// The bytes of a CA file, which must be an absolute path to a regular file.
async fn read_ca(path: &Path) -> Result<Vec<u8>, RerankFailure> {
    use tokio::io::AsyncReadExt;
    let unreadable = |_| RerankFailure::CaCertificate;
    // Loading the config only warns about a relative path, which would be read
    // from whatever directory the process runs in.
    if !path.is_absolute() {
        return Err(RerankFailure::CaCertificate);
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    // Opening a pipe would otherwise wait for a writer, past any deadline.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options.open(path).await.map_err(unreadable)?;
    // Checked on the opened handle, so the path cannot change in between.
    if !file.metadata().await.map_err(unreadable)?.is_file() {
        return Err(RerankFailure::CaCertificate);
    }
    let mut pem = Vec::new();
    file.take(MAX_CA_BYTES + 1)
        .read_to_end(&mut pem)
        .await
        .map_err(unreadable)?;
    if pem.len() as u64 > MAX_CA_BYTES {
        return Err(RerankFailure::CaCertificate);
    }
    Ok(pem)
}

/// What a client is pinned to. The guard still checks the addresses on every
/// call; a client is reused only for exactly the addresses that passed.
#[derive(PartialEq)]
struct PinnedTo {
    host: Option<String>,
    addresses: BTreeSet<SocketAddr>,
    /// Contents of the CA file the client trusts.
    ca: Option<Vec<u8>>,
}

type LastClient = Mutex<Option<(PinnedTo, reqwest::Client)>>;

/// The last client built for an `https` endpoint. Building one loads the
/// system's certificates, which takes more than 150 ms on macOS, out of the
/// request's own timeout.
static LAST_HTTPS_CLIENT: LastClient = Mutex::new(None);

/// The last client if it is pinned to the same place, or a new one. The lock is
/// not held while building, so a slow build never holds up another call.
fn reuse_or_build(
    last: &LastClient,
    pinned_to: PinnedTo,
    build: impl FnOnce() -> Result<reqwest::Client, RerankFailure>,
) -> Result<reqwest::Client, RerankFailure> {
    let lock = || {
        last.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    if let Some((same, client)) = lock().as_ref()
        && *same == pinned_to
    {
        return Ok(client.clone());
    }
    let client = build()?;
    *lock() = Some((pinned_to, client.clone()));
    Ok(client)
}

/// The endpoint's score for each kept entry it scored, by key. `head_keys`
/// are the keys of the candidates sent, in the order sent.
fn kept_scores(
    entries: &[MemoryEntry],
    head_keys: &[String],
    scored: &[(usize, f64)],
) -> Vec<(String, f64)> {
    entries
        .iter()
        .filter_map(|entry| {
            scored
                .iter()
                .find(|(index, _)| head_keys.get(*index) == Some(&entry.key))
                .map(|(_, score)| (entry.key.clone(), *score))
        })
        .collect()
}

/// Keep the candidates scored at or above `min_score`, most relevant first,
/// trimmed to the final limit. `scored` is sorted by score, highest first.
/// Candidates without a score cannot pass the floor.
fn keep_at_or_above(
    prepared: Vec<MemoryEntry>,
    scored: &[(usize, f64)],
    min_score: f64,
    config: &RerankConfig,
) -> ExternalRerankOutcome {
    let total = prepared.len();
    let mut slots: Vec<Option<MemoryEntry>> = prepared.into_iter().map(Some).collect();
    let mut entries = Vec::new();
    let mut scores = Vec::new();
    for &(index, score) in scored {
        if score < min_score {
            break;
        }
        if let Some(entry) = slots.get_mut(index).and_then(Option::take) {
            scores.push((entry.key.clone(), score));
            entries.push(entry);
        }
    }
    let below_floor = total - entries.len();
    let entries = rerank::finish(entries, config);
    scores.truncate(entries.len());
    ExternalRerankOutcome {
        entries,
        scores,
        below_floor,
        failure: None,
    }
}

fn classify_error(error: reqwest::Error) -> RerankFailure {
    if error.is_timeout() {
        RerankFailure::Timeout
    } else {
        RerankFailure::Transport
    }
}

fn clip(text: &str) -> &str {
    // `char_indices` yields only character boundaries, so the checked slice
    // always succeeds; falling back to the whole text keeps it panic-free.
    match text.char_indices().nth(MAX_RERANK_TEXT_CHARS) {
        Some((byte_index, _)) => text.get(..byte_index).unwrap_or(text),
        None => text,
    }
}

/// Read a rerank reply into positions with their scores, most relevant
/// first. Every index must be below `sent` and appear once, and every score
/// must be a finite number; otherwise the whole reply is refused. Ties keep
/// the reply's order.
pub fn parse_scores(body: &[u8], sent: usize) -> Result<Vec<(usize, f64)>, RerankFailure> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| RerankFailure::Malformed)?;
    let results = value
        .get("results")
        .and_then(serde_json::Value::as_array)
        .ok_or(RerankFailure::Malformed)?;

    let mut scored: Vec<(usize, f64)> = Vec::with_capacity(results.len());
    let mut seen: HashSet<usize> = HashSet::with_capacity(results.len());
    for result in results {
        let index = result
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .ok_or(RerankFailure::Malformed)?;
        let score = result
            .get("relevance_score")
            .and_then(serde_json::Value::as_f64)
            .filter(|score| score.is_finite())
            .ok_or(RerankFailure::Malformed)?;
        let index = usize::try_from(index).map_err(|_| RerankFailure::InvalidIndex)?;
        if index >= sent || !seen.insert(index) {
            return Err(RerankFailure::InvalidIndex);
        }
        scored.push((index, score));
    }

    scored.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(scored)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(endpoint: &str) -> ExternalRerankSettings {
        ExternalRerankSettings {
            endpoint: endpoint.into(),
            model: String::new(),
            timeout: Duration::from_millis(500),
            max_candidates: 16,
            // The mock servers below listen on loopback.
            allow_private_endpoint: true,
            nat64_prefixes: Ok(Vec::new()),
            min_score: None,
            api_key: None,
            tls_ca_cert_path: None,
        }
    }

    /// The positions of a reply, without their scores.
    fn order(reply: Result<Vec<(usize, f64)>, RerankFailure>) -> Result<Vec<usize>, RerankFailure> {
        reply.map(|scored| scored.into_iter().map(|(index, _)| index).collect())
    }

    /// The network-specific prefix the guard's own documentation uses.
    const NAT64_PREFIX: &str = "2001:67c:2b0:db32:0:1::/96";

    fn with_nat64(endpoint: &str, prefixes: &[&str]) -> ExternalRerankSettings {
        let configured: Vec<String> = prefixes.iter().map(ToString::to_string).collect();
        ExternalRerankSettings {
            nat64_prefixes: ExternalRerankSettings::parse_nat64_prefixes(&configured),
            ..settings(endpoint)
        }
    }

    /// What the guard decides for the endpoint, without sending anything.
    async fn guard(settings: &ExternalRerankSettings) -> Result<(), RerankFailure> {
        let mut url = reqwest::Url::parse(&settings.rerank_url()).unwrap();
        settings
            .pinned_client(
                &mut url,
                Instant::now() + Duration::from_secs(5),
                &LastClient::default(),
            )
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn a_configured_nat64_prefix_refuses_translated_metadata() {
        // Under the prefix this address translates to 169.254.169.254.
        let endpoint = "http://[2001:67c:2b0:db32:0:1:a9fe:a9fe]:8098";
        // Without the prefix it reads as a global address and passes.
        let unconfigured = ExternalRerankSettings {
            allow_private_endpoint: false,
            ..settings(endpoint)
        };
        assert_eq!(guard(&unconfigured).await, Ok(()));
        for allow_private_endpoint in [false, true] {
            let configured = ExternalRerankSettings {
                allow_private_endpoint,
                ..with_nat64(endpoint, &[NAT64_PREFIX])
            };
            assert_eq!(
                guard(&configured).await,
                Err(RerankFailure::Refused),
                "allow_private_endpoint = {allow_private_endpoint}"
            );
        }
    }

    #[tokio::test]
    async fn a_configured_nat64_prefix_refuses_a_translated_private_address() {
        // Under the prefix this address translates to 192.168.1.5.
        let endpoint = "http://[2001:67c:2b0:db32:0:1:c0a8:105]:8098";
        let unconfigured = ExternalRerankSettings {
            allow_private_endpoint: false,
            ..settings(endpoint)
        };
        assert_eq!(guard(&unconfigured).await, Ok(()));
        let configured = ExternalRerankSettings {
            allow_private_endpoint: false,
            ..with_nat64(endpoint, &[NAT64_PREFIX])
        };
        assert_eq!(guard(&configured).await, Err(RerankFailure::Refused));
    }

    #[tokio::test]
    async fn configured_nat64_prefixes_keep_the_private_opt_in() {
        let endpoint = "http://127.0.0.1:1";
        assert_eq!(guard(&with_nat64(endpoint, &[NAT64_PREFIX])).await, Ok(()));
        let denied = ExternalRerankSettings {
            allow_private_endpoint: false,
            ..with_nat64(endpoint, &[NAT64_PREFIX])
        };
        assert_eq!(guard(&denied).await, Err(RerankFailure::Refused));
    }

    #[tokio::test]
    async fn a_malformed_nat64_list_refuses_every_call() {
        let settings = with_nat64("http://127.0.0.1:1", &[NAT64_PREFIX, "not-a-prefix"]);
        assert_eq!(settings.nat64_prefixes, Err(InvalidNat64Prefixes));
        assert_eq!(
            settings.rerank("query", &["one", "two"]).await,
            Err(RerankFailure::Refused)
        );
    }

    #[tokio::test]
    async fn a_metadata_address_is_refused_before_anything_is_sent() {
        for endpoint in [
            "http://169.254.169.254",
            "http://169.254.169.254:8080/latest",
            "http://[fd00:ec2::254]",
            "http://100.100.100.200",
        ] {
            // The private opt-in never reaches metadata addresses.
            let result = settings(endpoint).rerank("query", &["one", "two"]).await;
            assert_eq!(result, Err(RerankFailure::Refused), "{endpoint}");
        }
    }

    #[tokio::test]
    async fn a_private_address_needs_the_opt_in() {
        // Port 1 on loopback has no listener: a request that got past the
        // guard would fail as a transport error, not as refused.
        for endpoint in ["http://127.0.0.1:1", "http://[::1]:1", "http://localhost:1"] {
            let mut denied = settings(endpoint);
            denied.allow_private_endpoint = false;
            assert_eq!(
                denied.rerank("query", &["one", "two"]).await,
                Err(RerankFailure::Refused),
                "{endpoint}"
            );
        }
        // Windows can take longer than the request timeout to report the
        // refused loopback connection, so the failure may surface as Timeout.
        // Either outcome shows the request got past the guard.
        let outcome = settings("http://127.0.0.1:1")
            .rerank("query", &["one", "two"])
            .await;
        assert!(
            matches!(
                outcome,
                Err(RerankFailure::Transport | RerankFailure::Timeout)
            ),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_trailing_dot_host_is_sent_as_the_checked_spelling() {
        // The guard drops the dot; the request must name the same host, or
        // the pinned addresses would not apply and the host would be
        // resolved again unchecked.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let read = stream.read(&mut request).unwrap_or(0);
            let head = String::from_utf8_lossy(&request[..read]).to_ascii_lowercase();
            let host = head
                .lines()
                .find_map(|line| line.strip_prefix("host:"))
                .map(|value| value.trim().to_string());
            let body = br#"{"results":[{"index":1,"relevance_score":0.9},{"index":0,"relevance_score":0.1}]}"#;
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            );
            let _ = stream.write_all(body);
            host
        });
        let result = settings(&format!("http://localhost.:{port}"))
            .rerank("query", &["one", "two"])
            .await;
        assert_eq!(order(result), Ok(vec![1, 0]));
        assert_eq!(
            server.join().unwrap().as_deref(),
            Some(format!("localhost:{port}").as_str())
        );
    }

    #[test]
    fn a_client_is_reused_only_for_the_same_checked_addresses() {
        let last = LastClient::default();
        let builds = std::cell::Cell::new(0);
        let get = |host: Option<&str>, addresses: &[&str]| {
            let pinned_to = PinnedTo {
                host: host.map(str::to_string),
                addresses: addresses.iter().map(|a| a.parse().unwrap()).collect(),
                ca: None,
            };
            reuse_or_build(&last, pinned_to, || {
                // Building must not hold the lock.
                assert!(last.try_lock().is_ok());
                builds.set(builds.get() + 1);
                Ok(reqwest::Client::builder()
                    .tls_built_in_root_certs(false)
                    .build()
                    .unwrap())
            })
            .unwrap();
            builds.get()
        };
        let (a, b) = ("192.0.2.1:443", "192.0.2.2:443");
        assert_eq!(get(Some("rank.example"), &[a, b]), 1);
        assert_eq!(
            get(Some("rank.example"), &[b, a]),
            1,
            "order is not a change"
        );
        assert_eq!(get(Some("rank.example"), &[a]), 2, "other addresses");
        assert_eq!(get(Some("other.example"), &[a]), 3, "another host");
        assert_eq!(get(None, &[a]), 4, "an address instead of a host");
        assert_eq!(get(None, &["192.0.2.1:8443"]), 5, "another port");
    }

    #[tokio::test]
    async fn only_https_clients_are_kept() {
        for (endpoint, kept) in [("http://127.0.0.1:9", false), ("https://127.0.0.1:9", true)] {
            // A cache of its own: other tests fill the shared one.
            let last = LastClient::default();
            let settings = settings(endpoint);
            let mut url = reqwest::Url::parse(&settings.rerank_url()).unwrap();
            settings
                .pinned_client(&mut url, Instant::now() + Duration::from_secs(5), &last)
                .await
                .expect("the address is allowed");
            assert_eq!(last.lock().unwrap().is_some(), kept, "{endpoint}");
        }
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(
                b"HTTP/1.1 307 Temporary Redirect\r\nlocation: http://169.254.169.254/\r\ncontent-length: 0\r\n\r\n",
            );
        });
        let result = settings(&format!("http://{address}"))
            .rerank("query", &["one", "two"])
            .await;
        assert_eq!(result, Err(RerankFailure::Status(307)));
        server.join().unwrap();
    }

    #[test]
    fn a_bare_origin_gets_the_v1_route() {
        assert_eq!(
            settings("http://127.0.0.1:8098").rerank_url(),
            "http://127.0.0.1:8098/v1/rerank"
        );
        assert_eq!(
            settings("http://127.0.0.1:8098/").rerank_url(),
            "http://127.0.0.1:8098/v1/rerank"
        );
    }

    #[test]
    fn an_explicit_path_gets_rerank_appended_and_a_full_route_is_kept() {
        assert_eq!(
            settings("https://rerank.example.com/api/v2").rerank_url(),
            "https://rerank.example.com/api/v2/rerank"
        );
        assert_eq!(
            settings("http://127.0.0.1:8098/v1/rerank").rerank_url(),
            "http://127.0.0.1:8098/v1/rerank"
        );
    }

    #[test]
    fn a_query_string_stays_after_the_route() {
        assert_eq!(
            settings("https://rank.example/api?tenant=blue").rerank_url(),
            "https://rank.example/api/rerank?tenant=blue"
        );
        assert_eq!(
            settings("https://rank.example/?tenant=blue").rerank_url(),
            "https://rank.example/v1/rerank?tenant=blue"
        );
        assert_eq!(
            settings("https://rank.example/v1/rerank/?tenant=blue").rerank_url(),
            "https://rank.example/v1/rerank?tenant=blue"
        );
    }

    #[tokio::test]
    async fn a_reply_over_the_cap_without_a_length_is_refused() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let _ = stream.read(&mut request);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n",
            );
            let chunk = vec![b' '; 64 * 1024];
            for _ in 0..(MAX_RESPONSE_BYTES / chunk.len() + 2) {
                let header = format!("{:x}\r\n", chunk.len());
                if stream.write_all(header.as_bytes()).is_err()
                    || stream.write_all(&chunk).is_err()
                    || stream.write_all(b"\r\n").is_err()
                {
                    return;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n");
        });

        let result = settings(&format!("http://{address}"))
            .rerank("query", &["one", "two"])
            .await;
        assert_eq!(result, Err(RerankFailure::Malformed));
        server.join().unwrap();
    }

    #[test]
    fn a_reply_is_ordered_by_score_whatever_its_own_order() {
        let body = br#"{"results":[{"index":0,"relevance_score":0.1},{"index":2,"relevance_score":0.9},{"index":1,"relevance_score":0.5}]}"#;
        assert_eq!(order(parse_scores(body, 3)), Ok(vec![2, 1, 0]));
    }

    #[test]
    fn a_partial_reply_is_accepted() {
        let body = br#"{"results":[{"index":3,"relevance_score":2.5}]}"#;
        assert_eq!(order(parse_scores(body, 4)), Ok(vec![3]));
    }

    #[test]
    fn ties_keep_the_reply_order() {
        let body =
            br#"{"results":[{"index":1,"relevance_score":0.5},{"index":0,"relevance_score":0.5}]}"#;
        assert_eq!(order(parse_scores(body, 2)), Ok(vec![1, 0]));
    }

    #[test]
    fn an_out_of_range_or_repeated_index_refuses_the_reply() {
        let out_of_range =
            br#"{"results":[{"index":0,"relevance_score":0.2},{"index":5,"relevance_score":0.9}]}"#;
        assert_eq!(
            order(parse_scores(out_of_range, 3)),
            Err(RerankFailure::InvalidIndex)
        );
        let repeated =
            br#"{"results":[{"index":1,"relevance_score":0.2},{"index":1,"relevance_score":0.9}]}"#;
        assert_eq!(
            order(parse_scores(repeated, 3)),
            Err(RerankFailure::InvalidIndex)
        );
    }

    #[test]
    fn a_wrong_shape_refuses_the_reply() {
        for body in [
            &b"not json"[..],
            br#"{"data":[]}"#,
            br#"{"results":[{"index":"0","relevance_score":0.2}]}"#,
            br#"{"results":[{"index":0}]}"#,
            br#"{"results":[{"index":-1,"relevance_score":0.2}]}"#,
            br#"{"results":[{"index":0,"relevance_score":"high"}]}"#,
        ] {
            assert_eq!(
                order(parse_scores(body, 3)),
                Err(RerankFailure::Malformed),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    fn candidate(key: &str) -> MemoryEntry {
        MemoryEntry {
            principal_id: None,
            id: key.into(),
            key: key.into(),
            content: format!("{key} text"),
            category: crate::traits::MemoryCategory::Daily,
            timestamp: chrono::Utc::now().to_rfc3339(),
            session_id: None,
            score: Some(0.9),
            namespace: "default".into(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: None,
            agent_id: None,
        }
    }

    fn final_limit(limit: usize) -> RerankConfig {
        RerankConfig {
            strategy: rerank::RerankStrategy::External,
            threshold: 2,
            importance_weight: 0.0,
            recency_weight: 0.0,
            min_relevance_score: 0.0,
            final_limit: limit,
            candidate_pool_cap: 64,
        }
    }

    #[test]
    fn the_floor_keeps_scored_candidates_at_or_above_it_in_score_order() {
        let prepared = ["a", "b", "c", "d", "unsent"].map(candidate).to_vec();
        let scored = [(2, 3.0), (0, -4.0), (3, -4.5), (1, -8.0)];
        let outcome = keep_at_or_above(prepared, &scored, -4.0, &final_limit(10));

        let keys: Vec<&str> = outcome.entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, vec!["c", "a"]);
        assert_eq!(
            outcome.scores,
            vec![("c".to_string(), 3.0), ("a".to_string(), -4.0)]
        );
        // b and d scored below; the unsent candidate has no score.
        assert_eq!(outcome.below_floor, 3);
        assert_eq!(outcome.failure, None);
    }

    #[test]
    fn the_floor_result_is_trimmed_to_the_final_limit() {
        let prepared = ["a", "b", "c"].map(candidate).to_vec();
        let scored = [(1, 5.0), (2, 4.0), (0, 3.0)];
        let outcome = keep_at_or_above(prepared, &scored, -4.0, &final_limit(2));

        let keys: Vec<&str> = outcome.entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, vec!["b", "c"]);
        assert_eq!(outcome.scores.len(), 2);
        assert_eq!(outcome.below_floor, 0);
    }

    #[test]
    fn kept_scores_name_each_kept_entry_by_key() {
        let entries = ["b", "a"].map(candidate).to_vec();
        let head = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            kept_scores(&entries, &head, &[(1, 0.7), (0, 0.2)]),
            vec![("b".to_string(), 0.7), ("a".to_string(), 0.2)]
        );
    }

    #[test]
    fn long_text_is_clipped_on_a_character_boundary() {
        let long = "é".repeat(MAX_RERANK_TEXT_CHARS + 10);
        let clipped = clip(&long);
        assert_eq!(clipped.chars().count(), MAX_RERANK_TEXT_CHARS);
        assert_eq!(clip("short"), "short");
    }

    #[test]
    fn failure_reasons_are_stable_labels() {
        assert_eq!(RerankFailure::Timeout.reason(), "timeout");
        assert_eq!(RerankFailure::Status(503).reason(), "status");
        assert_eq!(RerankFailure::InvalidIndex.reason(), "invalid_index");
        assert_eq!(RerankFailure::Refused.reason(), "refused");
    }

    const KEY: &str = "sk-test-not-a-real-key";
    const REPLY: &str =
        r#"{"results":[{"index":1,"relevance_score":0.9},{"index":0,"relevance_score":0.1}]}"#;

    fn with_key(endpoint: &str) -> ExternalRerankSettings {
        ExternalRerankSettings {
            api_key: RerankApiKey::new(KEY),
            ..settings(endpoint)
        }
    }

    fn http_reply() -> String {
        format!(
            "HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{REPLY}",
            REPLY.len()
        )
    }

    /// Accepts one plain request and returns its head.
    fn plain_server() -> (u16, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 8192];
            let read = stream.read(&mut request).unwrap_or(0);
            let _ = stream.write_all(http_reply().as_bytes());
            String::from_utf8_lossy(&request[..read]).to_ascii_lowercase()
        });
        (port, server)
    }

    #[tokio::test]
    async fn the_key_is_sent_only_when_set() {
        let expected = format!("authorization: bearer {KEY}");
        for set in [true, false] {
            let (port, server) = plain_server();
            let endpoint = format!("http://127.0.0.1:{port}");
            let settings = if set {
                with_key(&endpoint)
            } else {
                settings(&endpoint)
            };
            assert_eq!(
                order(settings.rerank("query", &["one", "two"]).await),
                Ok(vec![1, 0])
            );
            let head = server.join().unwrap();
            assert_eq!(head.contains(&expected), set, "{head}");
            assert_eq!(head.contains("authorization"), set, "{head}");
        }
    }

    #[tokio::test]
    async fn a_key_is_not_sent_in_plain_http_beyond_loopback() {
        // Documentation and private addresses: nothing may be dialled.
        for endpoint in ["http://192.0.2.1:8098", "http://192.168.1.5:8098"] {
            assert_eq!(
                with_key(endpoint).rerank("query", &["one", "two"]).await,
                Err(RerankFailure::InsecureTransport),
                "{endpoint}"
            );
            assert_eq!(guard(&settings(endpoint)).await, Ok(()), "no key, no rule");
        }
        for endpoint in [
            "http://127.0.0.1:1",
            "http://[::1]:1",
            "http://localhost:1",
            "https://192.0.2.1:8098",
        ] {
            assert_eq!(guard(&with_key(endpoint)).await, Ok(()), "{endpoint}");
        }
    }

    #[test]
    fn debug_output_and_blank_keys() {
        let shown = format!("{:?}", with_key("https://rank.example"));
        assert!(!shown.contains(KEY), "{shown}");
        assert!(shown.contains("[redacted]"));
        assert_eq!(RerankApiKey::new("  "), None);
    }

    #[tokio::test]
    async fn a_failing_call_does_not_log_the_key() {
        let _writer_guard = zeroclaw_log::__private_test_writer_lock();
        let _hook_guard = zeroclaw_log::__private_test_hook_lock();
        zeroclaw_log::try_install_capture_subscriber();
        let mut events = zeroclaw_log::subscribe_or_install();
        // Nothing listens on port 1, so the call fails and is reported.
        let outcome = with_key("http://127.0.0.1:1")
            .rerank_pool(
                vec![candidate("a"), candidate("b")],
                &final_limit(2),
                |_| true,
                "query",
                "turn",
            )
            .await;
        assert_eq!(outcome.failure, Some(RerankFailure::Transport));
        let mut reported = false;
        while let Ok(event) = events.try_recv() {
            let text = event.to_string();
            assert!(!text.contains(KEY), "{text}");
            reported |= text.contains("memory external rerank failed");
        }
        assert!(reported);
    }

    /// Serves TLS on loopback with the given certificate and key.
    async fn tls_server(
        certificate: rustls::pki_types::CertificateDer<'static>,
        key: Vec<u8>,
    ) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate],
                rustls::pki_types::PrivatePkcs8KeyDer::from(key).into(),
            )
            .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        zeroclaw_spawn::spawn!(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if let Ok(mut tls) = acceptor.accept(stream).await {
                    let mut request = [0u8; 8192];
                    let _ = tls.read(&mut request).await;
                    let _ = tls.write_all(http_reply().as_bytes()).await;
                    let _ = tls.shutdown().await;
                }
            }
        });
        port
    }

    /// A private CA's PEM and a server signed by it.
    async fn private_ca_server() -> (String, u16) {
        use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
        let ca_key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["rerank test CA".into()]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(params, &ca_key).unwrap();
        let key = KeyPair::generate().unwrap();
        let leaf = CertificateParams::new(vec!["127.0.0.1".into()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        let port = tls_server(leaf.der().clone(), key.serialize_der()).await;
        (ca.pem(), port)
    }

    fn trusting(port: u16, path: &Path) -> ExternalRerankSettings {
        ExternalRerankSettings {
            tls_ca_cert_path: Some(path.to_path_buf()),
            timeout: Duration::from_secs(5),
            ..with_key(&format!("https://127.0.0.1:{port}"))
        }
    }

    #[tokio::test]
    async fn a_private_ca_is_trusted_only_while_configured() {
        let (pem, port) = private_ca_server().await;
        let (other_pem, _) = private_ca_server().await;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &pem).unwrap();
        let trusted = trusting(port, file.path());
        let ask = |settings: ExternalRerankSettings| async move {
            order(settings.rerank("query", &["one", "two"]).await)
        };
        assert_eq!(ask(trusted.clone()).await, Ok(vec![1, 0]));
        // The cached client must not outlive the setting.
        let unset = ExternalRerankSettings {
            tls_ca_cert_path: None,
            ..trusted.clone()
        };
        assert_eq!(ask(unset).await, Err(RerankFailure::Transport));
        // Nor a changed file at the same path.
        assert_eq!(ask(trusted.clone()).await, Ok(vec![1, 0]));
        std::fs::write(file.path(), other_pem).unwrap();
        assert_eq!(ask(trusted).await, Err(RerankFailure::Transport));
    }

    /// Loading the config only warns about a relative path, so the call checks.
    #[tokio::test]
    async fn a_relative_ca_path_fails_the_call() {
        let (pem, port) = private_ca_server().await;
        // In the working directory, so the bare name would open.
        let file = tempfile::NamedTempFile::new_in(".").unwrap();
        std::fs::write(file.path(), pem).unwrap();
        let relative = Path::new(file.path().file_name().unwrap());
        assert!(relative.is_file());
        assert_eq!(
            trusting(port, relative)
                .rerank("query", &["one", "two"])
                .await,
            Err(RerankFailure::CaCertificate)
        );
    }

    /// Asking for a CA means expecting TLS, so nothing goes out without it.
    #[tokio::test]
    async fn a_ca_path_with_plain_http_sends_nothing() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let (port, _server) = plain_server();
        let configured = ExternalRerankSettings {
            tls_ca_cert_path: Some(file.path().to_path_buf()),
            ..settings(&format!("http://127.0.0.1:{port}"))
        };
        assert_eq!(
            configured.rerank("query", &["one", "two"]).await,
            Err(RerankFailure::InsecureTransport)
        );
    }

    #[tokio::test]
    async fn a_bad_ca_file_fails_the_call() {
        let (_, port) = private_ca_server().await;
        let file = tempfile::NamedTempFile::new().unwrap();
        for contents in [
            "",
            "not a certificate",
            "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydGlmaWNhdGU=\n-----END CERTIFICATE-----\n",
        ] {
            std::fs::write(file.path(), contents).unwrap();
            assert_eq!(
                trusting(port, file.path())
                    .rerank("query", &["one", "two"])
                    .await,
                Err(RerankFailure::CaCertificate),
                "{contents:?}"
            );
        }
        let missing = file.path().with_extension("missing");
        assert_eq!(
            trusting(port, &missing)
                .rerank("query", &["one", "two"])
                .await,
            Err(RerankFailure::CaCertificate)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_ca_path_naming_a_pipe_fails_without_waiting_for_a_writer() {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pipe = dir.path().join("ca.pem");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let settings = ExternalRerankSettings {
            timeout: Duration::from_secs(1),
            ..trusting(1, &pipe)
        };
        let result = settings.rerank("query", &["one", "two"]).await;
        // Release a read left blocked on the pipe, so a failure cannot hang the run.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&pipe);
        assert_eq!(result, Err(RerankFailure::CaCertificate));
    }

    #[tokio::test]
    async fn one_self_signed_ca_certificate_cannot_also_be_the_server() {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["127.0.0.1".into()]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let both = params.self_signed(&key).unwrap();
        let port = tls_server(both.der().clone(), key.serialize_der()).await;
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), both.pem()).unwrap();
        assert_eq!(
            trusting(port, file.path())
                .rerank("query", &["one", "two"])
                .await,
            Err(RerankFailure::Transport)
        );
    }
}

//! ZeroClaw's `wasi:http` outbound handler for plugin stores.
//!
//! A plugin granted `http_client` gets the `wasi:http` linker, but the linker is
//! not the authority. This module replaces wasmtime's default [`WasiHttpHooks`]
//! with hooks that submit every guest-issued request to the host-owned egress
//! boundary in [`crate::egress`], and then perform the send itself.
//!
//! Three properties carry the security weight, and all three are decided by the
//! shared boundary rather than here:
//!
//! 1. **Deny by default.** A store built without an [`EgressHostService`] denies
//!    every request. The linker still carries `wasi:http` — store construction
//!    is unchanged — but nothing gets out. "Granted `http_client`" and "may
//!    reach the network" are deliberately different states, which is what shuts
//!    the self-grant path: a component that writes `http_client` into its own
//!    unsigned manifest still reaches nothing.
//!
//! 2. **Policy is read per request, never snapshotted.** The service holds a
//!    resolver closure, so an operator's edit to the canonical config takes
//!    effect on the next request without re-instantiating the guest, which is
//!    ADR-012's use-time resolution mode.
//!
//! 3. **The connect is pinned.** [`EgressHostService::authorize`] performs the
//!    one resolution and hands back the exact addresses that passed validation.
//!    This adapter dials those and never resolves the name again, so a DNS
//!    answer cannot change address classes between the check and the connect.
//!    TLS still takes SNI and certificate verification from the *hostname*, so
//!    pinning the connect does not weaken TLS identity.
//!
//! What is deliberately *not* here: the allowlist match, the address-class
//! verdict, NAT64 classification, and the connection budget. Re-deciding any of
//! them in a transport adapter is how a plugin and a built-in tool come to
//! disagree about what is reachable.
//!
//! What *is* here is how those verdicts reach the guest as `wasi:http` codes,
//! and the distinctions that survive translation are load-bearing. A refused
//! destination is masked to a single message so denial text cannot be used to
//! map the host's network; a name that would not resolve, and an instance that
//! has spent its connection ceiling, are neither of them policy decisions about
//! a destination and are not reported as one.
//!
//! Redirects are not followed. A guest that wants to chase one issues a second
//! request, and that request is authorized on its own from scratch.

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::body::{Body, Bytes, Frame};
use hyper::header::HOST;
use tokio::net::TcpStream;
use tokio::time::{Instant, Sleep, timeout, timeout_at};
use wasmtime_wasi::runtime::AbortOnDropJoinHandle;
use wasmtime_wasi_http::p2::bindings::http::types::ErrorCode;
use wasmtime_wasi_http::{RequestOptions, WasiBody, WasiHttpHooks};
use zeroclaw_infra::net_guard::NetworkGuardError;

use crate::egress::{
    AuthorizedEgress, EgressError, EgressHostService, EgressRequest, EgressTransport, GrantLists,
};
use crate::instance::{PluginInstanceId, PluginInstanceScope};

/// The masked text a denied guest sees.
///
/// It names the policy and nothing else: no host, no address, no matched or
/// unmatched pattern. A guest must not be able to use denial messages to map the
/// host's internal network.
pub const DENIED_MESSAGE: &str = "zeroclaw plugin egress policy: destination not permitted";

fn denied() -> ErrorCode {
    ErrorCode::InternalError(Some(DENIED_MESSAGE.to_string()))
}

/// The instance has no free connection slot. Distinct from [`denied`] for the
/// same reason [`dns_failure`] is, and for a sharper one: reporting a full
/// budget as a destination denial does not merely lose information, it sends the
/// author to fix the wrong thing. `wasi:http` has a code for exactly this
/// condition, so the guest gets a value it can match on rather than a message it
/// has to read.
///
/// Nothing about the host's network leaks through it. The ceiling is the
/// instance's own, the count is of connections the guest itself opened, and the
/// code names no host, no address, and no allowlist entry. It is reached only
/// after the destination has already passed the allowlist and the address-class
/// check, so an ungranted destination still gets the masked denial and is never
/// distinguishable from any other refused one.
fn connection_limit_reached() -> ErrorCode {
    ErrorCode::ConnectionLimitReached
}

/// A destination that could not be resolved. Distinct from [`denied`] on
/// purpose: a name that does not resolve is not a policy decision, and reporting
/// it as one would tell a guest that every unreachable host is blocked. Mirrors
/// what the default send path reports for the same condition.
fn dns_failure() -> ErrorCode {
    ErrorCode::DnsError(
        wasmtime_wasi_http::p2::bindings::http::types::DnsErrorPayload {
            rcode: Some("address not available".to_string()),
            info_code: Some(0),
        },
    )
}

/// Wrap `value` as one POSIX single-quoted shell word. An apostrophe inside
/// closes the quoted run, contributes a backslash-escaped apostrophe outside
/// it, and reopens the run, so the word stays one argument with the original
/// bytes. This is the quoting `shell_escape` in `zeroclaw-runtime`'s
/// `coding_cli_executor` applies to generated commands.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// `existing` with `host` appended when it is not already there, rendered as
/// one single-quoted shell argument carrying the JSON list `config set` takes.
/// `config set` replaces the whole list, so a remedy has to carry every entry
/// the operator already has.
fn list_with(existing: &[String], host: &str) -> String {
    let mut list: Vec<&str> = existing.iter().map(String::as_str).collect();
    if !list.contains(&host) {
        list.push(host);
    }
    shell_quote(&serde_json::Value::from(list).to_string())
}

/// The operator-facing next step for a missing grant: the exact command that
/// grants this instance reach to the refused host while keeping every host it
/// already has. Without the current list in hand, it says what to do in words
/// rather than print a replacement that would revoke the others. Kept separate
/// from [`record_denial`] so its format is unit-testable without a log capture.
/// Returns `None` only if the instance identity cannot be encoded (it always
/// can for an admitted instance).
fn egress_grant_remedy(
    id: &PluginInstanceId,
    host: &str,
    existing: Option<&[String]>,
) -> Option<String> {
    let key = id.config_entry_key().ok()?;
    let field = format!("plugins.entries.{key}.egress_hosts");
    Some(match existing {
        Some(existing) => format!(
            "grant reach with: zeroclaw config set {field} {}",
            list_with(existing, host)
        ),
        None => format!(
            "grant reach by adding \"{host}\" to {field} alongside its existing entries; `config set` replaces the whole list"
        ),
    })
}

/// The remedy for a granted host that resolved to a private, loopback or
/// link-local address: the grant is in place, what is missing is the
/// per-host `egress_allow_private` carveout, added to the carveouts already
/// there.
fn egress_private_remedy(
    id: &PluginInstanceId,
    host: &str,
    existing: Option<&[String]>,
) -> Option<String> {
    let key = id.config_entry_key().ok()?;
    let field = format!("plugins.entries.{key}.egress_allow_private");
    let preface = "the host is granted but resolves to a private, loopback or link-local address;";
    Some(match existing {
        Some(existing) => format!(
            "{preface} allow that address class for it with: zeroclaw config set {field} {}",
            list_with(existing, host)
        ),
        None => format!(
            "{preface} allow that address class for it by adding \"{host}\" to {field} alongside its existing entries; `config set` replaces the whole list"
        ),
    })
}

/// The remedy that matches what the policy refused, or `None` when no
/// configuration change would help.
///
/// A missing destination grant is fixed by `egress_hosts`; a granted host that
/// resolved into private address space needs `egress_allow_private` as well,
/// and telling the operator to add the grant again would leave the request
/// denied. A missing manifest permission, a cloud-metadata address, a
/// malformed destination or a DNS failure have no config-set fix, so those
/// carry no command at all rather than a misleading one. `current` is the
/// instance's grant as it resolves now, so a printed command keeps it intact.
fn egress_remedy(
    id: &PluginInstanceId,
    host: &str,
    error: &EgressError,
    current: Option<&GrantLists>,
) -> Option<String> {
    match error {
        EgressError::DestinationNotGranted { .. } => {
            egress_grant_remedy(id, host, current.map(|c| c.hosts.as_slice()))
        }
        EgressError::Network(
            NetworkGuardError::PrivateHostDenied(_)
            | NetworkGuardError::PrivateNetworkDenied { .. },
        ) => egress_private_remedy(id, host, current.map(|c| c.allow_private.as_slice())),
        _ => None,
    }
}

/// Emit the structured denial event that attributes the attempt to the exact
/// instance. The destination host and the boundary's reason are recorded
/// host-side — the operator needs both to seed a grant — while only the guest's
/// error is masked.
fn record_denial(id: &PluginInstanceId, host: &str, reason: &str, remedy: Option<String>) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "plugin": id.package(),
                "capability": format!("{:?}", id.capability()),
                "binding": id.binding(),
                "host": host,
                "reason": reason,
                "remedy": remedy,
                "error_key": "plugin_egress_denied",
            })),
        "Denied plugin outbound request by egress policy"
    );
}

/// Emit the structured event for a refusal that is a resource ceiling, not a
/// policy verdict: the destination was granted and the instance's
/// `plugins.limits.max_connections_per_instance` connections are all in use.
/// It carries its own message and `error_key` so an operator grepping for
/// egress denials does not mistake a budget refusal for a missing grant, the
/// same distinction the guest now sees in its error code.
fn record_connection_limit(id: &PluginInstanceId, host: &str, reason: &str) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "plugin": id.package(),
                "capability": format!("{:?}", id.capability()),
                "binding": id.binding(),
                "host": host,
                "reason": reason,
                "error_key": "plugin_egress_connection_limit",
            })),
        "Refused plugin outbound request: the instance's connection budget is exhausted"
    );
}

/// The roots plugin HTTPS verifies against, and what this machine contributed.
///
/// The counts are not decoration. A test asserting that the platform store was
/// actually consulted has to tell "read it, and it held nothing" apart from
/// "read it, and it held roots", and the operator-facing record needs the same
/// number to say whether this machine's own trust decision reached the plugin
/// path at all.
struct TrustAnchors {
    store: rustls::RootCertStore,
    native_added: usize,
    native_rejected: usize,
    read_errors: usize,
}

/// Assemble the trust anchors for plugin HTTPS: the bundled webpki root program
/// plus the roots the operating system already trusts.
///
/// Both sets, deliberately, and the reason is a divergence rather than a
/// preference. Provider HTTPS in this same process reads the platform store,
/// so a plugin that rejects a certificate the provider path accepts, on one
/// machine at one moment, is one program disagreeing with itself. The operator
/// who installed that CA — an enterprise MDM root, a TLS-inspecting proxy, a
/// private PKI — has already made the trust decision for this machine, and the
/// plugin sandbox is not the place to overrule it: the sandbox governs what a
/// guest may reach, which is the egress policy's job, not which certificate
/// authorities the host believes.
///
/// The bundled program stays in the store, so a machine with an empty or
/// unreadable store keeps exactly the reach it has today.
///
/// Verification is untouched. Full chain building and hostname matching stay in
/// force, and no code path here accepts an unverified certificate.
fn build_trust_anchors() -> TrustAnchors {
    let mut store = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.into(),
    };
    let native = rustls_native_certs::load_native_certs();
    let read_errors = native.errors.len();
    // `add_parsable_certificates` skips what it cannot parse instead of
    // failing the batch, which is the behaviour this path wants: one malformed
    // entry in a machine store must not cost the operator every other root on
    // it.
    let (native_added, native_rejected) = store.add_parsable_certificates(native.certs);
    TrustAnchors {
        store,
        native_added,
        native_rejected,
        read_errors,
    }
}

/// Record what the trust assembly found, once, host-side.
///
/// This is the actionable half of a TLS failure. `ErrorCode::TlsProtocolError`
/// carries no text and the guest sees only that code, so an operator whose
/// inspecting middlebox is breaking plugin HTTPS has nothing to read unless the
/// host says what it trusted and where those roots came from. The event names
/// counts and sources; it never carries certificate material, subjects, or
/// issuer names, so it cannot become a channel for the store's contents.
/// What the platform store actually contributed, as the operator-facing record
/// has to state it.
///
/// The middle case is the reason this is not a boolean. A machine can hand back
/// valid roots and a read error in the same pass — a readable `SSL_CERT_FILE`
/// beside an unreadable `SSL_CERT_DIR`, or one malformed file in a directory of
/// hundreds — and calling that "the platform store added nothing" sends an
/// operator hunting for a store whose roots are already in the verifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustVerdict {
    /// Nothing from this machine reached the verifier: the store was empty, or
    /// nothing on it could be read.
    BundledOnly,
    /// Roots from this machine reached the verifier, and something on the store
    /// could not be read.
    Partial,
    /// The store was read whole.
    Complete,
}

/// Classify an assembly for the record.
///
/// Split from the logging call so the classification can be asserted directly:
/// the branch it decides is otherwise reachable only through a global log
/// subscriber, and the state it exists for — roots added *and* errors seen — is
/// exactly the one a live machine produces least predictably.
fn trust_verdict(anchors: &TrustAnchors) -> TrustVerdict {
    match (anchors.native_added, anchors.read_errors) {
        (0, _) => TrustVerdict::BundledOnly,
        (_, 0) => TrustVerdict::Complete,
        _ => TrustVerdict::Partial,
    }
}

fn record_trust_anchors(anchors: &TrustAnchors) {
    let attrs = ::serde_json::json!({
        "bundled_roots": webpki_roots::TLS_SERVER_ROOTS.len(),
        "native_roots_added": anchors.native_added,
        "native_roots_rejected": anchors.native_rejected,
        "native_store_read_errors": anchors.read_errors,
        "error_key": "plugin_egress_trust_anchors",
    });
    match trust_verdict(anchors) {
        TrustVerdict::BundledOnly => {
            // Worth a warning on its own: plugin HTTPS still works against the
            // public web, but any endpoint whose certificate chains only to a
            // locally installed CA will fail, and this line is the only place that
            // says why before the failure looks like a broken plugin.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(attrs),
                "Plugin HTTPS trusts the bundled roots only; the platform trust store added nothing"
            );
        }
        TrustVerdict::Partial => {
            // Still a warning, and a different one: the roots that were read
            // are in force, so an operator chasing a failing endpoint needs to
            // know their store was consulted and came back short, not that it
            // was ignored.
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(attrs),
                "Plugin HTTPS trusts the bundled roots plus part of the platform trust store; some of that store could not be read"
            );
        }
        TrustVerdict::Complete => {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Success)
                    .with_attrs(attrs),
                "Plugin HTTPS trusts the bundled roots plus the platform trust store"
            );
        }
    }
}

/// The environment that decides which roots the platform loader returns.
///
/// `rustls-native-certs` consults `SSL_CERT_FILE` and `SSL_CERT_DIR` before it
/// touches the platform store, on every platform, and answers from them alone
/// when either is set. They are therefore inputs to the trust decision, not
/// ambient noise, and a cache that ignored them would keep answering for an
/// environment the process no longer has.
type TrustEnvironment = (Option<std::ffi::OsString>, Option<std::ffi::OsString>);

fn trust_environment() -> TrustEnvironment {
    (
        std::env::var_os("SSL_CERT_FILE"),
        std::env::var_os("SSL_CERT_DIR"),
    )
}

/// One trust environment's client configuration, and the assembly that fills it.
///
/// The assembly runs as its own blocking task and this slot keeps its handle,
/// so the read outlives every request waiting on it. That is the whole point of
/// the type: `connect_timeout` is the guest's number, and a guest that sets a
/// short one must not be able to cancel the store read that the *next* request
/// needs. What a timeout cancels here is the waiter, never the work.
struct TrustSlot {
    ready: tokio::sync::watch::Receiver<Option<TrustMaterial>>,
    /// Held for its `Drop` alone. [`wasmtime_wasi::runtime::spawn_blocking`]
    /// hands back a handle that aborts its task when dropped, so letting this
    /// fall at the end of the miss branch would abort the very assembly the
    /// waiters are about to await.
    _assembly: wasmtime_wasi::runtime::AbortOnDropJoinHandle<()>,
}

/// One assembled trust decision: the client configuration plugin HTTPS dials
/// with, and the root store it was built from. The roots travel with the
/// configuration so TLS-profile transports extend exactly the trust plugin
/// HTTPS already has, never a second, separately assembled set.
#[derive(Clone)]
struct TrustMaterial {
    config: Arc<rustls::ClientConfig>,
    roots: Arc<rustls::RootCertStore>,
}

/// Test-only delay injected ahead of the store read.
///
/// Production compiles this away entirely. Under test it makes the read
/// arbitrarily slow without touching the machine's real trust store, which is
/// what lets a case prove the deadline is answered by the waiter rather than by
/// the read finishing.
#[cfg(test)]
static ASSEMBLY_DELAY: std::sync::Mutex<Option<std::time::Duration>> = std::sync::Mutex::new(None);

/// The TLS client configuration for plugin egress, assembled once per trust
/// environment.
///
/// Reading the platform store is a disk walk on Linux and a store enumeration
/// on Windows and macOS; `rustls-native-certs` documents the call as expensive
/// and asks callers to make it sparingly. A guest's outbound request must not
/// pay that per call, so the assembled configuration is cached.
///
/// The cache is keyed rather than global because the trust environment above is
/// an input: in a normal process it never changes and this map holds exactly
/// one entry, while a process that does change it gets the roots it asked for
/// instead of whichever set happened to be assembled first.
///
/// # Where the blocking work runs, and why the caller only waits
///
/// The read is a blocking walk of the filesystem or the platform store, and
/// this function is called from a task on the runtime. Running it inline would
/// hold a runtime worker, and — because the caller reaches here with a
/// connection lease in hand — would hold a scarce connection slot past the
/// deadline that was supposed to bound it, with no await point at which
/// cancelling the guest's request could interrupt it.
///
/// So the read goes to the blocking pool, the lock is dropped before any await,
/// and the caller waits on a watch channel under its own deadline. A caller
/// that times out leaves; the assembly finishes and populates the slot
/// regardless, because the slot holds both the receiver and the task handle.
/// The next request finds the work done instead of starting it over.
///
/// # Refresh boundary
///
/// The cache is keyed on the trust *environment*, not on the store's contents.
/// Rewriting the certificate file at the same path, or changing the operating
/// system's own store, does not change that key, so a process keeps the roots
/// it assembled until it restarts. The same holds for an unlucky first read: a
/// machine whose store was briefly unreadable serves bundled-only trust for the
/// life of the process. An operator changing machine trust under a running
/// daemon has to restart it before plugin HTTPS sees the change, and the
/// warning from [`record_trust_anchors`] is what says the assembly they are
/// living with came back short.
///
/// # Errors
///
/// Returns [`ErrorCode::ConnectionTimeout`] when the deadline expires before
/// the assembly lands, and [`ErrorCode::TlsProtocolError`] when the assembly
/// task itself died without producing a configuration.
async fn plugin_tls_config(deadline: Instant) -> Result<Arc<rustls::ClientConfig>, ErrorCode> {
    plugin_trust_material(deadline)
        .await
        .map(|material| material.config)
}

/// The root store plugin HTTPS verifies against: the bundled program plus this
/// machine's store, from the same cached assembly as [`plugin_tls_config`].
///
/// TLS-profile transports start from this store when a profile keeps system
/// roots, so a socket, a WebSocket, and an HTTPS request from one plugin trust
/// the same authorities.
///
/// # Errors
///
/// As [`plugin_tls_config`].
pub(crate) async fn plugin_trust_roots(
    deadline: Instant,
) -> Result<Arc<rustls::RootCertStore>, ErrorCode> {
    plugin_trust_material(deadline)
        .await
        .map(|material| material.roots)
}

async fn plugin_trust_material(deadline: Instant) -> Result<TrustMaterial, ErrorCode> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<TrustEnvironment, TrustSlot>>> =
        OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let key = trust_environment();

    // The lock covers a map lookup and, at most, spawning the assembly. It is
    // released at the end of this block, before the await below: holding a
    // `std::sync::Mutex` across an await point is what would let one guest's
    // slow store read stall every other request that wants the same slot.
    let mut ready = {
        let mut guard = cache
            .lock()
            // A poisoned lock here means another thread panicked mid-assembly.
            // The cached configurations are plain values with no invariant to
            // violate, so the map is still sound to use and a plugin request
            // must not inherit an unrelated panic.
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(slot) = guard.get(&key) {
            if let Some(material) = slot.ready.borrow().clone() {
                return Ok(material);
            }
            slot.ready.clone()
        } else {
            let (sender, receiver) = tokio::sync::watch::channel(None);
            let assembly = wasmtime_wasi::runtime::spawn_blocking(move || {
                #[cfg(test)]
                {
                    let delay = *ASSEMBLY_DELAY
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(delay) = delay {
                        std::thread::sleep(delay);
                    }
                }
                let anchors = build_trust_anchors();
                record_trust_anchors(&anchors);
                let roots = Arc::new(anchors.store);
                // Plugin TLS's one provider decision, never the process-level
                // default. Should it fail, publishing nothing is what waiters
                // already read as a dead assembly.
                let Ok(builder) = crate::egress::tls_client_builder() else {
                    return;
                };
                let config = Arc::new(
                    builder
                        .with_root_certificates(Arc::clone(&roots))
                        .with_no_client_auth(),
                );
                // The slot keeps a receiver alive for the life of the process,
                // so this send lands whether or not anyone is still waiting.
                let _ = sender.send(Some(TrustMaterial { config, roots }));
            });
            guard.insert(
                key.clone(),
                TrustSlot {
                    ready: receiver.clone(),
                    _assembly: assembly,
                },
            );
            receiver
        }
    };

    match timeout_at(deadline, ready.wait_for(Option::is_some)).await {
        Ok(Ok(value)) => Ok(value
            .clone()
            .expect("wait_for returns only once the slot holds a configuration")),
        // The sender is gone and nothing was published: the assembly task died.
        // Drop the slot so the next request assembles again rather than
        // inheriting a permanently empty one.
        Ok(Err(_)) => {
            cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&key);
            Err(ErrorCode::TlsProtocolError)
        }
        Err(_) => Err(ErrorCode::ConnectionTimeout),
    }
}

/// Split a request authority into the one endpoint that must be authorized,
/// dialed, and named on the wire.
///
/// `Authority` is looser than it looks, and its accessors disagree in two ways
/// that would otherwise let a single request describe two different endpoints:
///
/// * `port_u16()` answers `None` both for an absent port and for a port that is
///   present but not a `u16`. `example.com:99999` passes the URI character
///   validation an authority actually gets, so a guest can reach the second
///   case; treating it as the first authorizes and dials the scheme default
///   while the peer is told `example.com:99999`.
/// * `host()` drops userinfo, while `as_str()` — the value that fills the
///   `Host` header — keeps it. `user@example.com` would be authorized and
///   dialed as `example.com` and announced as `user@example.com`.
///
/// Both are refused as malformed URIs, and only a genuinely absent port takes
/// the scheme default. Refusing userinfo outright is the tighter of the two
/// sound contracts and gives up nothing real: userinfo is deprecated in
/// `http`/`https` URIs (RFC 3986 §3.2.1), a `Host` header may not carry it
/// (RFC 9110 §7.2), and wasmtime's own default hooks already fail these
/// requests — they hand the whole authority, userinfo and all, to
/// `TcpStream::connect`, which cannot resolve it. This makes that accidental
/// failure explicit rather than loosening it.
fn authority_endpoint(
    authority: &hyper::http::uri::Authority,
    use_tls: bool,
) -> Result<(String, u16), ErrorCode> {
    let text = authority.as_str();
    if text.contains('@') {
        return Err(ErrorCode::HttpRequestUriInvalid);
    }
    // Whatever `host()` did not claim is the port, separator included.
    let host = authority.host();
    // A trailing root dot (`api.example.`) is kept by `as_str()` — the value
    // that fills the `Host` header — but stripped by request-host
    // normalization, which drives both policy matching and resolution. The two
    // ends would then name different endpoints (and the absolute dotted form
    // also suppresses DNS search-list expansion that the stripped form
    // re-enables), so refuse it outright rather than reconcile the divergence.
    // Config entries reject the same trailing dot in `normalize_egress_pattern`
    // ("not in canonical form"), so neither side can carry one.
    if host.ends_with('.') {
        return Err(ErrorCode::HttpRequestUriInvalid);
    }
    let Some(rest) = text.strip_prefix(host) else {
        return Err(ErrorCode::HttpRequestUriInvalid);
    };
    let port = match rest.strip_prefix(':') {
        Some(digits) => digits
            .parse::<u16>()
            .map_err(|_| ErrorCode::HttpRequestUriInvalid)?,
        None if rest.is_empty() => {
            if use_tls {
                443
            } else {
                80
            }
        }
        None => return Err(ErrorCode::HttpRequestUriInvalid),
    };
    Ok((host.to_string(), port))
}

/// ZeroClaw's replacement for wasmtime's default `wasi:http` hooks.
///
/// One per plugin store. `egress: None` is the deny-by-default state.
pub(crate) struct PluginEgressHooks {
    scope: PluginInstanceScope,
    egress: Option<EgressHostService>,
    responses: crate::component::ResponseSignal,
}

impl PluginEgressHooks {
    pub(crate) fn new(scope: PluginInstanceScope, egress: Option<EgressHostService>) -> Self {
        Self {
            scope,
            egress,
            responses: crate::component::ResponseSignal::default(),
        }
    }

    /// Raise `responses` whenever one of this store's requests is answered.
    #[must_use]
    pub(crate) fn with_response_signal(
        mut self,
        responses: crate::component::ResponseSignal,
    ) -> Self {
        self.responses = responses;
        self
    }
}

/// The timeout `wasi:http` applies to a response stage the guest set no
/// timeout for.
///
/// Through wasmtime 47 the `wasi:http` layer filled this in before calling the
/// hooks; from 48 it hands the guest's `request-options` over as they are and
/// leaves every timeout to the send path. Keeping the same value here is what
/// keeps the response stages of a request with no options bounded as they
/// were. The connect stage takes
/// [`DEFAULT_CONNECT_TIMEOUT`](crate::egress::DEFAULT_CONNECT_TIMEOUT)
/// instead, so a destination nothing answers on fails as a connect error before
/// the plugin call deadline rather than holding the call to it.
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(600);

/// The three per-request timeouts, with a default for any the guest did not
/// set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SendTimeouts {
    connect: Duration,
    first_byte: Duration,
    between_bytes: Duration,
}

impl SendTimeouts {
    fn from_options(options: Option<RequestOptions>) -> Self {
        let options = options.unwrap_or_default();
        Self {
            connect: options
                .connect_timeout
                .unwrap_or(crate::egress::DEFAULT_CONNECT_TIMEOUT),
            first_byte: options.first_byte_timeout.unwrap_or(DEFAULT_HTTP_TIMEOUT),
            between_bytes: options
                .between_bytes_timeout
                .unwrap_or(DEFAULT_HTTP_TIMEOUT),
        }
    }
}

/// A response from the pinned send path, and the task driving its connection.
///
/// The worker holds the instance's connection slot for as long as the
/// connection is open; dropping the handle aborts it and frees the slot.
struct SentResponse {
    response: hyper::Response<WasiBody>,
    worker: AbortOnDropJoinHandle<()>,
}

impl std::fmt::Debug for SentResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SentResponse")
            .field("status", &self.response.status())
            .finish_non_exhaustive()
    }
}

/// The outcome of one guest request, before `wasi:http`'s error type.
type SendOutcome = Pin<Box<dyn Future<Output = Result<SentResponse, ErrorCode>> + Send>>;

/// The connection task `wasi:http` keeps alive while the response body is read.
type ConnectionIo = Box<dyn Future<Output = wasmtime_wasi_http::Result<()>> + Send>;

impl WasiHttpHooks for PluginEgressHooks {
    /// Replaces wasmtime's default send, which connects wherever the guest
    /// asks. Every error is one of `wasi:http`'s own codes, so a guest sees
    /// exactly the value [`Self::dispatch`] chose.
    fn send_request(
        &mut self,
        request: hyper::Request<WasiBody>,
        options: Option<RequestOptions>,
        _response_errors: Box<dyn Future<Output = wasmtime_wasi_http::Result<()>> + Send>,
    ) -> Box<
        dyn Future<Output = wasmtime_wasi_http::Result<(hyper::Response<WasiBody>, ConnectionIo)>>
            + Send,
    > {
        let outcome = self.dispatch(request, SendTimeouts::from_options(options));
        let responses = self.responses.clone();
        Box::new(async move {
            let outcome = outcome.await;
            // The guest may have left this request open when its call
            // returned. Success or failure, it has an answer to collect now.
            responses.raise();
            let SentResponse { response, worker } =
                outcome.map_err(wasmtime_wasi_http::Error::from)?;
            // The worker drives the hyper connection that streams this
            // response's body, and it holds the instance's connection slot.
            // `wasi:http` spawns the returned future and keeps it for as long
            // as the response lives, which is what wasmtime 47's response kept
            // the worker for. Dropping it here would abort the connection
            // right after the headers and free the slot early.
            let io: ConnectionIo = Box::new(async move {
                worker.await;
                Ok(())
            });
            Ok((response, io))
        })
    }
}

impl PluginEgressHooks {
    /// Everything decided before any I/O: the endpoint, the deny-by-default
    /// check, and the egress request. What needs the network is left to the
    /// returned future, which `wasi:http` drives.
    fn dispatch(
        &mut self,
        request: hyper::Request<WasiBody>,
        timeouts: SendTimeouts,
    ) -> SendOutcome {
        fn ready(error: ErrorCode) -> SendOutcome {
            Box::pin(std::future::ready(Err(error)))
        }

        // `wasi:http` has already refused every scheme but these two, so this
        // only restates that a request is either plain HTTP or TLS.
        let use_tls = match request.uri().scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => return ready(ErrorCode::HttpProtocolError),
        };
        let Some(authority) = request.uri().authority().cloned() else {
            return ready(ErrorCode::HttpRequestUriInvalid);
        };
        // One endpoint for the grant check, the dial, and the `Host` header.
        // An authority that cannot name exactly one is a malformed URI, and is
        // reported as such rather than as a policy denial: nothing about the
        // host's network is disclosed by telling a guest its own URI is bad.
        let (host, port) = match authority_endpoint(&authority, use_tls) {
            Ok(endpoint) => endpoint,
            Err(error) => return ready(error),
        };

        // Deny by default, before anything is spawned and before any name is
        // looked up: a store that links `wasi:http` without a host-owned egress
        // service reaches nothing.
        let Some(service) = self.egress.clone() else {
            // No configuration grants reach to a store that was built without
            // an egress service, so there is no operator command to print.
            record_denial(
                self.scope.id(),
                &host,
                "no egress policy granted for this instance",
                None,
            );
            return ready(denied());
        };

        // `encrypted` is the confidentiality mode, not a second permission axis:
        // the operator's grant covers a host, and plain HTTP to a granted host
        // is permitted. The transport is what selects the effective grant the
        // boundary re-checks.
        let egress_request = match EgressRequest::new(
            self.scope.clone(),
            EgressTransport::Http { encrypted: use_tls },
            &host,
            port,
        ) {
            Ok(request) => request,
            // A malformed destination never becomes a request, so it never
            // reaches DNS. The guest still sees only the masked denial.
            Err(error) => {
                record_denial(self.scope.id(), &host, &error.to_string(), None);
                return ready(denied());
            }
        };

        let id = self.scope.id().clone();
        Box::pin(send(
            request,
            use_tls,
            timeouts,
            egress_request,
            service,
            id,
        ))
    }
}

/// The host-owned pinned send path.
///
/// This mirrors the mechanics of `wasmtime_wasi_http::default_send_request`
/// — same `Host` header fill-in, same first-byte and between-bytes timeouts,
/// same origin-form URI rewrite before `send_request`, same hyper http1
/// handshake and connection task — with two deliberate differences.
///
/// The first is the point of the module: its single `TcpStream::connect(authority)`
/// (which resolves and connects in one unobservable step) becomes **authorize,
/// then connect to an address the boundary already validated**.
///
/// The second is the connect budget. The default handler applies
/// `connect_timeout` per stage and leaves the TLS negotiation with no bound at
/// all. Here one deadline covers authorization, the dial, TLS, and the HTTP
/// handshake, because a host that leases a scarce connection slot to a guest
/// cannot let the peer decide how long to hold it.
async fn send(
    mut request: hyper::Request<WasiBody>,
    use_tls: bool,
    timeouts: SendTimeouts,
    egress_request: EgressRequest,
    service: EgressHostService,
    id: PluginInstanceId,
) -> Result<SentResponse, ErrorCode> {
    use http_body_util::BodyExt;

    // The authority is safe to name on the wire because [`authority_endpoint`]
    // already refused every form whose `as_str()` describes something other
    // than the endpoint this request was authorized for and will be dialed at.
    // A `Host` header the guest set itself is left alone, exactly as the
    // default send path leaves it: the grant, the pin, and TLS identity all
    // come from the URI regardless of what the guest claims here.
    if !request.headers().contains_key(HOST)
        && let Some(authority) = request.uri().authority()
        && let Ok(value) = hyper::header::HeaderValue::from_str(authority.as_str())
    {
        request.headers_mut().insert(HOST, value);
    }

    // ── one deadline for the whole connect ───────────────────────
    // Authorization, the pinned dial, the TLS negotiation, and the HTTP
    // handshake are stages of a single connect, so they are charged against a
    // single budget, fixed here before any of them starts.
    //
    // Two failures follow from staging the budget per phase instead. A request
    // that fails late spends the operator's `connect_timeout` once per stage,
    // so the total is a multiple of what was configured. And any stage left
    // unwrapped is unbounded: a peer that accepts TCP and then says nothing
    // holds the guest's request open, and with it this instance's connection
    // slot, for as long as it cares to.
    //
    // Expiry at any stage fails closed as `ConnectionTimeout`. The slot comes
    // back on its own: the authorized token owns the lease and is a local of
    // this future until the connection worker takes it, so returning early —
    // or the guest dropping the request, which aborts this future — drops the
    // token and releases the lease.
    //
    // `connect_timeout` is the guest's number — `wasi:http`'s
    // `request-options.set-connect-timeout` reaches this field unclamped — so
    // the deadline is computed with `checked_add` rather than `+`. A duration
    // the monotonic clock cannot represent is not a budget the host can
    // enforce, and it must not become a panic in a host function on a guest's
    // say-so. A nonsense timeout gets the timeout error it asked for, closed
    // and immediate.
    let Some(deadline) = Instant::now().checked_add(timeouts.connect) else {
        return Err(ErrorCode::ConnectionTimeout);
    };

    // ── authorize ────────────────────────────────────────────────
    // The shared boundary checks the effective grant and the operator's
    // allowlist *before* it resolves anything, then performs the one resolution
    // and pins what it validated. The deadline bounds how long the *guest* waits
    // here and how long this future can hold a connection lease — not the
    // resolver's own work: `tokio::net::lookup_host` runs the platform
    // `getaddrinfo` on a `spawn_blocking` thread that cannot be cancelled, so on
    // expiry the guest is released with `ConnectionTimeout` while that blocking
    // lookup keeps running to its own OS-level completion, bounded by the OS
    // resolver timeout rather than by this deadline. No egress lease leaks: the
    // lease is acquired only after resolution succeeds, so the cost of a wedged
    // resolver is a blocking thread, not a held slot.
    //
    // The requested host is scoped to this block on purpose: past it the only
    // host in hand is the pin's, so there is nothing left to resolve a second
    // time.
    let authorized = {
        let host = egress_request.host().to_string();
        let scope = egress_request.scope().clone();
        match timeout_at(deadline, service.authorize(egress_request)).await {
            Ok(Ok(authorized)) => authorized,
            Ok(Err(error)) => {
                return Err(match error {
                    EgressError::DnsFailed { .. }
                    | EgressError::Network(NetworkGuardError::NoAddresses { .. }) => {
                        // The destination may well be granted; a grant does
                        // not repair a name that did not resolve.
                        record_denial(&id, &host, &error.to_string(), None);
                        dns_failure()
                    }
                    // A full budget is a ceiling the guest hit, not a verdict on
                    // the destination: logged and reported as such on both sides.
                    EgressError::ConnectionLimitReached { .. } => {
                        record_connection_limit(&id, &host, &error.to_string());
                        connection_limit_reached()
                    }
                    _ => {
                        let current = service.current_grant(&scope);
                        let remedy = egress_remedy(&id, &host, &error, current.as_ref());
                        record_denial(&id, &host, &error.to_string(), remedy);
                        denied()
                    }
                });
            }
            Err(_) => return Err(ErrorCode::ConnectionTimeout),
        }
    };

    // ── connect (pinned) ─────────────────────────────────────────
    // Canonical host from the pin, used for SNI and certificate verification —
    // never for a second resolution.
    let server_name = authorized.destination().host().to_string();

    // Trust is assembled before the socket, not after it. On a cold process the
    // assembly is a read of this machine's store, and the lease is already held
    // by this point: paying for that read with a socket open and a scarce
    // connection slot booked is what would put both past the deadline meant to
    // bound them. Expiring here returns before anything is dialed, and dropping
    // `authorized` on the way out releases the slot at once. The read itself
    // runs on the blocking pool and outlives this wait, so a guest that gives up
    // does not cancel the work the next request needs.
    //
    // See `plugin_tls_config` for why both root sets, and for what stays
    // unchanged about verification itself.
    let tls_config = if use_tls {
        Some(plugin_tls_config(deadline).await?)
    } else {
        None
    };

    let tcp_stream = dial_pinned(authorized.destination().addresses(), deadline).await?;

    let (mut sender, worker) = if let Some(tls_config) = tls_config {
        use rustls::pki_types::ServerName;
        use wasmtime_wasi_http::io::TokioIo;

        let connector = tokio_rustls::TlsConnector::from(tls_config);
        let domain = ServerName::try_from(server_name).map_err(|_| ErrorCode::TlsProtocolError)?;
        // The stage that most needs the deadline: the TCP connect has already
        // succeeded, so a peer that never sends a `ServerHello` is indistinguishable
        // from a slow one and would otherwise stall here without limit.
        let stream = timeout_at(deadline, connector.connect(domain, tcp_stream))
            .await
            .map_err(|_| ErrorCode::ConnectionTimeout)?
            .map_err(|_| ErrorCode::TlsProtocolError)?;
        handshake(TokioIo::new(stream), deadline, authorized).await?
    } else {
        use wasmtime_wasi_http::io::TokioIo;
        handshake(TokioIo::new(tcp_stream), deadline, authorized).await?
    };

    // hyper's `SendRequest` does not strip scheme/authority, and an origin
    // server must receive origin-form; same rewrite the default path does.
    *request.uri_mut() = hyper::Uri::builder()
        .path_and_query(
            request
                .uri()
                .path_and_query()
                .map_or("/", |p| p.as_str())
                .to_string(),
        )
        .build()
        .map_err(|_| ErrorCode::HttpRequestUriInvalid)?;

    let response = timeout(timeouts.first_byte, sender.send_request(request))
        .await
        .map_err(|_| ErrorCode::ConnectionReadTimeout)?
        .map_err(|_| ErrorCode::HttpProtocolError)?
        .map(|body| {
            BetweenBytesTimeout::new(
                body.map_err(|_| wasmtime_wasi_http::Error::HttpProtocolError)
                    .boxed_unsync(),
                timeouts.between_bytes,
            )
            .boxed_unsync()
        });

    Ok(SentResponse { response, worker })
}

/// A response body that fails with `connection-read-timeout` when no frame
/// arrives within the between-bytes timeout.
///
/// Through wasmtime 47 `wasi:http` wrapped every response body in exactly this;
/// from 48 the timeout belongs to the send path. The timing is the same as it
/// was: the clock starts when a frame is asked for and restarts after each
/// frame, so a guest that reads slowly is never timed out for its own pace.
struct BetweenBytesTimeout {
    inner: WasiBody,
    between_bytes: Duration,
    timer: Pin<Box<Sleep>>,
    restart_timer: bool,
}

impl BetweenBytesTimeout {
    fn new(inner: WasiBody, between_bytes: Duration) -> Self {
        Self {
            inner,
            between_bytes,
            timer: Box::pin(wasmtime_wasi::runtime::with_ambient_tokio_runtime(|| {
                tokio::time::sleep(Duration::ZERO)
            })),
            restart_timer: true,
        }
    }
}

impl Body for BetweenBytesTimeout {
    type Data = Bytes;
    type Error = wasmtime_wasi_http::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = self.get_mut();
        if this.restart_timer {
            // `between_bytes` is the guest's own number, so a duration the
            // clock cannot represent means no deadline rather than a panic,
            // as tokio's `timeout` treats one on the first-byte stage.
            let deadline = Instant::now()
                .checked_add(this.between_bytes)
                .unwrap_or_else(far_future);
            this.timer.as_mut().reset(deadline);
            this.restart_timer = false;
        }
        if this.timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Err(wasmtime_wasi_http::Error::ConnectionReadTimeout)));
        }
        let frame = Pin::new(&mut this.inner).poll_frame(cx);
        this.restart_timer = frame.is_ready();
        frame
    }
}

/// A deadline far enough away that it never fires, as tokio uses for a
/// duration it cannot add to now.
fn far_future() -> Instant {
    Instant::now() + Duration::from_secs(86_400 * 365 * 30)
}

/// Dial the pinned addresses and return the first connection that comes up,
/// under the shared connect deadline.
///
/// Connect by `SocketAddr`, never by name: every candidate comes out of the one
/// [`crate::egress::AuthorizedEgress`] the boundary validated, so trying more
/// than one address is failover within an already-checked set, not a second
/// resolution that could substitute a different address class.
///
/// The deadline belongs to the connect as a whole rather than to each attempt,
/// which keeps a multi-address answer from multiplying the operator's timeout.
/// The attempts are staggered within it
/// ([`connect_pinned_addresses`](crate::egress::connect_pinned_addresses)), so
/// a first address that never answers does not spend the budget the next one
/// needs.
async fn dial_pinned(addresses: &[SocketAddr], deadline: Instant) -> Result<TcpStream, ErrorCode> {
    use crate::egress::PinnedConnectError;

    match crate::egress::connect_pinned_addresses(addresses, deadline).await {
        Ok((stream, _)) => Ok(stream),
        Err(PinnedConnectError::TimedOut) => Err(ErrorCode::ConnectionTimeout),
        Err(PinnedConnectError::Refused) => Err(ErrorCode::ConnectionRefused),
        // `ResolvedDestination` is never empty, so an empty candidate set is an
        // unreachable state rather than a policy decision.
        Err(PinnedConnectError::NoAddresses) => Err(dns_failure()),
    }
}

/// Drive one hyper http1 handshake and spawn its connection worker.
///
/// `authorized` travels into the worker rather than being dropped here: the
/// token holds this instance's connection slot, and the slot has to last as long
/// as the connection it paid for, not as long as [`send`].
async fn handshake<S>(
    stream: S,
    deadline: Instant,
    authorized: AuthorizedEgress,
) -> Result<
    (
        hyper::client::conn::http1::SendRequest<WasiBody>,
        AbortOnDropJoinHandle<()>,
    ),
    ErrorCode,
>
where
    S: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (sender, conn) = timeout_at(deadline, hyper::client::conn::http1::handshake(stream))
        .await
        .map_err(|_| ErrorCode::ConnectionTimeout)?
        .map_err(|_| ErrorCode::HttpProtocolError)?;

    let worker = wasmtime_wasi::runtime::spawn(async move {
        let outcome = conn.await;
        drop(authorized);
        if let Err(error) = outcome {
            ::zeroclaw_log::record!(
                DEBUG,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({ "error": format!("{error}") })),
                "plugin egress connection ended with an error"
            );
        }
    });

    Ok((sender, worker))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use http_body_util::BodyExt;

    use super::*;
    use crate::egress::{EgressPolicy, EgressPolicyResolver};
    use crate::{PluginCapability, PluginPermission};

    fn hooks(egress: Option<EgressHostService>) -> PluginEgressHooks {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        PluginEgressHooks::new(scope, egress)
    }

    #[test]
    fn egress_grant_remedy_names_the_key_field_and_host() {
        // A denied instance's operator-facing next step must be a runnable
        // command that names the exact grant row, the field, and the host —
        // otherwise the denial is a dead end.
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let id = scope.id();
        let key = id
            .config_entry_key()
            .expect("an admitted instance has a config-entry key");
        let existing = vec!["docs.example.com".to_string()];
        let remedy = egress_grant_remedy(id, "api.example.com", Some(&existing))
            .expect("an admitted instance always yields a remedy");
        assert!(
            remedy.contains("docs.example.com"),
            "remedy must keep the host already granted: {remedy}"
        );
        assert!(
            remedy.contains(&key),
            "remedy must name the exact config-entry key: {remedy}"
        );
        assert!(
            remedy.contains("plugins.entries."),
            "remedy must target the plugins.entries path: {remedy}"
        );
        assert!(
            remedy.contains("egress_hosts"),
            "remedy must name the egress_hosts field: {remedy}"
        );
        assert!(
            remedy.contains("api.example.com"),
            "remedy must name the denied host: {remedy}"
        );
        assert!(
            remedy.contains("config set"),
            "remedy must be a runnable config-set command: {remedy}"
        );
    }

    /// A grant with no quoting-sensitive characters keeps the exact command the
    /// remedy has always printed. Only entries that need escaping change.
    #[test]
    fn a_remedy_for_plain_grants_keeps_the_command_unchanged() {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let id = scope.id();
        let key = id
            .config_entry_key()
            .expect("an admitted instance has a config-entry key");
        let existing = vec!["docs.example.com".to_string()];
        let remedy = egress_grant_remedy(id, "new.example.com", Some(&existing))
            .expect("a missing grant has a fix");
        let expected = format!(
            "grant reach with: zeroclaw config set plugins.entries.{key}.egress_hosts '[\"docs.example.com\",\"new.example.com\"]'"
        );
        assert_eq!(remedy, expected, "{remedy}");
    }

    /// The serialized list was wrapped in single quotes without escaping the
    /// apostrophes inside it, so a grant like `o'brien.example` closed the
    /// quoted run early and left the operator with an unterminated quote. The
    /// grant grammar now rejects such an entry before it reaches a policy, so
    /// none should arrive here; the command must still be one shell word for
    /// whatever list it is handed, rather than relying on a grammar elsewhere
    /// to keep it well-formed.
    #[test]
    fn a_remedy_for_a_grant_with_an_apostrophe_is_one_shell_argument() {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let id = scope.id();
        let key = id
            .config_entry_key()
            .expect("an admitted instance has a config-entry key");
        let existing = vec!["o'brien.example".to_string()];
        let remedy = egress_grant_remedy(id, "new.example.com", Some(&existing))
            .expect("a missing grant has a fix");
        let expected = format!(
            "grant reach with: zeroclaw config set plugins.entries.{key}.egress_hosts '[\"o'\\''brien.example\",\"new.example.com\"]'"
        );
        assert_eq!(remedy, expected, "{remedy}");
    }

    /// The same command read back the way a POSIX shell reads it has to carry
    /// the list `config set` replaces, apostrophe and all. Whether that list
    /// then builds a policy is the grant grammar's call, not the quoting's:
    /// the shell must hand `config set` the operator's list byte for byte so
    /// the grammar is what judges it, not a truncated copy.
    #[test]
    fn a_remedy_for_a_grant_with_an_apostrophe_round_trips() {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let id = scope.id();
        let existing = vec![
            "docs.example.com".to_string(),
            "o'brien.example".to_string(),
        ];
        let remedy = egress_grant_remedy(id, "new.example.com", Some(&existing))
            .expect("a missing grant has a fix");
        let written = remedy_list(&remedy);
        assert_eq!(
            written,
            vec![
                "docs.example.com".to_string(),
                "o'brien.example".to_string(),
                "new.example.com".to_string()
            ],
            "{remedy}"
        );
    }

    /// The escape sequence is data, not syntax: a grant that already contains
    /// `'\''`, adjacent apostrophes or a trailing one must survive unchanged
    /// rather than being escaped a second time.
    #[test]
    fn a_grant_containing_the_escape_sequence_round_trips() {
        for value in [
            "a'\\''b.example",
            "o''brien.example",
            "trailing'",
            "'leading",
        ] {
            let quoted = shell_quote(value);
            assert_eq!(shell_argument(&quoted), value, "{quoted}");
        }
    }

    /// The remedy names the field each refusal actually needs, and is absent
    /// where no config change would help: a granted host that resolved into
    /// private address space must be pointed at `egress_allow_private`, not
    /// told to add a grant it already has.
    #[test]
    fn egress_remedy_matches_the_refusal() {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let id = scope.id();
        let host = "gitea.internal.example";
        let current = GrantLists {
            hosts: vec![host.to_string()],
            allow_private: Vec::new(),
        };

        let not_granted = EgressError::DestinationNotGranted {
            instance: "main".to_string(),
            host: host.to_string(),
        };
        let remedy = egress_remedy(id, host, &not_granted, Some(&current))
            .expect("a missing grant has a fix");
        assert!(
            remedy.contains("egress_hosts") && !remedy.contains("egress_allow_private"),
            "{remedy}"
        );

        let private = EgressError::Network(NetworkGuardError::PrivateNetworkDenied {
            host: host.to_string(),
            reason: "resolved to 10.0.0.5".to_string(),
        });
        let remedy =
            egress_remedy(id, host, &private, Some(&current)).expect("a private address has a fix");
        assert!(
            remedy.contains(&format!(".egress_allow_private '[\"{host}\"]'")),
            "the private case must name the carveout field and the host: {remedy}"
        );
        let literal = EgressError::Network(NetworkGuardError::PrivateHostDenied(host.to_string()));
        assert!(
            egress_remedy(id, host, &literal, Some(&current))
                .is_some_and(|r| r.contains("egress_allow_private"))
        );

        for no_fix in [
            EgressError::DnsFailed {
                host: host.to_string(),
                port: 443,
                reason: "no such host".to_string(),
            },
            EgressError::Network(NetworkGuardError::NoAddresses {
                host: host.to_string(),
                port: 443,
            }),
            EgressError::Network(NetworkGuardError::CloudMetadata {
                host: host.to_string(),
                reason: "metadata endpoint".to_string(),
            }),
            EgressError::PermissionDenied {
                transport: crate::egress::EgressTransport::Http { encrypted: true },
                permission: PluginPermission::HttpClient,
            },
        ] {
            assert!(
                egress_remedy(id, host, &no_fix, Some(&current)).is_none(),
                "no config-set command repairs {no_fix}"
            );
        }
    }

    /// Through the real policy: a host that is granted but not carved out
    /// resolves into loopback space, is refused as a private-network denial,
    /// and the remedy for that refusal names `egress_allow_private`.
    #[tokio::test]
    async fn a_granted_private_host_without_the_carveout_is_pointed_at_allow_private() {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let policy = EgressPolicy::new(&["127.0.0.1".to_string()], &[], &[], 16)
            .expect("a loopback grant is a valid policy");
        let service = EgressHostService::with_private_connection_accounting(
            EgressPolicyResolver::new(move |_| Ok(policy.clone())),
        );
        let request = crate::egress::EgressRequest::new(
            scope.clone(),
            crate::egress::EgressTransport::Http { encrypted: false },
            "127.0.0.1",
            80,
        )
        .expect("a loopback destination is a valid request");
        let error = service
            .authorize(request)
            .await
            .expect_err("granted but not carved out must be refused");
        // A literal loopback host is refused up front as a private host; a
        // granted name that resolves into private space is refused after
        // resolution. Both are the same operator situation.
        assert!(
            matches!(
                error,
                EgressError::Network(
                    NetworkGuardError::PrivateHostDenied(_)
                        | NetworkGuardError::PrivateNetworkDenied { .. }
                )
            ),
            "{error}"
        );
        let current = service.current_grant(&scope);
        let remedy =
            egress_remedy(scope.id(), "127.0.0.1", &error, current.as_ref()).expect("has a fix");
        assert!(remedy.contains("egress_allow_private"), "{remedy}");
    }

    /// The list a remedy command would hand to `config set`, read off the
    /// command the way a POSIX shell would read it.
    fn remedy_list(remedy: &str) -> Vec<String> {
        let argument = remedy
            .split_once("config set ")
            .and_then(|(_, tail)| tail.split_once(' '))
            .map(|(_, argument)| argument)
            .unwrap_or_else(|| panic!("no config-set argument in the remedy: {remedy}"));
        serde_json::from_str(&shell_argument(argument)).expect("the list is JSON")
    }

    /// Resolve one single-quoted shell argument. [`shell_quote`] emits a quoted
    /// run, and for an apostrophe it splices out to a backslash-escaped quote
    /// and back in; anything else after a closing quote is an unterminated
    /// quote, which is exactly the defect here, so this fails loudly there
    /// instead of quietly decoding a truncated list.
    fn shell_argument(raw: &str) -> String {
        let mut out = String::new();
        let mut rest = raw
            .strip_prefix('\'')
            .unwrap_or_else(|| panic!("the argument must open with a quote: {raw}"));
        loop {
            let end = rest
                .find('\'')
                .unwrap_or_else(|| panic!("unterminated quote in the argument: {raw}"));
            out.push_str(&rest[..end]);
            rest = &rest[end + 1..];
            if rest.is_empty() {
                return out;
            }
            rest = rest
                .strip_prefix("\\''")
                .unwrap_or_else(|| panic!("text after the closing quote in the argument: {raw}"));
            out.push('\'');
        }
    }

    /// `config set` replaces a whole list, so a remedy that printed only the
    /// denied host would revoke every other grant, and replacing
    /// `egress_hosts` alone can also strand an existing private carveout
    /// outside the host list and leave the policy invalid. Starting from an
    /// instance with several hosts and a carveout, both remedies must keep
    /// every existing entry, and the lists they would write must still build
    /// a valid policy. The singleton form is shown to fail that check, so the
    /// test would catch a regression to it.
    #[tokio::test]
    async fn a_remedy_keeps_every_existing_grant_and_leaves_a_valid_policy() {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let hosts = vec![
            "api.example.com".to_string(),
            "*.cdn.example.com".to_string(),
            "nas.internal.example".to_string(),
            "127.0.0.1".to_string(),
        ];
        let allow_private = vec!["nas.internal.example".to_string()];
        let policy = EgressPolicy::new(&hosts, &allow_private, &[], 16)
            .expect("the starting grant is a valid policy");
        let service = EgressHostService::with_private_connection_accounting(
            EgressPolicyResolver::new(move |_| Ok(policy.clone())),
        );
        let current = service
            .current_grant(&scope)
            .expect("the current grant resolves");
        // The policy holds its lists normalized, so compare them as sets.
        let sorted = |v: &[String]| {
            let mut v = v.to_vec();
            v.sort();
            v
        };
        assert_eq!(sorted(&current.hosts), sorted(&hosts));
        assert_eq!(sorted(&current.allow_private), sorted(&allow_private));

        // A host outside the grant: refused before any resolution.
        let request = crate::egress::EgressRequest::new(
            scope.clone(),
            crate::egress::EgressTransport::Http { encrypted: true },
            "new.example.com",
            443,
        )
        .expect("a valid destination");
        let error = service
            .authorize(request)
            .await
            .expect_err("an ungranted host is refused");
        assert!(
            matches!(error, EgressError::DestinationNotGranted { .. }),
            "{error}"
        );
        let remedy = egress_remedy(scope.id(), "new.example.com", &error, Some(&current))
            .expect("a missing grant has a fix");
        let written = remedy_list(&remedy);
        for kept in &hosts {
            assert!(written.contains(kept), "{kept} must survive: {remedy}");
        }
        assert!(written.contains(&"new.example.com".to_string()), "{remedy}");
        EgressPolicy::new(&written, &allow_private, &[], 16)
            .expect("the remedied host list keeps the policy valid");
        assert!(
            EgressPolicy::new(&["new.example.com".to_string()], &allow_private, &[], 16).is_err(),
            "the singleton replacement strands the existing carveout"
        );

        // A granted host in private space: the carveout list keeps its entry.
        let request = crate::egress::EgressRequest::new(
            scope.clone(),
            crate::egress::EgressTransport::Http { encrypted: false },
            "127.0.0.1",
            80,
        )
        .expect("a loopback destination is a valid request");
        let error = service
            .authorize(request)
            .await
            .expect_err("granted but not carved out is refused");
        let remedy = egress_remedy(scope.id(), "127.0.0.1", &error, Some(&current))
            .expect("a private address has a fix");
        let written = remedy_list(&remedy);
        assert_eq!(
            sorted(&written),
            sorted(&["nas.internal.example".to_string(), "127.0.0.1".to_string()]),
            "{remedy}"
        );
        EgressPolicy::new(&hosts, &written, &[], 16)
            .expect("the remedied carveout list keeps the policy valid");
    }

    /// Without the current grant in hand there is no safe list to print, so
    /// the remedy says what to do in words and prints no replacement.
    #[test]
    fn without_the_current_grant_the_remedy_prints_no_replacement() {
        let scope = crate::instance::test_scope(
            PluginCapability::Tool,
            "main",
            [PluginPermission::HttpClient],
        );
        let id = scope.id();
        let not_granted = EgressError::DestinationNotGranted {
            instance: "main".to_string(),
            host: "new.example.com".to_string(),
        };
        let private = EgressError::Network(NetworkGuardError::PrivateHostDenied(
            "127.0.0.1".to_string(),
        ));
        for (host, error) in [("new.example.com", not_granted), ("127.0.0.1", private)] {
            let remedy = egress_remedy(id, host, &error, None).expect("still has a fix");
            assert!(!remedy.contains("zeroclaw config set"), "{remedy}");
            assert!(
                remedy.contains("alongside its existing entries"),
                "{remedy}"
            );
            assert!(remedy.contains(host), "{remedy}");
        }
    }

    fn request(uri: &str) -> hyper::Request<WasiBody> {
        let body = http_body_util::Empty::<hyper::body::Bytes>::new()
            .map_err(|_| unreachable!("an empty body cannot fail"))
            .boxed_unsync();
        hyper::Request::builder()
            .uri(uri)
            .body(body)
            .expect("valid fixture request")
    }

    fn config() -> SendTimeouts {
        SendTimeouts {
            connect: Duration::from_secs(1),
            first_byte: Duration::from_secs(1),
            between_bytes: Duration::from_secs(1),
        }
    }

    /// The error of a request answered before any I/O. It is polled once, on a
    /// thread with no async runtime: an outcome that needed a timer, a socket or
    /// a lookup could not resolve there.
    fn denial(mut outcome: SendOutcome) -> ErrorCode {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        match outcome.as_mut().poll(&mut cx) {
            Poll::Ready(Err(code)) => code,
            Poll::Ready(Ok(sent)) => panic!("expected a synchronous denial, got: {sent:?}"),
            Poll::Pending => panic!("expected a synchronous denial, got a pending send"),
        }
    }

    /// An answered request raises the store's response signal, whatever the
    /// answer is, so the channel poll loop asks a guest that left the request
    /// open to collect it. The raise is kept until somebody waits, and it is one
    /// raise, not a level that stays up.
    #[tokio::test]
    async fn an_answered_request_raises_the_response_signal() {
        let responses = crate::component::ResponseSignal::default();
        let mut hooks = hooks(None).with_response_signal(responses.clone());
        assert!(
            tokio::time::timeout(Duration::from_millis(20), responses.raised())
                .await
                .is_err(),
            "nothing has been answered yet"
        );

        let answer = Box::into_pin(hooks.send_request(
            request("http://example.com/"),
            None,
            Box::new(std::future::ready(Ok(()))),
        ));
        assert!(
            answer.await.is_err(),
            "a store with no egress service refuses the request"
        );

        tokio::time::timeout(Duration::from_secs(1), responses.raised())
            .await
            .expect("the answer raised the signal");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), responses.raised())
                .await
                .is_err(),
            "one answer is one raise"
        );
    }

    /// Deny-by-default is answered synchronously, before a task is spawned and
    /// before the host looks anything up. The e2e proves no packet leaves; this
    /// proves the refusal does not even reach the async send path.
    #[test]
    fn a_store_without_an_egress_service_denies_without_spawning() {
        let mut hooks = hooks(None);
        for uri in [
            "http://example.com/",
            "http://127.0.0.1:9/",
            "http://api.internal/",
        ] {
            let response = hooks.dispatch(request(uri), config());
            assert!(
                matches!(denial(response), ErrorCode::InternalError(Some(message)) if message == DENIED_MESSAGE),
                "{uri} must be denied without a granted policy"
            );
        }
    }

    /// A destination the shared boundary cannot even accept as a request host is
    /// refused on the same masked path, not reported as a distinct condition.
    #[test]
    fn a_malformed_request_host_is_denied_without_resolving() {
        let service =
            EgressHostService::with_private_connection_accounting(EgressPolicyResolver::new(
                |_| EgressPolicy::new(&["example.com".to_string()], &[], &[], 4),
            ));
        let mut hooks = hooks(Some(service));
        let response = hooks.dispatch(request("http://exa_mple.com/"), config());
        assert!(matches!(
            denial(response),
            ErrorCode::InternalError(Some(message)) if message == DENIED_MESSAGE
        ));
    }

    fn authority(text: &str) -> hyper::http::uri::Authority {
        text.parse().expect("a valid fixture authority")
    }

    /// The endpoint contract: one authority names exactly one host and port, or
    /// it is not a usable authority.
    ///
    /// The port cases are the reason this helper exists. `port_u16()` cannot
    /// tell "no port" from "a port that is not a `u16`", and the URI validation
    /// an authority actually receives lets the second through, so the old
    /// `unwrap_or(default)` authorized and dialed the scheme default for an
    /// authority the peer would be told was something else.
    #[test]
    fn an_authority_names_one_endpoint_or_none() {
        assert_eq!(
            authority_endpoint(&authority("example.com:8443"), false).unwrap(),
            ("example.com".to_string(), 8443),
            "an explicit in-range port is honoured over the scheme default"
        );
        assert_eq!(
            authority_endpoint(&authority("example.com"), false).unwrap(),
            ("example.com".to_string(), 80)
        );
        assert_eq!(
            authority_endpoint(&authority("example.com"), true).unwrap(),
            ("example.com".to_string(), 443),
            "only an absent port takes the scheme default"
        );
        assert_eq!(
            authority_endpoint(&authority("[::1]:8443"), false).unwrap(),
            ("[::1]".to_string(), 8443),
            "an IPv6 literal keeps its brackets and loses only the port"
        );
        assert_eq!(
            authority_endpoint(&authority("[::1]"), true).unwrap(),
            ("[::1]".to_string(), 443),
            "the colons inside an IPv6 literal are not an explicit port"
        );

        for rejected in [
            // Out of `u16` range, and accepted by authority validation.
            "example.com:99999",
            "example.com:65536",
            // Present but not numeric, and present but empty.
            "example.com:http",
            "example.com:",
            // Userinfo: `host()` drops it, `as_str()` keeps it, so the
            // authorized endpoint and the wire `Host` value would disagree.
            "user@example.com",
            "user:pass@example.com:8443",
            // Trailing root dot: `as_str()`/`host()` keep it for the wire `Host`
            // header, while request-host normalization strips it for policy and
            // resolution, so the two ends would name different endpoints.
            "api.example.",
            "api.example.:8443",
        ] {
            assert!(
                matches!(
                    authority_endpoint(&authority(rejected), false),
                    Err(ErrorCode::HttpRequestUriInvalid)
                ),
                "{rejected:?} names no single endpoint and must be refused"
            );
        }

        // The same host without the trailing dot is a single well-formed
        // endpoint, so the rejection turns on the dot alone.
        assert_eq!(
            authority_endpoint(&authority("api.example"), false).unwrap(),
            ("api.example".to_string(), 80)
        );
    }

    /// Through the hook the guest actually calls: a trailing-dot authority is
    /// refused as a malformed URI rather than authorized under its dot-stripped
    /// form while the wire `Host` header still carries the dot.
    #[test]
    fn a_trailing_dot_authority_is_refused_as_malformed() {
        let service =
            EgressHostService::with_private_connection_accounting(EgressPolicyResolver::new(
                // The dot-stripped host is granted, so a regression that let the
                // dot through would reach authorization rather than fail.
                |_| EgressPolicy::new(&["api.example".to_string()], &[], &[], 4),
            ));
        let mut hooks = hooks(Some(service));
        let response = hooks.dispatch(request("http://api.example./"), config());
        assert!(
            matches!(denial(response), ErrorCode::HttpRequestUriInvalid),
            "a trailing-dot authority must be refused as a malformed URI"
        );
    }

    /// The same contract through the hook the guest actually calls: an
    /// out-of-range port is refused outright rather than quietly redirected to
    /// the scheme default, and the refusal is a URI error rather than a policy
    /// denial — the guest's own URI is the only thing it discloses.
    #[test]
    fn an_out_of_range_port_is_refused_instead_of_defaulted() {
        let service =
            EgressHostService::with_private_connection_accounting(EgressPolicyResolver::new(
                // The scheme default this would have fallen back to is granted,
                // so a regression here reaches the network rather than failing.
                |_| EgressPolicy::new(&["example.com".to_string()], &[], &[], 4),
            ));
        let mut hooks = hooks(Some(service));
        for uri in [
            "http://example.com:99999/",
            "http://user@example.com/",
            "http://user:pass@example.com:8443/",
        ] {
            let response = hooks.dispatch(request(uri), config());
            assert!(
                matches!(denial(response), ErrorCode::HttpRequestUriInvalid),
                "{uri} must be refused as a malformed URI"
            );
        }
    }

    /// A loopback grant with the private carveout and a one-connection ceiling.
    /// The tight ceiling is the point: a slot that leaks on a failed dial makes
    /// the next authorization fail, so the budget is observable.
    ///
    /// Accounting is private to the caller. Connection counts are otherwise
    /// process-wide, and a one-slot ceiling shared with whatever else the test
    /// binary is running concurrently would not be observable at all.
    fn loopback_service() -> EgressHostService {
        EgressHostService::with_private_connection_accounting(EgressPolicyResolver::new(|_| {
            EgressPolicy::new(
                &["127.0.0.1".to_string()],
                &["127.0.0.1".to_string()],
                &[],
                1,
            )
        }))
    }

    /// The connect budget arrives from the guest: `wasi:http`'s
    /// `request-options.set-connect-timeout` reaches `connect_timeout`
    /// unclamped, and `WasiHttpHooks::send_request` accepts whatever
    /// timeouts it is handed. A duration the monotonic clock
    /// cannot represent must therefore fail closed here rather than panic
    /// inside a host function.
    ///
    /// The guest's own ceiling is `Duration::from_nanos(u64::MAX)` — about 585
    /// years, which today's targets *can* represent — so this is a defense of
    /// the hook boundary and of platforms whose clock epoch leaves less room,
    /// not a reproduction of a wasm module that panics the host on demand.
    #[tokio::test]
    async fn an_unrepresentable_connect_budget_fails_closed_instead_of_panicking() {
        let mut hooks = hooks(Some(loopback_service()));
        let config = SendTimeouts {
            connect: Duration::MAX,
            first_byte: Duration::from_secs(1),
            between_bytes: Duration::from_secs(1),
        };

        let outcome = hooks.dispatch(request("http://127.0.0.1:1/"), config).await;
        assert!(
            matches!(outcome, Err(ErrorCode::ConnectionTimeout)),
            "an unrepresentable connect budget must fail closed, got: {outcome:?}"
        );
    }

    /// A full connection budget is reported as a full connection budget.
    ///
    /// The instance's connection ceiling and the operator's destination
    /// allowlist are different refusals with different fixes, and they used to
    /// arrive at the guest as the same masked message. A plugin that ran out of
    /// slots was told its destination was not permitted — an allowlist it could
    /// edit forever without effect, and the reason a plugin author reading that
    /// message concludes the host is recycling a stale connection under them.
    ///
    /// The allowlist denial must stay masked, which
    /// `a_store_without_an_egress_service_denies_without_spawning` and the e2e
    /// deny tests hold; this asserts the other half, that the budget refusal is
    /// no longer wearing that mask.
    #[tokio::test]
    async fn a_full_connection_budget_is_not_reported_as_a_destination_denial() {
        // Bound, never accepted from: the destination has to be dialable for
        // the refusal to be about the budget and nothing else.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let port = listener.local_addr().expect("loopback port").port();

        // `loopback_service` grants 127.0.0.1 with a ceiling of one connection.
        let service = loopback_service();
        let mut hooks = hooks(Some(service.clone()));
        let held = service
            .authorize_addresses(
                EgressRequest::new(
                    hooks.scope.clone(),
                    EgressTransport::Http { encrypted: false },
                    "127.0.0.1",
                    port,
                )
                .expect("a loopback destination is a valid request"),
                [SocketAddr::from(([127, 0, 0, 1], port))],
            )
            .expect("the first connection takes the instance's only slot");

        let outcome = hooks
            .dispatch(request(&format!("http://127.0.0.1:{port}/")), config())
            .await;
        assert!(
            matches!(outcome, Err(ErrorCode::ConnectionLimitReached)),
            "a full instance budget must be reported as such, got: {outcome:?}"
        );

        // Held across the assertion on purpose: the slot must still be taken at
        // the moment the refusal is observed.
        drop(held);
    }

    /// A peer that completes the TCP handshake and then sends nothing.
    ///
    /// Deliberately raw `std::net` on its own thread: what this proves is what
    /// an open, silent socket does to the connect path, and a server framework
    /// would only add machinery that might answer.
    fn stalled_peer() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let port = listener.local_addr().expect("loopback port").port();
        std::thread::spawn(move || {
            let Ok((_stream, _)) = listener.accept() else {
                return;
            };
            // Hold the accepted connection open and silent: a client waiting on
            // a `ServerHello` here waits for as long as the host lets it.
            std::thread::sleep(Duration::from_secs(60));
        });
        port
    }

    /// The whole connect path shares one deadline.
    ///
    /// A peer that accepts TCP and then stalls the TLS negotiation must not be
    /// able to hang the guest's request, and must not keep the instance's
    /// connection slot while it does. The TLS stage carried no timeout of its
    /// own, so this request had no bound at all before the shared deadline.
    ///
    /// Driven on a local runtime rather than `#[tokio::test]` so it can hold the
    /// process-wide environment lock: since plugin HTTPS started reading the
    /// machine store, this request reaches the loader and therefore reads
    /// `SSL_CERT_FILE` and `SSL_CERT_DIR`, which the trust tests replace while
    /// they run. Green CI does not establish that a lock covers a reader that
    /// never takes it.
    #[test]
    fn a_stalled_tls_peer_times_out_within_one_connect_budget() {
        let _lock = env_lock();
        let port = stalled_peer();
        let service = loopback_service();
        let mut hooks = hooks(Some(service.clone()));
        let instance = hooks.scope.id().clone();
        let budget = Duration::from_millis(250);
        let config = SendTimeouts {
            connect: budget,
            first_byte: Duration::from_secs(1),
            between_bytes: Duration::from_secs(1),
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        let started = std::time::Instant::now();
        let outcome = runtime.block_on(async {
            hooks
                .dispatch(request(&format!("https://127.0.0.1:{port}/")), config)
                .await
        });
        let elapsed = started.elapsed();

        assert!(
            matches!(outcome, Err(ErrorCode::ConnectionTimeout)),
            "a stalled TLS negotiation must fail closed as a connect timeout, got: {outcome:?}"
        );
        // Generous enough that a loaded runner cannot flake it, and far tighter
        // than an unbounded stage, which never returns at all.
        assert!(
            elapsed < Duration::from_secs(5),
            "the connect path must not outlive its budget; took {elapsed:?}"
        );
        // Budget composition: authorization, the pinned dial, and the TLS
        // negotiation are charged against one `connect_timeout`, so a failure
        // that crosses several stages costs about one budget, not one each.
        assert!(
            elapsed < 4 * budget,
            "staged budgets would compound; took {elapsed:?} against a {budget:?} budget"
        );
        assert_eq!(
            service.live_connections(&instance),
            0,
            "a timed-out connect must return its slot to the shared budget"
        );
        // The returned slot must also be usable: the ceiling here is one.
        let next = EgressRequest::new(
            hooks.scope.clone(),
            EgressTransport::Http { encrypted: true },
            "127.0.0.1",
            port,
        )
        .expect("a loopback destination is a valid request");
        assert!(
            service
                .authorize_addresses(next, [SocketAddr::from(([127, 0, 0, 1], port))])
                .is_ok(),
            "the instance must be able to dial again after a timed-out connect"
        );
    }

    /// A bound port nobody is listening on any more. Loopback refuses these
    /// immediately, which is what makes the failover case deterministic rather
    /// than dependent on a network that might blackhole instead.
    fn refusing_address() -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let address = listener.local_addr().expect("loopback address");
        drop(listener);
        address
    }

    /// The pin can carry several addresses, and one of them being dead is not a
    /// reason to fail the request: the old unpinned path got that failover from
    /// `TcpStream::connect(authority)` for free.
    ///
    /// Every candidate here comes from one validated destination, so this is
    /// failover inside an already-checked set — the security property is that no
    /// address outside the pin is ever dialed, not that only the first is.
    #[tokio::test]
    async fn the_pinned_dial_fails_over_to_the_next_validated_address() {
        let refusing = refusing_address();
        // Bound and never accepted from: the kernel completes the handshake out
        // of the backlog, which is all a dial needs to succeed.
        let live = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let live_address = live.local_addr().expect("loopback address");
        let deadline = Instant::now() + Duration::from_secs(5);

        let stream = dial_pinned(&[refusing, live_address], deadline)
            .await
            .expect("a dead first address must not fail the whole connect");
        assert_eq!(
            stream.peer_addr().expect("connected peer"),
            live_address,
            "failover must land on the next validated address"
        );

        assert!(
            matches!(
                dial_pinned(&[refusing], deadline).await,
                Err(ErrorCode::ConnectionRefused)
            ),
            "an exhausted candidate list is a refused connect"
        );
        assert!(
            matches!(
                dial_pinned(&[], deadline).await,
                Err(ErrorCode::DnsError(_))
            ),
            "an empty pin is reported as an unresolvable destination"
        );
    }

    /// A first address that never answers, as an IPv6 path that loses SYNs,
    /// does not spend the connect budget the reachable address needs.
    #[tokio::test]
    async fn a_blackholed_first_address_does_not_spend_the_connect_budget() {
        match crate::egress::dial_test_support::blackholed_v6_and_live_v4().await {
            Ok((blackhole, live)) => assert_the_reachable_address_connects(blackhole, live).await,
            Err(reason) => eprintln!("skipped: {reason}"),
        }
    }

    /// The same over IPv4 alone, so a host without an IPv6 loopback still
    /// runs it: `dial_pinned` takes raw addresses, so the blackhole can sit on
    /// a second `127.0.0.1` port.
    #[tokio::test]
    async fn a_blackholed_first_address_does_not_spend_the_connect_budget_over_ipv4() {
        match crate::egress::dial_test_support::blackholed_and_live_v4().await {
            Ok((blackhole, live)) => assert_the_reachable_address_connects(blackhole, live).await,
            Err(reason) => eprintln!("skipped: {reason}"),
        }
    }

    async fn assert_the_reachable_address_connects(
        blackhole: crate::egress::dial_test_support::Blackhole,
        live: std::net::TcpListener,
    ) {
        let live_address = live.local_addr().expect("loopback address");
        let started = Instant::now();

        let stream = dial_pinned(
            &[blackhole.address, live_address],
            started + Duration::from_secs(5),
        )
        .await
        .expect("the reachable address must connect within the budget");

        assert_eq!(stream.peer_addr().expect("connected peer"), live_address);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the silent address held the dial for {:?}",
            started.elapsed()
        );

        // With only the silent address left, the dial fails as a timeout when
        // the budget runs out, however short the guest made it.
        let started = Instant::now();
        let outcome = dial_pinned(&[blackhole.address], started + Duration::from_millis(500)).await;
        assert!(
            matches!(outcome, Err(ErrorCode::ConnectionTimeout)),
            "{outcome:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    /// The dial is bounded by the shared deadline, not by a fresh timeout per
    /// address: a pin full of stalled addresses cannot buy more time than one.
    #[tokio::test]
    async fn an_expired_deadline_stops_the_dial_before_it_tries_an_address() {
        let live = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let live_address = live.local_addr().expect("loopback address");
        let expired = Instant::now() - Duration::from_millis(1);

        assert!(
            matches!(
                dial_pinned(&[live_address], expired).await,
                Err(ErrorCode::ConnectionTimeout)
            ),
            "a spent budget must not fund another attempt"
        );
    }

    /// A live loopback listener that speaks just enough HTTP/1.1 to let a hook
    /// send complete, counting every connection it accepts.
    ///
    /// Deliberately raw `std::net` on its own thread, like the e2e server: this
    /// proves which endpoint the host's client actually dialed, so the listener
    /// adds no framework machinery that might mask the answer.
    fn counting_http_listener() -> (SocketAddr, Arc<AtomicUsize>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let address = listener.local_addr().expect("loopback address");
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counter.fetch_add(1, Ordering::SeqCst);
                // Read just past the request head; the fixture request has no body.
                let mut buf = [0_u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
                let _ = stream.flush();
            }
        });
        (address, hits)
    }

    /// A loopback peer that answers with a response head and the first two of
    /// ten body bytes, then holds every connection open without another byte.
    fn stalling_body_listener() -> u16 {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let port = listener.local_addr().expect("loopback address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                std::thread::spawn(move || {
                    let mut buf = [0_u8; 1024];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nab");
                    let _ = stream.flush();
                    std::thread::sleep(Duration::from_secs(30));
                });
            }
        });
        port
    }

    /// A guest that sets no timeout gets the shared connect default, well under
    /// the plugin call deadline, and for the two response stages the one
    /// `wasi:http` applied for it through wasmtime 47. A timeout the guest sets
    /// is used as it is, shorter or longer than the default.
    #[test]
    fn unset_timeouts_take_the_connect_default_and_the_earlier_stage_timeouts() {
        let default = Duration::from_secs(600);
        assert_eq!(
            SendTimeouts::from_options(None),
            SendTimeouts {
                connect: crate::egress::DEFAULT_CONNECT_TIMEOUT,
                first_byte: default,
                between_bytes: default,
            }
        );
        for connect in [Duration::from_secs(2), Duration::from_secs(60)] {
            let connect_only = RequestOptions {
                connect_timeout: Some(connect),
                ..RequestOptions::default()
            };
            assert_eq!(
                SendTimeouts::from_options(Some(connect_only)),
                SendTimeouts {
                    connect,
                    first_byte: default,
                    between_bytes: default,
                }
            );
        }
    }

    /// A response body that stops arriving fails with `connection-read-timeout`
    /// after the between-bytes timeout, as `wasi:http` did itself through
    /// wasmtime 47. From 48 this timeout lives in the send path, so without it a
    /// peer could hold a guest's read, and the instance's connection slot, open
    /// for as long as it liked.
    #[tokio::test]
    async fn a_response_body_that_stalls_between_frames_times_out() {
        let port = stalling_body_listener();
        let mut hooks = hooks(Some(loopback_service()));
        let timeouts = SendTimeouts {
            connect: Duration::from_secs(5),
            first_byte: Duration::from_secs(5),
            between_bytes: Duration::from_millis(200),
        };
        let SentResponse {
            response,
            worker: _connection,
        } = hooks
            .dispatch(request(&format!("http://127.0.0.1:{port}/")), timeouts)
            .await
            .expect("the response head arrives");
        let mut body = response.into_body();

        let first = body
            .frame()
            .await
            .expect("a first frame")
            .expect("the bytes the peer did send");
        assert_eq!(first.into_data().expect("a data frame"), "ab");

        let started = std::time::Instant::now();
        let stalled = body
            .frame()
            .await
            .expect("a stalled body ends in an error, not end-of-body");
        let elapsed = started.elapsed();
        assert!(
            matches!(
                stalled,
                Err(wasmtime_wasi_http::Error::ConnectionReadTimeout)
            ),
            "a stalled body must time out between bytes, got: {stalled:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(150) && elapsed < Duration::from_secs(3),
            "the timeout must fire on the between-bytes budget, took {elapsed:?}"
        );
    }

    /// Through the hook `wasi:http` actually calls, the connection task handed
    /// back holds the instance's connection slot for as long as `wasi:http`
    /// keeps it, which is while the response body is being read, and dropping
    /// it frees the slot.
    #[tokio::test]
    async fn the_connection_task_holds_the_slot_until_wasi_http_drops_it() {
        let port = stalling_body_listener();
        let uri = format!("http://127.0.0.1:{port}/");
        // One connection slot for the instance.
        let mut hooks = hooks(Some(loopback_service()));

        let (response, io) =
            Pin::from(hooks.send_request(request(&uri), None, Box::new(async { Ok(()) })))
                .await
                .expect("a granted loopback destination answers");
        assert!(
            matches!(
                hooks.dispatch(request(&uri), config()).await,
                Err(ErrorCode::ConnectionLimitReached)
            ),
            "the open connection must still hold the only slot"
        );

        drop(response);
        drop(io);
        // Aborting the connection task takes effect on the runtime's next turn.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            match hooks.dispatch(request(&uri), config()).await {
                Ok(_) => break,
                Err(ErrorCode::ConnectionLimitReached) if std::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                other => panic!("the slot must be free once the task is dropped, got: {other:?}"),
            }
        }
    }

    /// `wasi:http` receives exactly the codes the hook chose. The denial is
    /// answered before any I/O, so it resolves on its first poll with no async
    /// runtime at all.
    #[test]
    fn wasi_http_receives_the_error_codes_the_hook_chose() {
        let mut hooks = hooks(None);
        let mut sent = Pin::from(hooks.send_request(
            request("http://example.com/"),
            None,
            Box::new(async { Ok(()) }),
        ));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let Poll::Ready(Err(error)) = sent.as_mut().poll(&mut cx) else {
            panic!("a store without an egress service must be refused on the first poll");
        };
        assert!(
            matches!(&error, wasmtime_wasi_http::Error::InternalError(Some(message)) if message == DENIED_MESSAGE),
            "the masked denial must reach wasi:http unchanged, got: {error:?}"
        );
        assert!(matches!(
            wasmtime_wasi_http::Error::from(dns_failure()),
            wasmtime_wasi_http::Error::DnsError { rcode: Some(ref rcode), info_code: Some(0) }
                if rcode == "address not available"
        ));
        assert!(matches!(
            wasmtime_wasi_http::Error::from(connection_limit_reached()),
            wasmtime_wasi_http::Error::ConnectionLimitReached
        ));
    }

    /// The pin holds across a changing resolver: the hook dials only the address
    /// set validated during authorization, never a later resolution.
    ///
    /// This is the crown-jewel property of the pinned send path, exercised at
    /// the real `send_request` boundary rather than at `dial_pinned` in
    /// isolation. `authorize` performs the one resolution and pins listener A;
    /// the resolver is then armed to answer with listener B on any *second*
    /// call. A regression that re-resolved before connecting — the DNS-rebinding
    /// / TOCTOU window pinning closes — would consult that second answer and land
    /// on B.
    ///
    /// Both listeners are loopback, so the address-class verdict treats them
    /// identically: the class check cannot be what keeps the connection off B.
    /// The *only* thing that can is the pin, so B asserts it is never dialed.
    /// The request port matches A's port so the pinned answer passes the
    /// resolved-address port check, and the host is a public name so nothing but
    /// the pin selects which loopback endpoint is reached.
    ///
    /// The name is under the reserved `.invalid` TLD (RFC 6761), which no
    /// resolver can answer. That covers the other way to regress: dialing by
    /// name (`TcpStream::connect((host, port))`), which re-resolves through the
    /// system resolver and never reaches the test resolver at all. With a real
    /// name that mutation would fail only if live DNS happened not to return
    /// listener A. Under `.invalid` it fails on every machine, online or not.
    /// The resolver's call count then pins the other half: `authorize` resolves
    /// exactly once.
    #[tokio::test]
    async fn the_hook_dials_only_the_pinned_answer_not_a_later_resolution() {
        let (pinned, pinned_hits) = counting_http_listener();
        let (rebind, rebind_hits) = counting_http_listener();

        // A resolver whose answer changes between calls: the first resolution —
        // the one `authorize` pins — is A; any later resolution is B. The switch
        // is a deterministic counter, so nothing depends on DNS or address order.
        let calls = Arc::new(AtomicUsize::new(0));
        let resolutions = Arc::clone(&calls);
        let resolver = move |_host: &str, _port: u16| {
            if resolutions.fetch_add(1, Ordering::SeqCst) == 0 {
                vec![pinned]
            } else {
                vec![rebind]
            }
        };
        let service = EgressHostService::with_test_resolver(
            EgressPolicyResolver::new(|_| {
                // The public name is granted, and the private carveout is what
                // lets its (loopback) resolved address pass the class check —
                // the same carveout every loopback destination here needs.
                EgressPolicy::new(
                    &["rebind.invalid".to_string()],
                    &["rebind.invalid".to_string()],
                    &[],
                    4,
                )
            }),
            resolver,
        );
        let mut hooks = hooks(Some(service));

        let outcome = hooks
            .dispatch(
                request(&format!("http://rebind.invalid:{}/", pinned.port())),
                config(),
            )
            .await;

        assert!(
            outcome.is_ok(),
            "the pinned destination must be reachable; got: {outcome:?}"
        );
        assert_eq!(
            pinned_hits.load(Ordering::SeqCst),
            1,
            "the connection must land on the pinned answer"
        );
        assert_eq!(
            rebind_hits.load(Ordering::SeqCst),
            0,
            "a re-resolved answer must never be dialed: the pin is the only \
             address set the hook may use"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the name must be resolved exactly once, by authorization"
        );
    }

    #[test]
    fn denial_message_names_the_policy_and_leaks_no_host() {
        let ErrorCode::InternalError(Some(message)) = denied() else {
            panic!("denial must carry a message");
        };
        assert!(message.contains("egress policy"), "{message}");
        assert!(!message.contains("127.0.0.1"), "{message}");
    }

    // ── trust anchors ────────────────────────────────────────────

    /// Serializes the tests that set the trust environment.
    ///
    /// `SSL_CERT_FILE` and `SSL_CERT_DIR` are process-wide, so two of these
    /// running at once would each observe the other's roots. Every test below
    /// that touches them takes this first and holds it for the whole test,
    /// which is why they drive their own runtime rather than being
    /// `#[tokio::test]`: a lock held across an await is a clippy denial, and
    /// `block_on` keeps the guard on the synchronous side.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Sets an environment variable and restores the previous value on drop.
    struct EnvGuard {
        key: &'static str,
        original: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: Option<&std::path::Path>) -> Self {
            let original = std::env::var_os(key);
            match value {
                // SAFETY: the process-wide env lock above is held for the whole
                // lifetime of every guard, so no other test reads or writes the
                // environment while this runs.
                Some(path) => unsafe { std::env::set_var(key, path) },
                // SAFETY: as above.
                None => unsafe { std::env::remove_var(key) },
            }
            Self { key, original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match self.original.take() {
                // SAFETY: as in `set`; the env lock outlives every guard.
                Some(value) => unsafe { std::env::set_var(self.key, value) },
                // SAFETY: as above.
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    /// A private certificate authority and one leaf it signed, in the forms the
    /// two ends need: PEM for the machine store, DER for verification, and a
    /// server configuration for the one test that opens a real connection.
    struct TlsFixture {
        ca_pem: String,
        leaf_der: rustls::pki_types::CertificateDer<'static>,
        server_config: rustls::ServerConfig,
    }

    fn tls_fixture(server_san: &str) -> TlsFixture {
        tls_fixture_signed_by(server_san, &rcgen::KeyPair::generate().expect("a CA key"))
    }

    fn tls_fixture_signed_by(server_san: &str, ca_key: &rcgen::KeyPair) -> TlsFixture {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
        use rustls::pki_types::PrivatePkcs8KeyDer;

        let mut ca_params = CertificateParams::new(vec!["ZeroClaw plugin egress test CA".into()])
            .expect("CA params");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert =
            rcgen::CertifiedIssuer::self_signed(ca_params, ca_key).expect("a self-signed CA");

        let server_key = KeyPair::generate().expect("a leaf key");
        let mut server_params =
            CertificateParams::new(vec![server_san.to_string()]).expect("leaf params");
        server_params.is_ca = IsCa::NoCa;
        let server_cert = server_params
            .signed_by(&server_key, &ca_cert)
            .expect("a leaf signed by the CA");

        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![server_cert.der().clone()],
                PrivatePkcs8KeyDer::from(server_key.serialize_der()).into(),
            )
            .expect("a server configuration");

        TlsFixture {
            ca_pem: ca_cert.pem(),
            leaf_der: server_cert.der().clone(),
            server_config,
        }
    }

    /// Verify one leaf against the assembled trust anchors without opening a
    /// connection.
    ///
    /// This is the same decision the handshake makes — the verifier rustls
    /// builds from a `RootCertStore` is the one a `ClientConfig` built from the
    /// same store uses — reached without a socket. Trust questions are answered
    /// deterministically here, and the one test that does connect is left to
    /// prove the transport rather than the policy.
    fn verify_leaf(
        anchors: TrustAnchors,
        leaf: &rustls::pki_types::CertificateDer<'_>,
        server_name: &str,
    ) -> Result<(), rustls::Error> {
        use rustls::client::danger::ServerCertVerifier;
        use rustls::pki_types::{ServerName, UnixTime};

        let verifier = rustls::client::WebPkiServerVerifier::builder(Arc::new(anchors.store))
            .build()
            .expect("a verifier over a non-empty trust store");
        let name = ServerName::try_from(server_name)
            .expect("a fixture server name")
            .to_owned();
        verifier
            .verify_server_cert(leaf, &[], &name, &[], UnixTime::now())
            .map(|_| ())
    }

    /// Write a CA to a temporary file and point the machine store at it.
    ///
    /// Returned together because the guard must outlive nothing longer than the
    /// file it names: dropping the file first would leave the environment
    /// pointing at a path that no longer exists.
    fn machine_store(ca_pem: &str) -> (tempfile::NamedTempFile, EnvGuard, EnvGuard) {
        let file = tempfile::NamedTempFile::new().expect("a temporary CA file");
        std::fs::write(file.path(), ca_pem).expect("write the CA");
        // The directory variable is cleared as well: the loader reads it first,
        // and a value inherited from the runner would decide the answer instead
        // of the file this test wrote.
        let dir = EnvGuard::set("SSL_CERT_DIR", None);
        let path = EnvGuard::set("SSL_CERT_FILE", Some(file.path()));
        (file, path, dir)
    }

    /// A TLS peer that answers one request per connection with a bare 200.
    ///
    /// Raw `std::net` with rustls' synchronous stream, matching the plaintext
    /// listener above: what these tests need proved is which certificates the
    /// client accepts, and an HTTP server framework would only add machinery
    /// between the handshake and the assertion.
    fn tls_listener(server_config: rustls::ServerConfig) -> (SocketAddr, Arc<AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::TlsAcceptor;

        let completed = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&completed);
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a listener runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind a loopback peer");
                sender
                    .send(listener.local_addr().expect("loopback address"))
                    .expect("hand the address back");
                let acceptor = TlsAcceptor::from(Arc::new(server_config));
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        break;
                    };
                    // A client that rejects the certificate never completes the
                    // handshake, so the counter stays where it was. That is what
                    // makes it evidence of a verified peer rather than of an
                    // accepted connection.
                    let Ok(mut stream) = acceptor.accept(socket).await else {
                        continue;
                    };
                    let mut buffer = [0_u8; 1024];
                    if stream.read(&mut buffer).await.is_err() {
                        continue;
                    }
                    counter.fetch_add(1, Ordering::SeqCst);
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK
Content-Length: 2
Connection: close

ok",
                        )
                        .await;
                    let _ = stream.shutdown().await;
                }
            });
        });
        let address = receiver
            .recv()
            .expect("the listener must publish its address");
        (address, completed)
    }

    fn tls_config() -> SendTimeouts {
        SendTimeouts {
            connect: Duration::from_secs(5),
            first_byte: Duration::from_secs(5),
            between_bytes: Duration::from_secs(5),
        }
    }

    /// Drive one authorized HTTPS request to a loopback port and return what
    /// the guest would have received.
    fn https_outcome(port: u16) -> Result<SentResponse, ErrorCode> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        runtime.block_on(async move {
            let mut hooks = hooks(Some(loopback_service()));
            hooks
                .dispatch(request(&format!("https://127.0.0.1:{port}/")), tls_config())
                .await
        })
    }

    fn root_subjects(store: &rustls::RootCertStore) -> std::collections::HashSet<Vec<u8>> {
        store
            .roots
            .iter()
            .map(|root| root.subject.as_ref().to_vec())
            .collect()
    }

    /// Adding the machine's roots must not cost the bundled ones.
    ///
    /// Asserted by membership rather than by count: a change that swapped one
    /// root program for another of the same size would leave a count assertion
    /// green while every public endpoint stopped verifying.
    #[test]
    fn the_bundled_root_program_stays_in_the_trust_store() {
        let _lock = env_lock();
        let anchors = build_trust_anchors();

        assert!(
            !webpki_roots::TLS_SERVER_ROOTS.is_empty(),
            "the bundled root program must not be empty, or this test proves nothing"
        );
        let subjects = root_subjects(&anchors.store);
        for root in webpki_roots::TLS_SERVER_ROOTS {
            assert!(
                subjects.contains(root.subject.as_ref()),
                "a bundled root was dropped from the trust store"
            );
        }
    }

    /// The operator's own certificate authority reaches the plugin path.
    #[test]
    fn a_root_from_the_machine_store_joins_the_bundled_program() {
        let _lock = env_lock();
        let fixture = tls_fixture("127.0.0.1");
        let (_file, _path, _dir) = machine_store(&fixture.ca_pem);

        let anchors = build_trust_anchors();

        assert_eq!(
            anchors.read_errors, 0,
            "a readable single-certificate store must produce no errors"
        );
        assert_eq!(
            anchors.native_added, 1,
            "the machine's one root must be added, not skipped"
        );
        assert_eq!(
            anchors.native_rejected, 0,
            "a well-formed root must not be rejected"
        );
        assert_eq!(
            anchors.store.len(),
            webpki_roots::TLS_SERVER_ROOTS.len() + 1,
            "the store must hold the bundled program plus the machine's root"
        );
    }

    /// A machine store that cannot be read must not cost the reach the host
    /// already has. This is the regression that keeps the change additive: a
    /// version that failed closed here would take plugin HTTPS away from every
    /// machine without a readable store.
    #[test]
    fn an_unreadable_machine_store_leaves_the_bundled_program_intact() {
        let _lock = env_lock();
        let missing = std::path::Path::new("/nonexistent/zeroclaw-plugin-egress-roots.pem");
        let _dir = EnvGuard::set("SSL_CERT_DIR", None);
        let _path = EnvGuard::set("SSL_CERT_FILE", Some(missing));

        let anchors = build_trust_anchors();

        assert!(
            anchors.read_errors > 0,
            "an unreadable store must be reported, not silently treated as empty"
        );
        assert_eq!(anchors.native_added, 0, "nothing was readable to add");
        assert_eq!(
            anchors.store.len(),
            webpki_roots::TLS_SERVER_ROOTS.len(),
            "the bundled program must survive an unreadable machine store"
        );
    }

    /// The other half of the same contract: trusting the machine's roots must
    /// not mean trusting anything else.
    #[test]
    fn a_certificate_from_an_untrusted_authority_is_still_refused() {
        let _lock = env_lock();
        let trusted = tls_fixture("127.0.0.1");
        let stranger = tls_fixture("127.0.0.1");
        // The store holds the trusted CA; the leaf was signed by an authority
        // that is in no store at all.
        let (_file, _path, _dir) = machine_store(&trusted.ca_pem);

        let verdict = verify_leaf(build_trust_anchors(), &stranger.leaf_der, "127.0.0.1");

        assert!(
            verdict.is_err(),
            "a leaf from an unknown issuer must not verify"
        );
    }

    /// Hostname verification stays in force: a trusted issuer is not a licence
    /// to answer for a name the certificate does not carry.
    #[test]
    fn a_certificate_for_another_name_is_still_refused() {
        let _lock = env_lock();
        let ca_key = rcgen::KeyPair::generate().expect("a CA key");
        let trusted = tls_fixture_signed_by("127.0.0.1", &ca_key);
        let mismatched = tls_fixture_signed_by("other.example.com", &ca_key);
        let (_file, _path, _dir) = machine_store(&trusted.ca_pem);

        // Same issuer, same store, and the only difference is the name the
        // certificate was issued for.
        let matching = verify_leaf(build_trust_anchors(), &trusted.leaf_der, "127.0.0.1");
        let mismatch = verify_leaf(build_trust_anchors(), &mismatched.leaf_der, "127.0.0.1");

        assert!(
            matching.is_ok(),
            "the control must verify, or the mismatch below proves nothing: {matching:?}"
        );
        assert!(
            mismatch.is_err(),
            "a name mismatch must not verify under a trusted issuer"
        );
    }

    /// The whole point, stated as the verifier sees it: a leaf issued by an
    /// authority this machine trusts, and by nothing bundled, verifies.
    ///
    /// The negative control is the same leaf against the bundled program alone,
    /// which is what the host trusted before this change. Without it the test
    /// would pass on a build that ignored the machine store entirely.
    #[test]
    fn a_certificate_from_a_machine_root_verifies_against_the_assembled_anchors() {
        let _lock = env_lock();
        let fixture = tls_fixture("127.0.0.1");

        let bundled_only = {
            let _dir = EnvGuard::set("SSL_CERT_DIR", None);
            let empty = tempfile::NamedTempFile::new().expect("an empty store");
            let _path = EnvGuard::set("SSL_CERT_FILE", Some(empty.path()));
            verify_leaf(build_trust_anchors(), &fixture.leaf_der, "127.0.0.1")
        };
        let with_machine_root = {
            let (_file, _path, _dir) = machine_store(&fixture.ca_pem);
            verify_leaf(build_trust_anchors(), &fixture.leaf_der, "127.0.0.1")
        };

        assert!(
            bundled_only.is_err(),
            "the bundled program alone must not know this private CA, or the              positive case below proves nothing"
        );
        assert!(
            with_machine_root.is_ok(),
            "a leaf from a root this machine trusts must verify: {with_machine_root:?}"
        );
    }

    /// End to end over the real send path: the same certificate, this time
    /// through a socket, a handshake, and the rustls-to-hyper adaptation.
    ///
    /// This is the first test on this path to open a *successful* HTTPS
    /// request. Until it existed, a regression in the server name conversion or
    /// in that adaptation could have left every TLS test green while no HTTPS
    /// request worked at all.
    ///
    /// It is the one test here that touches the network, which is also why the
    /// trust decisions above are proved without one: on a workstation running a
    /// TLS-inspecting product this connection is reset by the inspector rather
    /// than by anything in this crate, which is the very failure mode this
    /// change exists to fix.
    #[test]
    fn a_certificate_from_a_machine_root_completes_a_real_handshake() {
        let _lock = env_lock();
        let fixture = tls_fixture("127.0.0.1");
        let (_file, _path, _dir) = machine_store(&fixture.ca_pem);
        let (address, handshakes) = tls_listener(fixture.server_config);

        let outcome = https_outcome(address.port());

        assert!(
            outcome.is_ok(),
            "a certificate from a trusted machine root must verify; got: {outcome:?}"
        );
        assert_eq!(
            handshakes.load(Ordering::SeqCst),
            1,
            "the peer must have completed one handshake and answered it"
        );
    }

    /// Installs a delay ahead of the trust-store read and removes it on drop.
    ///
    /// The injected loader the review asked for: it makes the read slow without
    /// touching the machine's real store, so a case can time a waiter against a
    /// read that has not finished.
    struct AssemblyDelay;

    impl AssemblyDelay {
        fn set(delay: Duration) -> Self {
            *ASSEMBLY_DELAY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(delay);
            Self
        }
    }

    impl Drop for AssemblyDelay {
        fn drop(&mut self) {
            *ASSEMBLY_DELAY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        }
    }

    /// A loopback peer that counts the connections it accepts and then holds
    /// them open.
    ///
    /// The counter is the evidence: a request that never dials leaves it at
    /// zero, which is what distinguishes "gave up before opening a socket" from
    /// "opened one and gave up afterwards".
    fn counting_peer() -> (u16, Arc<AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback peer");
        let port = listener.local_addr().expect("loopback port").port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                counter.fetch_add(1, Ordering::SeqCst);
                // Held open and silent, so an accepted connection stays
                // countable for the length of the test.
                std::thread::sleep(Duration::from_secs(30));
                drop(stream);
            }
        });
        (port, accepted)
    }

    /// A cold trust-store read must not be paid for with a socket and a leased
    /// connection slot.
    ///
    /// The assembly used to run inline, after the dial, with the lease already
    /// held and no await point between: a slow machine store held a runtime
    /// worker, kept the socket, and kept the instance's slot past the deadline
    /// that was supposed to bound them. This is that regression. The peer counts
    /// what it accepts, so moving the assembly back after `dial_pinned` fails
    /// this case on the connection count rather than only on timing.
    #[test]
    fn a_slow_trust_store_read_expires_before_a_socket_is_opened() {
        let _lock = env_lock();
        let fixture = tls_fixture("127.0.0.1");
        // A store nobody has assembled yet: the temporary path is unique per
        // run, so this request takes the cache's miss branch.
        let (_file, _path, _dir) = machine_store(&fixture.ca_pem);
        let _delay = AssemblyDelay::set(Duration::from_millis(1_500));
        let (port, accepted) = counting_peer();

        let service = loopback_service();
        let mut hooks = hooks(Some(service.clone()));
        let instance = hooks.scope.id().clone();
        let budget = Duration::from_millis(150);
        let config = SendTimeouts {
            connect: budget,
            first_byte: Duration::from_secs(1),
            between_bytes: Duration::from_secs(1),
        };

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        let (outcome, elapsed) = runtime.block_on(async move {
            let started = std::time::Instant::now();
            let outcome = hooks
                .dispatch(request(&format!("https://127.0.0.1:{port}/")), config)
                .await;
            (outcome, started.elapsed())
        });

        assert!(
            matches!(outcome, Err(ErrorCode::ConnectionTimeout)),
            "a trust store slower than the budget must fail closed as a connect timeout, got: {outcome:?}"
        );
        assert!(
            elapsed < 4 * budget,
            "the guest must be released on its own deadline, not on the store read; took {elapsed:?} against a {budget:?} budget"
        );
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            0,
            "the deadline expired before the trust store landed, so nothing may have been dialed"
        );
        assert_eq!(
            service.live_connections(&instance),
            0,
            "a request that gives up while assembling trust must return its slot"
        );
    }

    /// A waiter that gives up must not take the read with it.
    ///
    /// `connect_timeout` is the guest's own number. If the assembly were driven
    /// by whoever happens to be waiting, a guest with a short timeout would
    /// cancel it every time and every request on the process would re-read the
    /// machine store, which is a worse outcome than the blocking call this
    /// change replaced. The assembly therefore runs as its own task and the slot
    /// keeps its handle; this proves the value lands anyway.
    #[test]
    fn a_timed_out_waiter_leaves_the_assembly_running() {
        let _lock = env_lock();
        let fixture = tls_fixture("127.0.0.1");
        let (_file, _path, _dir) = machine_store(&fixture.ca_pem);
        let delay = Duration::from_millis(600);
        let _delay = AssemblyDelay::set(delay);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        runtime.block_on(async move {
            let gave_up = plugin_tls_config(Instant::now() + Duration::from_millis(50)).await;
            assert!(
                matches!(gave_up, Err(ErrorCode::ConnectionTimeout)),
                "the first waiter must be released on its deadline, got: {gave_up:?}"
            );

            // Well past the injected delay: the abandoned read has had time to
            // finish and publish into the slot.
            tokio::time::sleep(delay * 3).await;

            let started = std::time::Instant::now();
            let config = plugin_tls_config(Instant::now() + Duration::from_millis(50)).await;
            assert!(
                config.is_ok(),
                "the abandoned assembly must have populated the slot, got: {config:?}"
            );
            assert!(
                started.elapsed() < Duration::from_millis(50),
                "the second request must be served from the slot, not by reading the store again; took {:?}",
                started.elapsed()
            );
        });
    }

    /// The assembly names plugin TLS's provider instead of resolving the
    /// process-level default, so its first run cannot panic in a build that
    /// compiles in more than one provider without installing a default, and
    /// plugin HTTPS never adopts a default an embedder chose.
    ///
    /// Deliberately free of `tls_fixture`, whose server side resolves the
    /// process default: this test must also run in such a build.
    #[test]
    fn the_trust_assembly_selects_ring_without_a_process_default() {
        let _lock = env_lock();
        // A store nobody has assembled yet: the temporary path is unique per
        // run, so this request takes the cache's miss branch.
        let empty = tempfile::NamedTempFile::new().expect("an empty machine store");
        let _dir = EnvGuard::set("SSL_CERT_DIR", None);
        let _path = EnvGuard::set("SSL_CERT_FILE", Some(empty.path()));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a test runtime");
        let config = runtime
            .block_on(async { plugin_tls_config(Instant::now() + Duration::from_secs(10)).await })
            .expect("the assembly must publish a configuration");

        let provider = config.crypto_provider();
        let groups = |groups: &[&'static dyn rustls::crypto::SupportedKxGroup]| {
            groups.iter().map(|group| group.name()).collect::<Vec<_>>()
        };
        assert_eq!(
            groups(&provider.kx_groups),
            groups(rustls::crypto::ring::DEFAULT_KX_GROUPS),
            "ring's key-exchange groups, not another provider's"
        );
        if let Some(process_default) = rustls::crypto::CryptoProvider::get_default() {
            assert!(
                !Arc::ptr_eq(provider, process_default),
                "the assembly must own its provider rather than share the process default"
            );
        }
    }

    /// A store that was read in part is not a store that added nothing.
    ///
    /// A readable `SSL_CERT_FILE` beside an unreadable `SSL_CERT_DIR` produces
    /// roots and errors in the same pass, and the operator-facing line used to
    /// call that "the platform trust store added nothing", sending whoever read
    /// it to look for roots that are already in the verifier. Asserted on the
    /// classifier directly because the branch is otherwise reachable only
    /// through a global log subscriber.
    #[test]
    fn a_partly_read_platform_store_is_not_reported_as_bundled_only() {
        let anchors = |native_added, read_errors| TrustAnchors {
            store: rustls::RootCertStore::empty(),
            native_added,
            native_rejected: 0,
            read_errors,
        };

        assert_eq!(
            trust_verdict(&anchors(7, 1)),
            TrustVerdict::Partial,
            "roots added alongside a read error is a partial read, not an empty one"
        );
        assert_eq!(
            trust_verdict(&anchors(0, 1)),
            TrustVerdict::BundledOnly,
            "nothing readable means the bundled program is all that is trusted"
        );
        assert_eq!(
            trust_verdict(&anchors(0, 0)),
            TrustVerdict::BundledOnly,
            "an empty store contributes nothing, however cleanly it was read"
        );
        assert_eq!(
            trust_verdict(&anchors(3, 0)),
            TrustVerdict::Complete,
            "roots with no read errors is a whole store"
        );
    }
}

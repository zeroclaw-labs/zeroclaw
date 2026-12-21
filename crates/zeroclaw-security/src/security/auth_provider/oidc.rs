//! The `oidc.<alias>` auth provider: verifies a presented bearer token
//! against ONE configured issuer — offline (JWKS signature validation) or
//! online (RFC 7662 introspection) — and emits the verified
//! [`AuthenticatedIdentity`] for the shared principal resolver.
//!
//! Contract boundaries (RFC 7141 Rev 8):
//! - The provider verifies credentials into identities. It never touches
//!   permission profiles or grants — claim-to-profile mapping belongs to
//!   the resolver.
//! - Only access tokens authenticate the bearer path. A token carrying the
//!   ID-token `nonce` marker is rejected even when its signature, issuer,
//!   and audience are valid; the bearer profile also requires an RFC 9068
//!   typed access token.
//! - Offline (JWKS) validation cannot see revocation, so the identity's
//!   expiry is capped at the earlier of the token `exp` and
//!   `max_auth_lifetime_secs`. Introspection identities carry a
//!   `revalidate_by` deadline instead; once it passes, the next privileged
//!   operation must re-verify or fail closed.
//! - JWKS refresh is bounded: an unknown `kid` may trigger at most one
//!   fetch per cooldown window, so a stream of bad tokens cannot hammer
//!   the IdP. One fetch runs at a time: a check that needs the keys while
//!   a fetch is in flight waits for that fetch and gets its result.
//! - Actor class (human vs. service) is declared, never inferred from the
//!   `sub`/`client_id` relationship: `service_clients` and
//!   `interactive_clients` classify by verified `client_id`, and
//!   `actor_claim` classifies a client that issues both kinds of token.
//!   A token with no declaration and no configured claim evidence, or with
//!   evidence contradicting its declaration, is denied.
//! - Every ambiguity — unreachable issuer, malformed token, missing
//!   claims, unmatched audience — is a denial, never a fallback.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use tokio::sync::watch;
use zeroclaw_api::principal::{
    AuthMethod, AuthOutcome, AuthenticatedIdentity, DenyReason, IdentitySubject,
};
use zeroclaw_config::schema::{
    DEFAULT_OIDC_CLIENT_ID_CLAIM, OidcActorKind, OidcConfig, OidcValidation,
};

use super::{AuthProvider, Credential};

/// Allowed skew between our clock and the IdP's when checking `exp`/`nbf`.
const CLOCK_LEEWAY_SECS: u64 = 30;

/// Minimum interval between JWKS refreshes triggered by unknown key ids.
const JWKS_REFRESH_COOLDOWN: Duration = Duration::from_secs(30);

/// A known key is still refreshed periodically, so a same-`kid` rotation or
/// removal cannot remain trusted indefinitely.
const JWKS_CACHE_TTL: Duration = Duration::from_secs(300);

/// Bound all untrusted OIDC metadata and introspection payloads, even when a
/// peer omits Content-Length or uses chunked transfer encoding. Shared with
/// the enrollment sibling, which reads the same untrusted IdP documents and
/// bounds them to the same ceiling.
pub(super) const MAX_OIDC_RESPONSE_BYTES: usize = 1024 * 1024;

/// A JWKS is an untrusted network document; cap its key cardinality before
/// materializing the selection map.
const MAX_JWKS_KEYS: usize = 64;

#[derive(Debug, Clone, Deserialize)]
struct Discovery {
    /// The discovery document's own issuer assertion. OIDC Discovery
    /// requires it; it must equal the configured issuer or the document is
    /// not ours to trust.
    issuer: Option<String>,
    jwks_uri: Option<String>,
    introspection_endpoint: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Jwk {
    #[serde(default)]
    kid: Option<String>,
    kty: String,
    #[serde(default)]
    alg: Option<String>,
    #[serde(rename = "use", default)]
    key_use: Option<String>,
    #[serde(default)]
    key_ops: Vec<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
    #[serde(default)]
    x: Option<String>,
    #[serde(default)]
    y: Option<String>,
    #[serde(default)]
    crv: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwkSet {
    keys: Vec<Jwk>,
}

#[derive(Debug, Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    typ: Option<String>,
}

/// The standard claims this provider checks. The full verified claim map
/// is carried separately on the emitted identity for the resolver's
/// claim-path mapping.
#[derive(Debug, Default, Deserialize)]
struct Claims {
    #[serde(default)]
    active: Option<bool>,
    #[serde(default)]
    iss: Option<String>,
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    aud: Option<serde_json::Value>,
    #[serde(default)]
    exp: Option<u64>,
    #[serde(default)]
    iat: Option<u64>,
    #[serde(default)]
    nbf: Option<u64>,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
    /// Issuer-specific purpose markers (Keycloak `typ`, Cognito
    /// `token_use`). Not standardized, so absence proves nothing; a present
    /// marker naming anything but an access token is a denial.
    #[serde(default)]
    typ: Option<String>,
    #[serde(default)]
    token_use: Option<String>,
    #[serde(default)]
    acr: Option<String>,
    #[serde(default)]
    amr: Option<Vec<String>>,
    /// ID-token marker (OIDC Core echoes the auth-request nonce into ID
    /// tokens, never into access tokens). Presence ⇒ wrong token purpose.
    #[serde(default)]
    nonce: Option<serde_json::Value>,
}

/// Which validation path produced the claims — it changes which absent
/// claims are acceptable and how the identity's lifetime is bounded.
#[derive(Clone, Copy, PartialEq)]
enum VerifiedVia {
    /// Offline JWKS signature validation: the token itself is the only
    /// evidence, so `iss`/`aud`/`exp` are all mandatory.
    Jwks { typed: bool },
    /// A positive verdict from the configured issuer's authenticated
    /// introspection endpoint. The endpoint is the authority, but its
    /// `active` flag alone binds nothing: the response must also carry
    /// `token_type: Bearer`, the configured audience, and a `client_id`
    /// (see [`OidcValidation::Introspection`]). A response without
    /// `token_type` is accepted only for an interactive client's own login
    /// token whose credential is an issuer-signed `at+jwt` (see
    /// `untyped_introspection_is_own_login_token` and
    /// `is_issuer_signed_access_token`). Only `iss` and `exp` stay
    /// optional, since the authenticated endpoint speaks for the issuer.
    Introspection,
}

/// Which actor kind a verified token belongs to. Decided from the
/// operator's declarations and the configured actor claim, never from the
/// `sub`/`client_id` relationship.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ActorClass {
    Service,
    Human,
}

impl ActorClass {
    fn other(self) -> Self {
        match self {
            Self::Service => Self::Human,
            Self::Human => Self::Service,
        }
    }
}

impl From<OidcActorKind> for ActorClass {
    fn from(kind: OidcActorKind) -> Self {
        match kind {
            OidcActorKind::Service => Self::Service,
            OidcActorKind::Human => Self::Human,
        }
    }
}

/// Look up a dotted claim path (`realm_access.roles`) in the verified
/// claim map. A JSON `null` is treated as absent.
fn claim_at_path<'a>(
    claims: &'a serde_json::Map<String, serde_json::Value>,
    path: &str,
) -> Option<&'a serde_json::Value> {
    let mut cursor: Option<&serde_json::Value> = None;
    for segment in path.split('.') {
        cursor = match cursor {
            None => claims.get(segment),
            Some(value) => value.get(segment),
        };
        cursor?;
    }
    cursor.filter(|value| !value.is_null())
}

/// Explicit purpose markers are enforced wherever the issuer sends them.
/// Keycloak stamps `typ` (`Bearer`, `Refresh`, `ID`, `Offline`) and Cognito
/// stamps `token_use` (`access`, `id`) on tokens and introspection responses
/// alike; neither is standardized, so absence proves nothing, but a marker
/// naming anything other than an access token is a denial.
fn purpose_markers_permit_access(claims: &Claims) -> bool {
    let typ_permits = claims
        .typ
        .as_deref()
        .is_none_or(|typ| typ.eq_ignore_ascii_case("Bearer") || is_access_token_type(Some(typ)));
    let token_use_permits = claims
        .token_use
        .as_deref()
        .is_none_or(|token_use| token_use.eq_ignore_ascii_case("access"));
    typ_permits && token_use_permits
}

fn deny(reason: DenyReason) -> AuthOutcome {
    AuthOutcome::Denied { reason }
}

/// Build an HTTP `Authorization: Basic <b64>` header value from an OAuth client
/// id and secret per RFC 6749 §2.3.1: each credential is
/// `application/x-www-form-urlencoded` first, then the `id:secret` pair is
/// base64-serialized with the standard alphabet (padded). This is what lets a
/// credential containing `:`, `+`, a space, or other reserved bytes reach the
/// IdP intact instead of being mangled by a raw base64 of the literal values.
fn oauth_basic_authorization(client_id: &str, secret: &str) -> String {
    use base64::engine::general_purpose::STANDARD;
    let pair = format!(
        "{}:{}",
        form_urlencode_component(client_id),
        form_urlencode_component(secret)
    );
    format!("Basic {}", STANDARD.encode(pair.as_bytes()))
}

/// `application/x-www-form-urlencoded` encoding of one component: unreserved
/// characters (`ALPHA / DIGIT / - . _ ~`) pass through, a space becomes `+`,
/// and every other byte becomes `%XX`. This matches the `x-www-form-urlencoded`
/// serialization RFC 6749 §2.3.1 (via appendix B) requires for the Basic
/// credentials.
pub(super) fn form_urlencode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push('%');
                out.push(
                    char::from_digit((other >> 4) as u32, 16)
                        .unwrap()
                        .to_ascii_uppercase(),
                );
                out.push(
                    char::from_digit((other & 0xf) as u32, 16)
                        .unwrap()
                        .to_ascii_uppercase(),
                );
            }
        }
    }
    out
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn audience_matches(aud: Option<&serde_json::Value>, expected: &str) -> bool {
    match aud {
        Some(serde_json::Value::String(s)) => s == expected,
        Some(serde_json::Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(expected)),
        _ => false,
    }
}

/// Whether `aud` names `expected` and no other audience: the string itself,
/// or an array holding exactly that one value.
fn audience_is_exactly(aud: Option<&serde_json::Value>, expected: &str) -> bool {
    match aud {
        Some(serde_json::Value::String(s)) => s == expected,
        Some(serde_json::Value::Array(items)) => {
            matches!(items.as_slice(), [only] if only.as_str() == Some(expected))
        }
        _ => false,
    }
}

/// Whether `aud` names `audience` and nothing else except, optionally, the
/// issuer itself. Pocket ID adds its issuer to the audience of every access
/// token granted an identity scope (`openid`, `profile`, ...) so the token
/// also works at its own userinfo endpoint; the issuer is not another
/// resource server.
fn audience_is_own_or_issuer(
    aud: Option<&serde_json::Value>,
    audience: &str,
    issuer: &str,
) -> bool {
    match aud {
        Some(serde_json::Value::String(s)) => s == audience,
        Some(serde_json::Value::Array(items)) => {
            audience_matches(aud, audience)
                && items
                    .iter()
                    .all(|v| v.as_str().is_some_and(|v| v == audience || v == issuer))
        }
        _ => false,
    }
}

/// The verified top-level claim `name` when it is a nonblank string. Any
/// other shape (absent, null, number, object, blank) counts as absent.
fn nonblank_str_claim<'a>(
    raw: &'a serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Option<&'a str> {
    raw.get(name)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// OIDC discovery endpoints are token-verification roots of trust. Apply the
/// same HTTPS/exact-loopback transport rule as the configured issuer before
/// a request can carry a bearer token or client credentials.
/// The canonical URL policy for an endpoint a discovery document advertises:
/// `https`, or `http` for an exact loopback host only, never with userinfo.
/// Shared with the enrollment client, which must hold the endpoints it sends
/// credentials to to the same rule the daemon holds its verification
/// endpoints to.
pub(super) fn validate_discovered_endpoint(endpoint: &str, field: &str) -> anyhow::Result<()> {
    let url = reqwest::Url::parse(endpoint)
        .map_err(|e| anyhow::Error::msg(format!("invalid discovery {field}: {e}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        anyhow::bail!("discovery {field} must not contain userinfo");
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(url.host_str().unwrap_or_default()) => Ok(()),
        "http" => anyhow::bail!(
            "discovery {field} must use https (http is allowed only for an exact loopback host)"
        ),
        other => anyhow::bail!("discovery {field} must be an http(s) URL, got scheme '{other}'"),
    }
}

/// Read a response body whole, refusing anything past
/// [`MAX_OIDC_RESPONSE_BYTES`] whether or not the peer declares a
/// Content-Length. Shared with the enrollment sibling.
pub(super) async fn read_response_limited(
    mut response: reqwest::Response,
) -> anyhow::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > MAX_OIDC_RESPONSE_BYTES as u64)
    {
        anyhow::bail!("OIDC response exceeds the configured size limit");
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        let new_len = body
            .len()
            .checked_add(chunk.len())
            .ok_or_else(|| anyhow::Error::msg("OIDC response length overflow"))?;
        if new_len > MAX_OIDC_RESPONSE_BYTES {
            anyhow::bail!("OIDC response exceeds the configured size limit");
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn is_verification_key(jwk: &Jwk) -> bool {
    jwk.key_use.as_deref().is_none_or(|use_| use_ == "sig")
        && (jwk.key_ops.is_empty() || jwk.key_ops.iter().any(|op| op == "verify"))
}

fn select_verification_keys(set: JwkSet) -> anyhow::Result<HashMap<String, Jwk>> {
    if set.keys.len() > MAX_JWKS_KEYS {
        anyhow::bail!("issuer JWKS exceeds the configured key count limit");
    }
    let mut next = HashMap::new();
    let mut seen_kids = std::collections::HashSet::new();
    for key in set.keys {
        let kid = key
            .kid
            .as_deref()
            .filter(|kid| !kid.trim().is_empty())
            .ok_or_else(|| anyhow::Error::msg("issuer JWKS contains a missing or empty kid"))?
            .to_owned();
        // Reject duplicate ids before filtering eligibility. Otherwise an
        // attacker can make the result depend on key order by placing an
        // ineligible copy before or after a verification key.
        if !seen_kids.insert(kid.clone()) {
            anyhow::bail!("issuer JWKS contains a duplicate kid");
        }
        if is_verification_key(&key) {
            next.insert(kid, key);
        }
    }
    if next.is_empty() {
        anyhow::bail!("issuer JWKS contains no eligible verification keys");
    }
    Ok(next)
}

fn is_access_token_type(typ: Option<&str>) -> bool {
    typ.is_some_and(|value| {
        value.eq_ignore_ascii_case("at+jwt") || value.eq_ignore_ascii_case("application/at+jwt")
    })
}

fn mfa_evidence_is_sufficient(amr: Option<&Vec<String>>, acr_accepted: bool) -> bool {
    // Raw AMR method labels identify methods, not independent factors. Trust
    // only an accepted configured ACR policy or the IdP aggregate MFA marker.
    acr_accepted || amr.is_some_and(|values| values.iter().any(|value| value == "mfa"))
}

fn verify_signature(header: &JwtHeader, jwk: &Jwk, signed: &str, sig: &[u8]) -> anyhow::Result<()> {
    use ring::signature;
    if let Some(alg) = &jwk.alg
        && alg != &header.alg
    {
        anyhow::bail!("token alg {} does not match key alg {alg}", header.alg);
    }
    match header.alg.as_str() {
        "RS256" => {
            if jwk.kty != "RSA" {
                anyhow::bail!("RS256 token but key kty is {}", jwk.kty);
            }
            let n = URL_SAFE_NO_PAD.decode(jwk.n.as_deref().unwrap_or_default())?;
            let e = URL_SAFE_NO_PAD.decode(jwk.e.as_deref().unwrap_or_default())?;
            let key = signature::RsaPublicKeyComponents { n, e };
            key.verify(
                &signature::RSA_PKCS1_2048_8192_SHA256,
                signed.as_bytes(),
                sig,
            )
            .map_err(|_| anyhow::Error::msg("RS256 signature verification failed"))
        }
        "ES256" => {
            if jwk.kty != "EC" || jwk.crv.as_deref() != Some("P-256") {
                anyhow::bail!("ES256 token but key is not an EC P-256 key");
            }
            let x = URL_SAFE_NO_PAD.decode(jwk.x.as_deref().unwrap_or_default())?;
            let y = URL_SAFE_NO_PAD.decode(jwk.y.as_deref().unwrap_or_default())?;
            let mut point = Vec::with_capacity(1 + x.len() + y.len());
            point.push(0x04);
            point.extend_from_slice(&x);
            point.extend_from_slice(&y);
            let key = signature::UnparsedPublicKey::new(&signature::ECDSA_P256_SHA256_FIXED, point);
            key.verify(signed.as_bytes(), sig)
                .map_err(|_| anyhow::Error::msg("ES256 signature verification failed"))
        }
        // No HS* (shared-secret) and no "none": asymmetric only, so a leaked
        // verification input can never mint tokens.
        other => anyhow::bail!("unsupported JWT alg '{other}': expected RS256 or ES256"),
    }
}

async fn discover(
    http: &reqwest::Client,
    issuer: &str,
    alias: &str,
    cache: &RwLock<Option<Discovery>>,
) -> anyhow::Result<Discovery> {
    if let Some(d) = cache.read().clone() {
        return Ok(d);
    }
    let url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
    let response = http.get(&url).send().await?.error_for_status()?;
    let body = read_response_limited(response).await?;
    let d: Discovery = serde_json::from_slice(&body)?;
    // The document must assert the issuer we configured, or we fetched
    // somebody else's metadata (or a spoofed/misrouted endpoint).
    if d.issuer.as_deref() != Some(issuer) {
        anyhow::bail!(
            "discovery document issuer does not match the configured issuer for oidc.{alias}"
        );
    }
    if let Some(uri) = d.jwks_uri.as_deref() {
        validate_discovered_endpoint(uri, "jwks_uri")?;
    }
    if let Some(endpoint) = d.introspection_endpoint.as_deref() {
        validate_discovered_endpoint(endpoint, "introspection_endpoint")?;
    }
    *cache.write() = Some(d.clone());
    Ok(d)
}

async fn fetch_jwks(
    http: &reqwest::Client,
    issuer: &str,
    alias: &str,
    discovery: &RwLock<Option<Discovery>>,
) -> anyhow::Result<HashMap<String, Jwk>> {
    let discovery = discover(http, issuer, alias, discovery).await?;
    let uri = discovery
        .jwks_uri
        .ok_or_else(|| anyhow::Error::msg("issuer discovery has no jwks_uri"))?;
    let response = http.get(&uri).send().await?.error_for_status()?;
    let body = read_response_limited(response).await?;
    let set: JwkSet = serde_json::from_slice(&body)?;
    select_verification_keys(set)
}

/// Test-only hold point: the next check that finds the key cache stale stops
/// there until the test releases it.
#[cfg(test)]
#[derive(Clone, Default)]
struct StalePause {
    reached: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}

pub struct OidcAuthProvider {
    /// Registry selection key: `oidc.<alias>`.
    name: String,
    alias: String,
    config: OidcConfig,
    http: reqwest::Client,
    discovery: Arc<RwLock<Option<Discovery>>>,
    jwks: Arc<RwLock<HashMap<String, Jwk>>>,
    /// Earliest moment the next unknown-`kid` JWKS refresh may run.
    jwks_refresh_after: Mutex<Option<Instant>>,
    /// A cached key set becomes stale after this deadline even when its
    /// current token `kid` is known.
    jwks_fresh_until: Arc<Mutex<Option<Instant>>>,
    /// The latest JWKS fetch. It holds `None` while the fetch is in flight
    /// and `Some(fetched)` once it has ended.
    jwks_fetch: Mutex<Option<watch::Receiver<Option<bool>>>>,
    /// Test-only: see [`StalePause`].
    #[cfg(test)]
    stale_check_pause: Mutex<Option<StalePause>>,
}

impl OidcAuthProvider {
    pub fn new(alias: impl Into<String>, config: OidcConfig) -> anyhow::Result<Self> {
        let alias = alias.into();
        config.validate_actor_claim(&alias)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            name: format!("oidc.{alias}"),
            alias,
            config,
            http,
            discovery: Arc::new(RwLock::new(None)),
            jwks: Arc::new(RwLock::new(HashMap::new())),
            jwks_refresh_after: Mutex::new(None),
            jwks_fresh_until: Arc::new(Mutex::new(None)),
            jwks_fetch: Mutex::new(None),
            #[cfg(test)]
            stale_check_pause: Mutex::new(None),
        })
    }

    fn split_jwt(token: &str) -> Option<(&str, &str, &str)> {
        let mut parts = token.splitn(3, '.');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(h), Some(p), Some(s)) if !h.is_empty() && !p.is_empty() && !s.is_empty() => {
                Some((h, p, s))
            }
            _ => None,
        }
    }

    async fn discovery(&self) -> anyhow::Result<Discovery> {
        discover(
            &self.http,
            &self.config.issuer,
            &self.alias,
            &self.discovery,
        )
        .await
    }

    /// Refresh the JWKS cache, rate-limited to one fetch per cooldown
    /// window. Returns whether a refresh actually ran.
    ///
    /// Only one fetch runs at a time. A check that arrives while one is in
    /// flight waits for it and gets its result, whatever the cooldown says.
    /// The fetch runs on its own task, so it ends even when the check that
    /// started it is dropped, and a waiter waits no longer than the fetch's
    /// own HTTP timeouts allow.
    async fn refresh_jwks_bounded(&self) -> anyhow::Result<bool> {
        let mut fetch = {
            let mut latest = self.jwks_fetch.lock();
            let in_flight = latest
                .as_ref()
                .filter(|fetch| fetch.borrow().is_none())
                .cloned();
            match in_flight {
                Some(fetch) => fetch,
                None => {
                    {
                        let mut after = self.jwks_refresh_after.lock();
                        if let Some(after) = *after
                            && Instant::now() < after
                        {
                            return Ok(false);
                        }
                        // Claim the slot before the network call, so a failed
                        // or slow fetch still counts against the cooldown.
                        *after = Some(Instant::now() + JWKS_REFRESH_COOLDOWN);
                    }
                    let fetch = self.spawn_jwks_fetch();
                    *latest = Some(fetch.clone());
                    fetch
                }
            }
        };
        match fetch.wait_for(Option::is_some).await.map(|ended| *ended) {
            Ok(Some(true)) => Ok(true),
            _ => Err(anyhow::Error::msg("the JWKS fetch failed")),
        }
    }

    /// Start a JWKS fetch on its own task. The receiver reports whether it
    /// replaced the cached keys; a fetch that ends early, for example at
    /// shutdown, reports nothing and counts as failed.
    fn spawn_jwks_fetch(&self) -> watch::Receiver<Option<bool>> {
        let (report, fetch) = watch::channel(None);
        let http = self.http.clone();
        let issuer = self.config.issuer.clone();
        let alias = self.alias.clone();
        let discovery = Arc::clone(&self.discovery);
        let jwks = Arc::clone(&self.jwks);
        let fresh_until = Arc::clone(&self.jwks_fresh_until);
        ::zeroclaw_spawn::spawn!(async move {
            let fetched = match fetch_jwks(&http, &issuer, &alias, &discovery).await {
                Ok(next) => {
                    *jwks.write() = next;
                    *fresh_until.lock() = Some(Instant::now() + JWKS_CACHE_TTL);
                    true
                }
                Err(_) => false,
            };
            report.send_replace(Some(fetched));
        });
        fetch
    }

    #[cfg(test)]
    async fn hold_after_stale_check(&self) {
        let pause = self.stale_check_pause.lock().take();
        if let Some(pause) = pause {
            pause.reached.notify_one();
            pause.release.notified().await;
        }
    }

    fn cached_key(&self, kid: &str) -> Option<Jwk> {
        self.jwks.read().get(kid).cloned()
    }

    /// Whether this entry may accept an access token without the RFC 9068
    /// type. Re-checks the audience separation config validation enforces,
    /// because a provider can be built from configuration that never went
    /// through validation.
    fn accepts_untyped_access_tokens(&self) -> bool {
        !self.config.require_at_jwt && self.config.audience_shared_with_a_client().is_none()
    }

    /// The operator-declared claim naming the client, when it replaces the
    /// RFC 9068 default. JWKS only: introspection answers follow RFC 7662.
    fn declared_client_id_claim(&self, via: VerifiedVia) -> Option<&str> {
        (via != VerifiedVia::Introspection
            && self.config.client_id_claim != DEFAULT_OIDC_CLIENT_ID_CLAIM)
            .then_some(self.config.client_id_claim.as_str())
    }

    fn jwks_is_fresh(&self) -> bool {
        self.jwks_fresh_until
            .lock()
            .is_some_and(|until| Instant::now() < until)
    }

    async fn verify_jwks(&self, token: &str) -> AuthOutcome {
        let Some((header_b64, payload_b64, sig_b64)) = Self::split_jwt(token) else {
            return deny(DenyReason::BadCredential);
        };
        let header: JwtHeader = match URL_SAFE_NO_PAD
            .decode(header_b64)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
        {
            Some(h) => h,
            None => return deny(DenyReason::BadCredential),
        };
        // The bearer profile accepts RFC 9068 typed access tokens. A
        // nonce-less ID token is not a safe discriminator, so an untyped
        // token (no `typ`, or the generic `JWT`) is accepted only when the
        // operator waived typing AND the audience is one no client signs in
        // as, which no ID token can carry. Any other type is never an
        // access token.
        let typed = is_access_token_type(header.typ.as_deref());
        let untyped = header
            .typ
            .as_deref()
            .is_none_or(|typ| typ.eq_ignore_ascii_case("JWT"));
        if !typed && !(untyped && self.accepts_untyped_access_tokens()) {
            return deny(DenyReason::BadCredential);
        }
        let Some(kid) = header.kid.as_deref().filter(|kid| !kid.trim().is_empty()) else {
            return deny(DenyReason::BadCredential);
        };
        if !self.jwks_is_fresh() {
            #[cfg(test)]
            self.hold_after_stale_check().await;
            match self.refresh_jwks_bounded().await {
                Ok(true) => {}
                // A fetch that ended after this check found the cache stale
                // may have refreshed it; its cooldown is no reason to refuse.
                Ok(false) if self.jwks_is_fresh() => {}
                Ok(false) => return deny(DenyReason::Misconfigured),
                Err(_) => return deny(DenyReason::Misconfigured),
            };
        }
        let key = match self.cached_key(kid) {
            Some(key) => Some(key),
            None => match self.refresh_jwks_bounded().await {
                Ok(_) => self.cached_key(kid),
                Err(_) => return deny(DenyReason::Misconfigured),
            },
        };
        let Some(key) = key else {
            return deny(DenyReason::BadCredential);
        };
        // `split_jwt` read both parts from the `header.payload` prefix of
        // `token`, so this split always succeeds; a token it cannot split is
        // refused.
        let signed_len = header_b64.len() + 1 + payload_b64.len();
        let Some((signed, _)) = token.split_at_checked(signed_len) else {
            return deny(DenyReason::BadCredential);
        };
        let Ok(sig) = URL_SAFE_NO_PAD.decode(sig_b64) else {
            return deny(DenyReason::BadCredential);
        };
        if verify_signature(&header, &key, signed, &sig).is_err() {
            return deny(DenyReason::BadCredential);
        }
        let Some(payload) = URL_SAFE_NO_PAD.decode(payload_b64).ok() else {
            return deny(DenyReason::BadCredential);
        };
        let (Ok(claims), Ok(raw)) = (
            serde_json::from_slice::<Claims>(&payload),
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&payload),
        ) else {
            return deny(DenyReason::BadCredential);
        };
        // An ID token's `aud` must contain its client and may list other
        // audiences too (OIDC Core §2), so an untyped token must name the
        // configured audience and nothing else: an identifier no client
        // uses, alone, cannot be an ID token's `aud`. A Security Event Token
        // such as a back-channel logout token may also be typed `JWT`; its
        // `events` claim marks it as not an access token.
        if !typed
            && (!audience_is_exactly(claims.aud.as_ref(), &self.config.audience)
                || raw.contains_key("events"))
        {
            return deny(DenyReason::BadCredential);
        }
        self.claims_to_identity(&claims, raw, VerifiedVia::Jwks { typed })
    }

    async fn verify_introspection(&self, token: &str) -> AuthOutcome {
        let discovery = match self.discovery().await {
            Ok(d) => d,
            Err(_) => return deny(DenyReason::Misconfigured),
        };
        let Some(endpoint) = discovery.introspection_endpoint else {
            return deny(DenyReason::Misconfigured);
        };
        let Some(secret) = self.config.client_secret.as_deref() else {
            return deny(DenyReason::Misconfigured);
        };
        // RFC 6749 §2.3.1: the client identifier and secret carried in the HTTP
        // Basic header must each be `application/x-www-form-urlencoded` BEFORE
        // the `id:secret` pair is base64-serialized. `reqwest::basic_auth`
        // base64s the raw values, so a client id or secret containing `:`, `+`,
        // space, or other reserved bytes would be transmitted incorrectly and
        // the IdP would reject an otherwise valid credential (e.g. `daemon:prod`
        // / `s+cret` must become `daemon%3Aprod` / `s%2Bcret`). Encode each part
        // ourselves and set the header directly.
        let basic = oauth_basic_authorization(self.config.effective_client_id(), secret);
        let response = self
            .http
            .post(&endpoint)
            .header(reqwest::header::AUTHORIZATION, basic)
            .form(&[("token", token), ("token_type_hint", "access_token")])
            .send()
            .await;
        let body = match response {
            Ok(resp) if resp.status().is_success() => match read_response_limited(resp).await {
                Ok(b) => b,
                Err(_) => return deny(DenyReason::Misconfigured),
            },
            // Unreachable or refusing authority = cannot verify = deny.
            _ => return deny(DenyReason::Misconfigured),
        };
        let (Ok(claims), Ok(raw)) = (
            serde_json::from_slice::<Claims>(&body),
            serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&body),
        ) else {
            return deny(DenyReason::BadCredential);
        };
        if claims.active != Some(true) {
            return deny(DenyReason::BadCredential);
        }
        // RFC 7662's active flag alone does not bind the result to the API
        // bearer purpose or to this daemon. Require both from the authority.
        let bearer_purpose = match claims.token_type.as_deref() {
            Some(token_type) => token_type.eq_ignore_ascii_case("Bearer"),
            None => self.untyped_introspection_is_own_login_token(&claims),
        };
        if !bearer_purpose || !audience_matches(claims.aud.as_ref(), &self.config.audience) {
            return deny(DenyReason::BadCredential);
        }
        if claims.token_type.is_none() && !self.is_issuer_signed_access_token(token).await {
            return deny(DenyReason::BadCredential);
        }
        self.claims_to_identity(&claims, raw, VerifiedVia::Introspection)
    }

    /// An untyped answer says nothing about the credential's purpose: a
    /// fosite introspector falls back to refresh-token validation and
    /// answers for both alike. The credential itself must prove it is an
    /// access token: an RFC 9068 `at+jwt` verified against the issuer JWKS.
    async fn is_issuer_signed_access_token(&self, token: &str) -> bool {
        let typed_access_token = Self::split_jwt(token)
            .and_then(|(header, _, _)| URL_SAFE_NO_PAD.decode(header).ok())
            .and_then(|bytes| serde_json::from_slice::<JwtHeader>(&bytes).ok())
            .is_some_and(|header| is_access_token_type(header.typ.as_deref()));
        typed_access_token && self.verify_jwks(token).await.is_allowed()
    }

    /// Issuers built on fosite (Pocket ID) never write `token_type` in
    /// their introspection answers. Its absence is accepted only for an
    /// interactive client's own login token: `aud` is the configured
    /// audience (plus, optionally, the issuer itself, which Pocket ID adds
    /// for identity scopes), the answer's `client_id` is that same client,
    /// and that client is declared in `interactive_clients`. Client identity does not
    /// establish token purpose; see [`Self::is_issuer_signed_access_token`].
    fn untyped_introspection_is_own_login_token(&self, claims: &Claims) -> bool {
        let audience = self.config.audience.as_str();
        self.config
            .interactive_clients
            .iter()
            .any(|client| client == audience)
            && claims.client_id.as_deref() == Some(audience)
            && audience_is_own_or_issuer(claims.aud.as_ref(), audience, &self.config.issuer)
    }

    /// The operator's declaration for a verified client, if any.
    fn declared_actor(&self, client_id: &str) -> Option<ActorClass> {
        if self.config.service_clients.iter().any(|c| c == client_id) {
            Some(ActorClass::Service)
        } else if self
            .config
            .interactive_clients
            .iter()
            .any(|c| c == client_id)
        {
            Some(ActorClass::Human)
        } else {
            None
        }
    }

    /// Reconcile the issuer's evidence about this token with the operator's
    /// declaration about its client. A shared app ID identifies both flows.
    fn verified_actor(
        &self,
        client_id: &str,
        raw: &serde_json::Map<String, serde_json::Value>,
        require_token_evidence: bool,
    ) -> Option<ActorClass> {
        let declared = self.declared_actor(client_id);
        let path = self.config.actor_claim.as_str();
        if path.is_empty() {
            return if require_token_evidence {
                None
            } else {
                declared
            };
        }
        let marker = claim_at_path(raw, path);
        let marked = ActorClass::from(self.config.actor_claim_marks);
        let actor = if !self.config.actor_claim_values.is_empty() {
            let value = marker?.as_str()?;
            ActorClass::from(*self.config.actor_claim_values.get(value)?)
        } else if require_token_evidence {
            // On the compatibility path only a positive, issuer-specific
            // human marker establishes a person (e.g. Entra delegated scopes).
            if marked != ActorClass::Human || marker?.as_str()?.trim().is_empty() {
                return None;
            }
            ActorClass::Human
        } else if marker.is_some() {
            marked
        } else {
            marked.other()
        };
        declared.is_none_or(|kind| kind == actor).then_some(actor)
    }

    /// Shared claim checks + identity assembly. `via` decides which absent
    /// claims are tolerable: a bare JWT must prove everything itself,
    /// while an authenticated introspection verdict speaks for the issuer
    /// and RFC 7662 leaves `iss`/`exp` optional. Audience is mandatory on
    /// both paths.
    fn claims_to_identity(
        &self,
        claims: &Claims,
        raw: serde_json::Map<String, serde_json::Value>,
        via: VerifiedVia,
    ) -> AuthOutcome {
        let now = now_unix();

        match (&claims.iss, via) {
            (Some(iss), _) if iss == &self.config.issuer => {}
            (None, VerifiedVia::Introspection) => {}
            _ => return deny(DenyReason::BadCredential),
        }
        if !audience_matches(claims.aud.as_ref(), &self.config.audience) {
            return deny(DenyReason::BadCredential);
        }
        match (claims.exp, via) {
            (Some(exp), _) if exp.saturating_add(CLOCK_LEEWAY_SECS) > now => {}
            (None, VerifiedVia::Introspection) => {}
            _ => return deny(DenyReason::TokenExpired),
        }
        if let Some(nbf) = claims.nbf
            && nbf > now.saturating_add(CLOCK_LEEWAY_SECS)
        {
            return deny(DenyReason::BadCredential);
        }
        // Token purpose: an ID token is authentication evidence for the
        // browser flow, never an API/RPC bearer; an explicit issuer purpose
        // marker naming a refresh/ID token is denied wherever it appears.
        if claims.nonce.is_some() || !purpose_markers_permit_access(claims) {
            return deny(DenyReason::BadCredential);
        }
        if !self.config.allowed_authorized_parties.is_empty()
            && !claims.azp.as_deref().is_some_and(|azp| {
                self.config
                    .allowed_authorized_parties
                    .iter()
                    .any(|allowed| allowed == azp)
            })
        {
            return deny(DenyReason::BadCredential);
        }
        if !self.config.required_acr.is_empty()
            && !claims
                .acr
                .as_deref()
                .is_some_and(|acr| self.config.required_acr.iter().any(|r| r == acr))
        {
            return deny(DenyReason::MfaRequired);
        }
        let acr_accepted = !self.config.required_acr.is_empty()
            && claims
                .acr
                .as_deref()
                .is_some_and(|acr| self.config.required_acr.iter().any(|r| r == acr));
        let mfa_verified = mfa_evidence_is_sufficient(claims.amr.as_ref(), acr_accepted);
        if self.config.require_mfa && !mfa_verified {
            return deny(DenyReason::MfaRequired);
        }

        // RFC 9068 uses client_id; Keycloak also issues typed access tokens
        // identifying the OAuth client only by signed azp. Accept that narrow
        // JWKS interoperability spelling after signature/purpose/audience checks,
        // never from unverified headers or subject shape. Introspection keeps
        // its required client_id contract. Two contradictory labels fail closed.
        //
        // An operator-declared `client_id_claim` (JWKS only) replaces that
        // default: the declared claim must name the client, it has no `azp`
        // fallback, and a present `client_id` or `azp` must agree with it
        // (a blank one disagrees rather than counting as absent).
        let declared_client_claim = self.declared_client_id_claim(via);
        let named_client = match declared_client_claim {
            Some(name) => {
                let Some(declared) = nonblank_str_claim(&raw, name) else {
                    return deny(DenyReason::BadCredential);
                };
                if [claims.client_id.as_deref(), claims.azp.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|named| named != declared)
                {
                    return deny(DenyReason::BadCredential);
                }
                Some(declared)
            }
            None => claims
                .client_id
                .as_deref()
                .filter(|id| !id.trim().is_empty()),
        };
        let party = claims.azp.as_deref().filter(|id| !id.trim().is_empty());
        if named_client
            .zip(party)
            .is_some_and(|(client, party)| client != party)
        {
            return deny(DenyReason::BadCredential);
        }
        let Some(client_id) = named_client.or_else(|| {
            if via != VerifiedVia::Introspection
                && declared_client_claim.is_none()
                && claims.client_id.is_none()
            {
                party
            } else {
                None
            }
        }) else {
            return deny(DenyReason::BadCredential);
        };
        // RFC 9068 requires a token identifier; the issuer may spell it
        // differently (`token_id_claim`, JWKS only).
        if via != VerifiedVia::Introspection
            && nonblank_str_claim(&raw, &self.config.token_id_claim).is_none()
        {
            return deny(DenyReason::BadCredential);
        }
        let require_token_evidence =
            matches!(via, VerifiedVia::Jwks { typed: false }) || declared_client_claim.is_some();
        let Some(actor) = self.verified_actor(client_id, &raw, require_token_evidence) else {
            return deny(DenyReason::BadCredential);
        };
        // The implicit azp fallback is restricted to people. Service tokens
        // must identify a client through the configured client claim as well.
        if named_client.is_none() && actor != ActorClass::Human {
            return deny(DenyReason::BadCredential);
        }
        let subject = match actor {
            ActorClass::Service => IdentitySubject::Service {
                issuer: self.config.issuer.clone(),
                client_id: client_id.to_owned(),
            },
            ActorClass::Human => {
                let Some(subject) = claims.sub.as_deref().filter(|sub| !sub.trim().is_empty())
                else {
                    return deny(DenyReason::BadCredential);
                };
                IdentitySubject::Oidc {
                    issuer: self.config.issuer.clone(),
                    subject: subject.to_owned(),
                }
            }
        };

        let mut identity = AuthenticatedIdentity::new(subject, AuthMethod::Oidc)
            .with_provider_alias(self.alias.clone())
            .with_claims(raw)
            .with_mfa_verified(mfa_verified);
        match via {
            VerifiedVia::Jwks { .. } => {
                // The RFC 9068 profile requires iat. Cap lifetime from token
                // issuance (not from every verification) so an old valid
                // token cannot be extended indefinitely.
                let Some(iat) = claims.iat else {
                    return deny(DenyReason::BadCredential);
                };
                if iat > now.saturating_add(CLOCK_LEEWAY_SECS) {
                    return deny(DenyReason::BadCredential);
                }
                let cap = iat.saturating_add(self.config.max_auth_lifetime_secs);
                if cap.saturating_add(CLOCK_LEEWAY_SECS) <= now {
                    return deny(DenyReason::TokenExpired);
                }
                let exp = claims.exp.unwrap_or(cap);
                identity = identity.with_expires_at(exp.min(cap));
            }
            VerifiedVia::Introspection => {
                if let Some(exp) = claims.exp {
                    identity = identity.with_expires_at(exp);
                }
                identity =
                    identity.with_revalidate_by(now.saturating_add(self.config.revalidation_secs));
            }
        }
        AuthOutcome::Verified(identity)
    }
}

#[async_trait]
impl AuthProvider for OidcAuthProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn method(&self) -> AuthMethod {
        AuthMethod::Oidc
    }

    fn accepts(&self, credential: &Credential) -> bool {
        matches!(credential, Credential::Bearer(_))
    }

    async fn verify(&self, credential: &Credential) -> AuthOutcome {
        let Credential::Bearer(token) = credential else {
            return deny(DenyReason::BadCredential);
        };
        match self.config.validation {
            OidcValidation::Jwks => self.verify_jwks(token).await,
            OidcValidation::Introspection => self.verify_introspection(token).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ProviderRegistry;
    use super::*;
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use std::sync::Arc;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    use zeroclaw_api::grants::{Resource, Verb};
    use zeroclaw_api::principal::ActorKind;

    struct TestIdp {
        server: MockServer,
        key: EcdsaKeyPair,
        issuer: String,
    }

    #[test]
    fn oauth_basic_header_form_encodes_each_credential_before_base64() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;

        // Reserved bytes in both the id and the secret: `:` and `+` must be
        // percent-encoded per RFC 6749 §2.3.1 before the pair is base64'd, so
        // the `:` inside the id cannot be mistaken for the id/secret delimiter
        // and `+` is not silently turned into a space by a form decoder.
        let header = oauth_basic_authorization("daemon:prod", "s+cret");
        let b64 = header.strip_prefix("Basic ").expect("Basic scheme prefix");
        let decoded = String::from_utf8(STANDARD.decode(b64).expect("valid base64")).unwrap();
        assert_eq!(decoded, "daemon%3Aprod:s%2Bcret");
    }

    #[test]
    fn oauth_basic_header_passes_ordinary_credentials_through() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD;

        // Control: unreserved credentials are unchanged, so the encoding does
        // not perturb the common case.
        let header = oauth_basic_authorization("daemon-client", "plainsecret123");
        let b64 = header.strip_prefix("Basic ").expect("Basic scheme prefix");
        let decoded = String::from_utf8(STANDARD.decode(b64).expect("valid base64")).unwrap();
        assert_eq!(decoded, "daemon-client:plainsecret123");
    }

    #[test]
    fn form_urlencode_component_maps_space_and_reserved_bytes() {
        assert_eq!(form_urlencode_component("a b"), "a+b");
        assert_eq!(form_urlencode_component("a:b/c?d"), "a%3Ab%2Fc%3Fd");
        assert_eq!(form_urlencode_component("keep-._~"), "keep-._~");
    }

    async fn start_idp() -> TestIdp {
        // Keep this authority's port owned until the test ends. A pooled server
        // can hand the same port to another parallel test while a client still
        // holds its issuer URL.
        let server = MockServer::builder().start().await;
        let issuer = server.uri();
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();

        let public = key.public_key().as_ref();
        let x = URL_SAFE_NO_PAD.encode(&public[1..33]);
        let y = URL_SAFE_NO_PAD.encode(&public[33..65]);
        let jwks = serde_json::json!({
            "keys": [{
                "kid": "test-key",
                "kty": "EC",
                "crv": "P-256",
                "alg": "ES256",
                "x": x,
                "y": y,
            }]
        });
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "jwks_uri": format!("{issuer}/jwks"),
                "introspection_endpoint": format!("{issuer}/introspect"),
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(jwks))
            .mount(&server)
            .await;
        TestIdp {
            server,
            key,
            issuer,
        }
    }

    impl TestIdp {
        fn mint_with_header(&self, header: &str, claims: &serde_json::Value) -> String {
            let header = URL_SAFE_NO_PAD.encode(header);
            let payload = URL_SAFE_NO_PAD.encode(claims.to_string());
            let signed = format!("{header}.{payload}");
            let rng = SystemRandom::new();
            let sig = self.key.sign(&rng, signed.as_bytes()).unwrap();
            format!("{signed}.{}", URL_SAFE_NO_PAD.encode(sig.as_ref()))
        }

        fn mint(&self, claims: serde_json::Value) -> String {
            self.mint_with_header(
                r#"{"alg":"ES256","kid":"test-key","typ":"application/at+jwt"}"#,
                &claims,
            )
        }

        fn config(&self, validation: OidcValidation) -> OidcConfig {
            OidcConfig {
                issuer: self.issuer.clone(),
                audience: "zeroclaw".into(),
                client_secret: Some("s3cret".into()),
                validation,
                claim_path: "realm_access.roles".into(),
                profile_map: HashMap::from([("ops".to_string(), "operator".to_string())]),
                // The fixture's human tokens come from a declared
                // interactive client; nothing is inferred from `sub`.
                interactive_clients: vec!["zerocode-cli".into()],
                ..OidcConfig::default()
            }
        }

        fn provider(&self, validation: OidcValidation) -> OidcAuthProvider {
            OidcAuthProvider::new("test", self.config(validation)).unwrap()
        }

        fn good_claims(&self) -> serde_json::Value {
            serde_json::json!({
                "iss": self.issuer,
                "sub": "alice",
                "aud": "zeroclaw",
                "exp": now_unix() + 600,
                "iat": now_unix(),
                "jti": "test-token-id",
                "client_id": "zerocode-cli",
                "scope": "openid profile",
                "realm_access": {"roles": ["ops"]},
            })
        }
    }

    fn bearer(token: impl Into<String>) -> Credential {
        Credential::Bearer(token.into())
    }

    fn public_jwk(key: &EcdsaKeyPair, kid: &str) -> serde_json::Value {
        let public = key.public_key().as_ref();
        serde_json::json!({
            "kid": kid, "kty": "EC", "crv": "P-256", "alg": "ES256",
            "use": "sig", "key_ops": ["verify"],
            "x": URL_SAFE_NO_PAD.encode(&public[1..33]),
            "y": URL_SAFE_NO_PAD.encode(&public[33..65]),
        })
    }

    fn expire_jwks(provider: &OidcAuthProvider) {
        // Advance just the cache deadlines, without wall-clock sleeps or
        // changing the authenticated claims or the cached key material.
        *provider.jwks_fresh_until.lock() = Some(Instant::now() - Duration::from_secs(1));
        *provider.jwks_refresh_after.lock() = None;
    }

    #[derive(Clone, Copy, Debug)]
    enum ResponseFraming {
        Advertised,
        Chunked,
        CloseDelimited,
    }

    // A raw HTTP peer is necessary here: a mock framework may insert
    // Content-Length and accidentally stop exercising the streaming limit.
    async fn serve_bounded_response(
        listener: tokio::net::TcpListener,
        body: String,
        framing: ResponseFraming,
    ) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let count = socket.read(&mut buf).await.unwrap();
            assert!(count > 0, "request must arrive before the response");
            request.extend_from_slice(&buf[..count]);
            if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]);
                let length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                if request.len() >= end + 4 + length {
                    break;
                }
            }
        }
        let mut response =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n".to_vec();
        match framing {
            ResponseFraming::Advertised => {
                response.extend_from_slice(
                    format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes(),
                );
                response.extend_from_slice(body.as_bytes());
            }
            ResponseFraming::Chunked => {
                response.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
                for chunk in body.as_bytes().chunks(8192) {
                    response.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
                    response.extend_from_slice(chunk);
                    response.extend_from_slice(b"\r\n");
                }
                response.extend_from_slice(b"0\r\n\r\n");
            }
            ResponseFraming::CloseDelimited => {
                response.extend_from_slice(b"\r\n");
                response.extend_from_slice(body.as_bytes());
            }
        }
        // An oversized response can be rejected while the peer is writing;
        // a reset/broken pipe then means the verifier stopped consuming it.
        let _ = socket.write_all(&response).await;
        String::from_utf8(request).unwrap()
    }

    async fn assert_response_bound(surface: &str, framing: ResponseFraming) {
        // Both fixtures are valid JSON with otherwise valid authentication
        // evidence. Without the byte limit, the oversized case would verify.
        for oversized in [false, true] {
            let idp = start_idp().await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}", listener.local_addr().unwrap());
            let mut config = idp.config(if surface == "introspection" {
                OidcValidation::Introspection
            } else {
                OidcValidation::Jwks
            });
            let mut payload = match surface {
                "discovery" => {
                    config.issuer.clone_from(&endpoint);
                    serde_json::json!({
                        "issuer": endpoint,
                        "jwks_uri": format!("{}/jwks", idp.issuer),
                    })
                }
                "jwks" => serde_json::json!({"keys": [public_jwk(&idp.key, "test-key")]}),
                "introspection" => {
                    let mut claims = idp.good_claims();
                    claims["active"] = serde_json::json!(true);
                    claims["token_type"] = serde_json::json!("Bearer");
                    claims
                }
                _ => panic!("unknown test surface"),
            };
            payload["padding"] = serde_json::json!(" ".repeat(if oversized {
                MAX_OIDC_RESPONSE_BYTES
            } else {
                32
            }));
            let body = payload.to_string();
            assert_eq!(body.len() > MAX_OIDC_RESPONSE_BYTES, oversized);
            let peer = ::zeroclaw_spawn::spawn!(async move {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    serve_bounded_response(listener, body, framing),
                )
                .await
                .expect("the verifier must reach the response peer")
            });
            if surface != "discovery" {
                let mut discovery = serde_json::json!({
                    "issuer": idp.issuer,
                    "jwks_uri": format!("{}/jwks", idp.issuer),
                    "introspection_endpoint": format!("{}/introspect", idp.issuer),
                });
                discovery[if surface == "jwks" {
                    "jwks_uri"
                } else {
                    "introspection_endpoint"
                }] = serde_json::json!(endpoint);
                Mock::given(method("GET"))
                    .and(path("/.well-known/openid-configuration"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(discovery))
                    .with_priority(1)
                    .mount(&idp.server)
                    .await;
            }
            let mut claims = idp.good_claims();
            claims["iss"] = serde_json::json!(config.issuer);
            let token = if surface == "introspection" {
                "opaque-token".to_owned()
            } else {
                idp.mint(claims)
            };
            let provider = OidcAuthProvider::new("test", config).unwrap();
            let outcome =
                tokio::time::timeout(Duration::from_secs(5), provider.verify(&bearer(token)))
                    .await
                    .expect("response collection must remain bounded");
            assert_eq!(
                outcome.is_allowed(),
                !oversized,
                "{surface} {framing:?}: {outcome:?}"
            );
            if oversized {
                assert!(matches!(
                    outcome,
                    AuthOutcome::Denied {
                        reason: DenyReason::Misconfigured
                    }
                ));
            }
            let request = peer.await.unwrap();
            assert!(request.starts_with(if surface == "introspection" {
                "POST "
            } else {
                "GET "
            }));
        }
    }

    #[tokio::test]
    async fn advertised_response_bound_reaches_all_oidc_endpoints() {
        for surface in ["discovery", "jwks", "introspection"] {
            assert_response_bound(surface, ResponseFraming::Advertised).await;
        }
    }

    #[tokio::test]
    async fn chunked_response_bound_reaches_all_oidc_endpoints() {
        for surface in ["discovery", "jwks", "introspection"] {
            assert_response_bound(surface, ResponseFraming::Chunked).await;
        }
    }

    #[tokio::test]
    async fn no_length_response_bound_reaches_all_oidc_endpoints() {
        for surface in ["discovery", "jwks", "introspection"] {
            assert_response_bound(surface, ResponseFraming::CloseDelimited).await;
        }
    }

    #[tokio::test]
    async fn redirects_never_deliver_credentials_to_the_target() {
        for surface in ["discovery", "jwks", "introspection"] {
            for status in [302, 307, 308] {
                let idp = start_idp().await;
                let sink = MockServer::builder().start().await;
                Mock::given(path("/capture"))
                    .respond_with(ResponseTemplate::new(200))
                    .expect(0)
                    .mount(&sink)
                    .await;
                let (verb, endpoint) = match surface {
                    "discovery" => ("GET", "/.well-known/openid-configuration"),
                    "jwks" => ("GET", "/jwks"),
                    _ => ("POST", "/introspect"),
                };
                Mock::given(method(verb))
                    .and(path(endpoint))
                    .respond_with(
                        ResponseTemplate::new(status)
                            .insert_header("Location", format!("{}/capture", sink.uri())),
                    )
                    .with_priority(1)
                    .expect(1)
                    .mount(&idp.server)
                    .await;
                let provider = idp.provider(if surface == "introspection" {
                    OidcValidation::Introspection
                } else {
                    OidcValidation::Jwks
                });
                let token = if surface == "introspection" {
                    "opaque-token".to_owned()
                } else {
                    idp.mint(idp.good_claims())
                };
                assert!(!provider.verify(&bearer(token)).await.is_allowed());
                let requests = idp.server.received_requests().await.unwrap();
                let request = requests
                    .iter()
                    .find(|request| request.url.path() == endpoint)
                    .expect("the redirecting endpoint must actually be reached");
                if surface == "introspection" {
                    assert_eq!(
                        request.headers["authorization"].to_str().unwrap(),
                        format!(
                            "Basic {}",
                            base64::engine::general_purpose::STANDARD.encode("zeroclaw:s3cret")
                        )
                    );
                    assert_eq!(
                        request.body,
                        b"token=opaque-token&token_type_hint=access_token"
                    );
                }
                let unexpected: Vec<_> = sink
                    .received_requests()
                    .await
                    .unwrap()
                    .iter()
                    .map(|request| {
                        format!(
                            "{} {} authorization={} body_present={}",
                            request.method,
                            request.url.path(),
                            request.headers.contains_key("authorization"),
                            !request.body.is_empty()
                        )
                    })
                    .collect();
                assert!(
                    unexpected.is_empty(),
                    "{surface} status {status} must not deliver any request to the redirect target; observed {unexpected:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn jwks_key_count_limit_is_independent_of_duplicate_ids() {
        for count in [64, 65] {
            let idp = start_idp().await;
            let keys: Vec<_> = (0..count)
                .map(|index| {
                    if index == 0 {
                        return public_jwk(&idp.key, "key-0");
                    }
                    let rng = SystemRandom::new();
                    let pkcs8 =
                        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                            .unwrap();
                    let key = EcdsaKeyPair::from_pkcs8(
                        &ECDSA_P256_SHA256_FIXED_SIGNING,
                        pkcs8.as_ref(),
                        &rng,
                    )
                    .unwrap();
                    public_jwk(&key, &format!("key-{index}"))
                })
                .collect();
            let body = serde_json::json!({"keys": keys});
            let set: JwkSet = serde_json::from_value(body.clone()).unwrap();
            if count == 65 {
                let error = select_verification_keys(set).unwrap_err();
                assert!(error.to_string().contains("key count limit"), "{error}");
            } else {
                assert_eq!(select_verification_keys(set).unwrap().len(), 64);
            }
            Mock::given(method("GET"))
                .and(path("/jwks"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .with_priority(1)
                .expect(1)
                .mount(&idp.server)
                .await;
            let provider = idp.provider(OidcValidation::Jwks);
            let token = idp.mint_with_header(
                r#"{"alg":"ES256","kid":"key-0","typ":"at+jwt"}"#,
                &idp.good_claims(),
            );
            assert_eq!(
                provider.verify(&bearer(token)).await.is_allowed(),
                count == 64
            );
            idp.server.verify().await;
        }
    }

    #[tokio::test]
    async fn same_kid_replacement_and_removal_replace_cached_trust() {
        let idp = start_idp().await;
        let replacement = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let old_token = idp.mint(idp.good_claims());
        let new_token = replacement.mint(idp.good_claims());
        assert!(
            provider
                .verify(&bearer(old_token.clone()))
                .await
                .is_allowed()
        );
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keys": [public_jwk(&replacement.key, "test-key")]
            })))
            .with_priority(1)
            .expect(1)
            .mount(&idp.server)
            .await;
        assert!(
            !provider
                .verify(&bearer(new_token.clone()))
                .await
                .is_allowed(),
            "a fresh cache still trusts the old signing key"
        );
        expire_jwks(&provider);
        assert!(
            provider
                .verify(&bearer(new_token.clone()))
                .await
                .is_allowed()
        );
        assert!(
            !provider.verify(&bearer(old_token)).await.is_allowed(),
            "the replaced key must stop authenticating after refresh"
        );
        idp.server.verify().await;
        idp.server.reset().await;
        // Discovery is already cached; only the next JWKS response changes.
        Mock::given(method("GET"))
            .and(path("/jwks"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "keys": [public_jwk(&replacement.key, "remaining-key")]
            })))
            .with_priority(1)
            .expect(1)
            .mount(&idp.server)
            .await;
        expire_jwks(&provider);
        let outcome = provider.verify(&bearer(new_token)).await;
        assert!(matches!(
            outcome,
            AuthOutcome::Denied {
                reason: DenyReason::BadCredential
            }
        ));
        let remaining = replacement.mint_with_header(
            r#"{"alg":"ES256","kid":"remaining-key","typ":"at+jwt"}"#,
            &idp.good_claims(),
        );
        assert!(
            provider.verify(&bearer(remaining)).await.is_allowed(),
            "denial of the removed key must not be a broken JWKS fixture"
        );
        idp.server.verify().await;
    }

    #[tokio::test]
    async fn introspection_accepts_only_the_configured_acr_assurance() {
        for acr in ["urn:example:assurance:mfa", "urn:example:assurance:single"] {
            let idp = start_idp().await;
            let response = Mock::given(method("POST"))
                .and(path("/introspect"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "active": true, "token_type": "Bearer", "iss": idp.issuer,
                    "sub": "subject-1", "aud": "zeroclaw", "client_id": "zerocode-cli",
                    "amr": ["otp"], "acr": acr,
                })))
                .expect(1)
                .mount_as_scoped(&idp.server)
                .await;
            let mut config = idp.config(OidcValidation::Introspection);
            config.require_mfa = true;
            config.required_acr = vec!["urn:example:assurance:mfa".into()];
            config.require_at_jwt = false;
            config
                .validate("test")
                .expect("opaque introspection does not require JWT typing");
            let provider = OidcAuthProvider::new("test", config).unwrap();
            let outcome = provider.verify(&bearer("opaque-token")).await;
            if acr == "urn:example:assurance:mfa" {
                assert!(outcome.identity().expect("accepted ACR").mfa_verified);
            } else {
                assert!(matches!(
                    outcome,
                    AuthOutcome::Denied {
                        reason: DenyReason::MfaRequired
                    }
                ));
            }
            drop(response);
        }
    }

    const UNTYPED_JWT_HEADER: &str = r#"{"alg":"ES256","kid":"test-key","typ":"JWT"}"#;
    const NO_TYP_HEADER: &str = r#"{"alg":"ES256","kid":"test-key"}"#;

    fn is_bad_credential(outcome: &AuthOutcome) -> bool {
        matches!(
            outcome,
            AuthOutcome::Denied {
                reason: DenyReason::BadCredential
            }
        )
    }

    impl TestIdp {
        /// JWKS entry that waives RFC 9068 typing: the daemon's own client
        /// (`zeroclaw-daemon`) differs from the API audience (`zeroclaw`), and
        /// no declared client is the audience either.
        fn untyped_config(&self) -> OidcConfig {
            let mut config = self.config(OidcValidation::Jwks);
            config.require_at_jwt = false;
            config.client_id = "zeroclaw-daemon".into();
            config.actor_claim = "uid".into();
            config.actor_claim_marks = OidcActorKind::Human;
            config
        }

        fn untyped_user_claims(&self) -> serde_json::Value {
            let mut claims = self.good_claims();
            claims["uid"] = serde_json::json!("00u-alice");
            claims
        }
    }

    #[tokio::test]
    async fn untyped_access_tokens_are_refused_while_typing_is_required() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        for header in [UNTYPED_JWT_HEADER, NO_TYP_HEADER] {
            let token = idp.mint_with_header(header, &idp.untyped_user_claims());
            let outcome = provider.verify(&bearer(token)).await;
            assert!(is_bad_credential(&outcome), "{header}: {outcome:?}");
        }
    }

    #[tokio::test]
    async fn untyped_access_tokens_verify_once_typing_is_waived_for_a_separate_audience() {
        // Okta (no `typ`) and Entra ID (`typ: JWT`) header shapes.
        let idp = start_idp().await;
        let provider = OidcAuthProvider::new("test", idp.untyped_config()).unwrap();
        for header in [UNTYPED_JWT_HEADER, NO_TYP_HEADER] {
            let token = idp.mint_with_header(header, &idp.untyped_user_claims());
            let outcome = provider.verify(&bearer(token)).await;
            let identity = outcome.identity().unwrap_or_else(|| panic!("{header}"));
            assert_eq!(
                identity.subject,
                IdentitySubject::Oidc {
                    issuer: idp.issuer.clone(),
                    subject: "alice".into(),
                }
            );
        }
    }

    #[tokio::test]
    async fn waived_typing_refuses_an_id_token_that_also_lists_the_api_audience() {
        // OIDC Core §2: an ID token's `aud` MUST contain its client and MAY
        // list other audiences. A nonce-free ID token naming both the
        // signing-in client and the API identifier must not pass as an
        // untyped access token.
        let idp = start_idp().await;
        let provider = OidcAuthProvider::new("test", idp.untyped_config()).unwrap();
        for aud in [
            serde_json::json!(["zerocode-cli", "zeroclaw"]),
            serde_json::json!(["zeroclaw", "zerocode-cli"]),
            serde_json::json!(["zeroclaw", "some-other-api"]),
            serde_json::json!(["zeroclaw", "zeroclaw"]),
        ] {
            let mut claims = idp.untyped_user_claims();
            claims["aud"] = aud.clone();
            claims["azp"] = serde_json::json!("zerocode-cli");
            for header in [UNTYPED_JWT_HEADER, NO_TYP_HEADER] {
                let token = idp.mint_with_header(header, &claims);
                let outcome = provider.verify(&bearer(token)).await;
                assert!(is_bad_credential(&outcome), "{aud} {header}: {outcome:?}");
            }
        }
    }

    #[tokio::test]
    async fn waived_typing_accepts_exactly_the_configured_audience_as_string_or_array() {
        let idp = start_idp().await;
        let provider = OidcAuthProvider::new("test", idp.untyped_config()).unwrap();
        for aud in [
            serde_json::json!("zeroclaw"),
            serde_json::json!(["zeroclaw"]),
        ] {
            let mut claims = idp.untyped_user_claims();
            claims["aud"] = aud.clone();
            let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &claims);
            let outcome = provider.verify(&bearer(token)).await;
            assert!(outcome.identity().is_some(), "{aud}: {outcome:?}");
        }
    }

    #[tokio::test]
    async fn typed_access_tokens_keep_accepting_a_multi_valued_audience() {
        // RFC 9068 typing already distinguishes the token's purpose, so the
        // single-audience rule applies only to untyped tokens.
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let mut claims = idp.good_claims();
        claims["aud"] = serde_json::json!(["zeroclaw", "some-other-api"]);
        let outcome = provider.verify(&bearer(idp.mint(claims))).await;
        assert!(outcome.identity().is_some(), "{outcome:?}");
    }

    #[tokio::test]
    async fn waived_typing_still_refuses_other_token_types_and_id_tokens() {
        let idp = start_idp().await;
        let provider = OidcAuthProvider::new("test", idp.untyped_config()).unwrap();
        // A header naming any other JWT type is not an access token.
        for typ in ["logout+jwt", "dpop+jwt", "secevent+jwt", "JOSE"] {
            let header = format!(r#"{{"alg":"ES256","kid":"test-key","typ":"{typ}"}}"#);
            let token = idp.mint_with_header(&header, &idp.untyped_user_claims());
            let outcome = provider.verify(&bearer(token)).await;
            assert!(is_bad_credential(&outcome), "typ {typ}: {outcome:?}");
        }
        // An untyped ID token: its `aud` is the client it was issued to, and
        // it echoes the sign-in nonce. Either alone refuses it.
        let mut id_token = idp.untyped_user_claims();
        id_token["aud"] = serde_json::json!("zerocode-cli");
        let mut nonce_only = idp.untyped_user_claims();
        nonce_only["nonce"] = serde_json::json!("n-0S6_WzA2Mj");
        for claims in [id_token, nonce_only] {
            let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &claims);
            let outcome = provider.verify(&bearer(token)).await;
            assert!(is_bad_credential(&outcome), "{claims}: {outcome:?}");
        }
    }

    #[tokio::test]
    async fn waived_typing_refuses_a_back_channel_logout_token_even_for_the_api_audience() {
        // OIDC Back-Channel Logout allows a logout token typed `JWT`. It
        // carries no `nonce`, so its `events` claim is the marker that keeps
        // it out even when its `aud` happens to be the configured audience.
        let idp = start_idp().await;
        let provider = OidcAuthProvider::new("test", idp.untyped_config()).unwrap();
        let accepted = idp.untyped_user_claims();
        let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &accepted);
        assert!(provider.verify(&bearer(token)).await.identity().is_some());

        let mut logout = accepted;
        logout["sid"] = serde_json::json!("08a5019c-17e1-4977-8f42-65a12843ea02");
        for events in [
            serde_json::json!({"http://schemas.openid.net/event/backchannel-logout": {}}),
            serde_json::json!({}),
            serde_json::json!(null),
        ] {
            logout["events"] = events.clone();
            for header in [UNTYPED_JWT_HEADER, NO_TYP_HEADER] {
                let token = idp.mint_with_header(header, &logout);
                let outcome = provider.verify(&bearer(token)).await;
                assert!(
                    is_bad_credential(&outcome),
                    "{events} {header}: {outcome:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn waived_typing_without_audience_separation_is_refused_by_the_verifier() {
        // Config validation refuses this entry; the verifier must not rely
        // on that, since a provider can be built from unvalidated config.
        let idp = start_idp().await;
        for client_id in ["", "zeroclaw"] {
            let mut config = idp.untyped_config();
            config.client_id = client_id.into();
            let provider = OidcAuthProvider::new("test", config).unwrap();
            let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &idp.untyped_user_claims());
            let outcome = provider.verify(&bearer(token)).await;
            assert!(is_bad_credential(&outcome), "{client_id:?}: {outcome:?}");
        }
        let mut config = idp.untyped_config();
        config.interactive_clients.push("zeroclaw".into());
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &idp.untyped_user_claims());
        assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
    }

    /// Okta custom authorization server access token: no `typ`, client in
    /// `cid`, user marker in `uid`, no `client_id`.
    fn okta_claims(idp: &TestIdp) -> serde_json::Value {
        let mut claims = idp.untyped_user_claims();
        let object = claims.as_object_mut().unwrap();
        object.remove("client_id");
        object.insert("cid".into(), serde_json::json!("zerocode-cli"));
        claims
    }

    #[tokio::test]
    async fn a_declared_client_id_claim_names_the_client() {
        let idp = start_idp().await;
        let mut config = idp.untyped_config();
        config.client_id_claim = "cid".into();
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let token = idp.mint_with_header(NO_TYP_HEADER, &okta_claims(&idp));
        let outcome = provider.verify(&bearer(token)).await;
        assert!(outcome.identity().is_some(), "{outcome:?}");

        // Undeclared, the same token names no client and is refused.
        let provider = OidcAuthProvider::new("test", idp.untyped_config()).unwrap();
        let token = idp.mint_with_header(NO_TYP_HEADER, &okta_claims(&idp));
        assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
    }

    #[tokio::test]
    async fn a_declared_client_id_claim_contradicted_by_client_id_is_refused() {
        let idp = start_idp().await;
        let mut config = idp.untyped_config();
        config.client_id_claim = "cid".into();
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let mut claims = okta_claims(&idp);
        claims["client_id"] = serde_json::json!("someone-else");
        let token = idp.mint_with_header(NO_TYP_HEADER, &claims);
        assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
    }

    #[tokio::test]
    async fn a_declared_client_id_claim_contradicted_by_a_present_azp_is_refused() {
        // A present `azp` must agree with the declared claim; a blank one is
        // not treated as absent.
        let idp = start_idp().await;
        let mut config = idp.untyped_config();
        config.client_id_claim = "cid".into();
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let mut claims = okta_claims(&idp);
        claims["azp"] = serde_json::json!("zerocode-cli");
        let token = idp.mint_with_header(NO_TYP_HEADER, &claims);
        assert!(provider.verify(&bearer(token)).await.identity().is_some());
        for azp in ["", "  ", "someone-else"] {
            claims["azp"] = serde_json::json!(azp);
            let token = idp.mint_with_header(NO_TYP_HEADER, &claims);
            let outcome = provider.verify(&bearer(token)).await;
            assert!(is_bad_credential(&outcome), "azp {azp:?}: {outcome:?}");
        }
    }

    #[tokio::test]
    async fn a_declared_client_id_claim_has_no_azp_fallback() {
        // The Keycloak `azp` fallback applies only to the default claim: an
        // operator who named the client claim has said where it lives.
        let idp = start_idp().await;
        let mut config = idp.untyped_config();
        config.client_id_claim = "cid".into();
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let mut claims = okta_claims(&idp);
        claims.as_object_mut().unwrap().remove("cid");
        claims["azp"] = serde_json::json!("zerocode-cli");
        let token = idp.mint_with_header(NO_TYP_HEADER, &claims);
        assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
    }

    /// Entra ID v2.0 app-only (client_credentials) access token: `typ: JWT`,
    /// client only in `azp`, token id in `uti`, `sub` is the service
    /// principal's object id.
    fn entra_service_claims(idp: &TestIdp) -> serde_json::Value {
        serde_json::json!({
            "iss": idp.issuer,
            "sub": "sp-object-id",
            "aud": "zeroclaw",
            "exp": now_unix() + 600,
            "iat": now_unix(),
            "uti": "entra-token-id",
            "azp": "batch-app",
            "ver": "2.0",
        })
    }

    #[tokio::test]
    async fn entra_compatibility_requires_positive_human_evidence() {
        let idp = start_idp().await;
        let mut config = idp.untyped_config();
        config.client_id_claim = "azp".into();
        config.token_id_claim = "uti".into();
        config.actor_claim = "scp".into();
        let provider = OidcAuthProvider::new("test", config.clone()).unwrap();

        let machine = entra_service_claims(&idp);
        let mut user = machine.clone();
        user["sub"] = serde_json::json!("employee");
        user["scp"] = serde_json::json!("reports.read");
        let outcome = provider
            .verify(&bearer(idp.mint_with_header(UNTYPED_JWT_HEADER, &user)))
            .await;
        assert_eq!(
            outcome.identity().expect("delegated user").subject,
            IdentitySubject::Oidc {
                issuer: idp.issuer.clone(),
                subject: "employee".into(),
            }
        );
        let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &machine);
        assert!(is_bad_credential(&provider.verify(&bearer(token)).await));

        // A service declaration cannot supply the missing per-token evidence,
        // even when the issuer types its token but uses an alternate client claim.
        config.service_clients = vec!["batch-app".into()];
        config.actor_claim.clear();
        let provider = OidcAuthProvider::new("test", config).unwrap();
        for token in [
            idp.mint_with_header(UNTYPED_JWT_HEADER, &user),
            idp.mint(user),
        ] {
            assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
        }
    }

    fn entra_actor_config(idp: &TestIdp) -> OidcConfig {
        let mut config = idp.untyped_config();
        config.client_id_claim = "azp".into();
        config.token_id_claim = "uti".into();
        config.actor_claim = "idtyp".into();
        config.actor_claim_values = HashMap::from([
            ("app".into(), OidcActorKind::Service),
            ("user".into(), OidcActorKind::Human),
        ]);
        config
    }

    #[tokio::test]
    async fn untyped_service_needs_actor_evidence_even_with_the_standard_client_claim() {
        let idp = start_idp().await;
        let mut config = idp.untyped_config();
        config.actor_claim.clear();
        config.service_clients = vec!["reporting-batch".into()];
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let mut claims = idp.good_claims();
        claims["client_id"] = serde_json::json!("reporting-batch");
        let typed = provider.verify(&bearer(idp.mint(claims.clone()))).await;
        assert!(matches!(
            typed.identity().unwrap().subject,
            IdentitySubject::Service { .. }
        ));
        let untyped = idp.mint_with_header(UNTYPED_JWT_HEADER, &claims);
        assert!(is_bad_credential(&provider.verify(&bearer(untyped)).await));
    }

    #[tokio::test]
    async fn shared_entra_app_gets_only_the_grants_for_its_signed_actor_type() {
        use crate::security::principal_resolver::PrincipalResolver;
        use zeroclaw_api::grants::ResolvedGrants;

        let idp = start_idp().await;
        let provider = OidcAuthProvider::new("test", entra_actor_config(&idp)).unwrap();
        let mut policy = resolver_policy(&idp, "batch-app");
        let mut service_grants = ResolvedGrants::none();
        service_grants
            .resources
            .insert(Resource::Config, [Verb::Read].into());
        policy.profiles.insert("reporter".into(), service_grants);
        policy
            .oidc
            .get_mut("test")
            .unwrap()
            .service_profile_map
            .insert("batch-app".into(), "reporter".into());
        let resolver = PrincipalResolver::new(policy);

        // Both tokens name the same application and carry the mapped human
        // role. Only the signed actor type selects the applicable mapping.
        for (value, subject, actor) in [
            ("user", "employee", ActorKind::Human),
            ("app", "sp-object-id", ActorKind::Service),
        ] {
            let mut claims = entra_service_claims(&idp);
            claims["idtyp"] = serde_json::json!(value);
            claims["sub"] = serde_json::json!(subject);
            claims["realm_access"] = serde_json::json!({"roles": ["ops"]});
            let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &claims);
            let outcome = provider.verify(&bearer(token)).await;
            let resolved = resolver
                .resolve(outcome.identity().expect("verified actor"))
                .unwrap();
            assert_eq!(resolved.principal.actor, actor);
            assert_eq!(
                resolved.grants.permits(Resource::Sessions, Verb::Read),
                actor == ActorKind::Human
            );
            assert_eq!(
                resolved.grants.permits(Resource::Config, Verb::Read),
                actor == ActorKind::Service
            );
        }
    }

    #[tokio::test]
    async fn a_service_declaration_cannot_override_missing_or_conflicting_actor_evidence() {
        let idp = start_idp().await;
        let mut config = entra_actor_config(&idp);
        config.service_clients = vec!["batch-app".into()];
        let provider = OidcAuthProvider::new("test", config.clone()).unwrap();
        let mut claims = entra_service_claims(&idp);
        let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &claims);
        assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
        for marker in [
            serde_json::json!("user"),
            serde_json::json!("device"),
            serde_json::json!("APP"),
            serde_json::json!(null),
            serde_json::json!(["app"]),
            serde_json::json!(true),
        ] {
            claims["idtyp"] = marker;
            let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &claims);
            assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
        }

        // Even positive service evidence still needs the configured client
        // claim. The implicit Keycloak azp fallback remains human-only.
        config.client_id_claim = DEFAULT_OIDC_CLIENT_ID_CLAIM.into();
        let provider = OidcAuthProvider::new("test", config).unwrap();
        claims["idtyp"] = serde_json::json!("app");
        let token = idp.mint_with_header(UNTYPED_JWT_HEADER, &claims);
        assert!(is_bad_credential(&provider.verify(&bearer(token)).await));
    }

    #[tokio::test]
    async fn the_token_id_is_read_from_the_declared_claim_only() {
        let idp = start_idp().await;
        let mut uti_only = idp.good_claims();
        uti_only.as_object_mut().unwrap().remove("jti");
        uti_only["uti"] = serde_json::json!("entra-token-id");

        let mut config = idp.config(OidcValidation::Jwks);
        let provider = OidcAuthProvider::new("test", config.clone()).unwrap();
        assert!(
            is_bad_credential(&provider.verify(&bearer(idp.mint(uti_only.clone()))).await),
            "the default `jti` is required"
        );

        config.token_id_claim = "uti".into();
        let provider = OidcAuthProvider::new("test", config).unwrap();
        assert!(
            provider
                .verify(&bearer(idp.mint(uti_only)))
                .await
                .identity()
                .is_some()
        );
        // Declared `uti`: a token carrying only `jti` lacks the declared id.
        assert!(is_bad_credential(
            &provider.verify(&bearer(idp.mint(idp.good_claims()))).await
        ));
    }

    #[tokio::test]
    async fn valid_jwt_verifies_into_an_identity_without_grants() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let token = idp.mint(idp.good_claims());
        assert_eq!(provider.name(), "oidc.test");
        assert!(provider.accepts(&bearer(token.clone())));
        let out = provider.verify(&bearer(token)).await;
        let identity = out.identity().expect("verified");
        assert_eq!(
            identity.subject,
            IdentitySubject::Oidc {
                issuer: idp.issuer.clone(),
                subject: "alice".into(),
            }
        );
        assert_eq!(identity.provider_label(), "oidc.test");
        assert!(
            identity.claims.contains_key("realm_access"),
            "verified claims are carried for the resolver's mapping"
        );
        assert!(identity.expires_at.is_some());
        assert!(
            identity.revalidate_by.is_none(),
            "offline validation is bounded by expiry, not revalidation"
        );
    }

    #[tokio::test]
    async fn tampered_signature_is_denied() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let token = idp.mint(idp.good_claims());
        let mut parts: Vec<&str> = token.split('.').collect();
        let forged_payload = URL_SAFE_NO_PAD.encode(
            serde_json::json!({
                "iss": idp.issuer, "sub": "mallory", "aud": "zeroclaw",
                "exp": now_unix() + 600,
                "realm_access": {"roles": ["ops"]},
            })
            .to_string(),
        );
        parts[1] = &forged_payload;
        let forged = parts.join(".");
        let out = provider.verify(&bearer(forged)).await;
        assert!(matches!(
            out,
            AuthOutcome::Denied {
                reason: DenyReason::BadCredential
            }
        ));
    }

    #[tokio::test]
    async fn expired_token_is_denied_beyond_leeway() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let mut claims = idp.good_claims();
        claims["exp"] = serde_json::json!(now_unix() - CLOCK_LEEWAY_SECS - 10);
        let out = provider.verify(&bearer(idp.mint(claims))).await;
        assert!(matches!(
            out,
            AuthOutcome::Denied {
                reason: DenyReason::TokenExpired
            }
        ));
    }

    #[tokio::test]
    async fn not_yet_valid_token_is_denied() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let mut claims = idp.good_claims();
        claims["nbf"] = serde_json::json!(now_unix() + CLOCK_LEEWAY_SECS + 300);
        let out = provider.verify(&bearer(idp.mint(claims))).await;
        assert!(!out.is_allowed());
    }

    #[tokio::test]
    async fn wrong_audience_and_foreign_issuer_are_denied() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);

        let mut claims = idp.good_claims();
        claims["aud"] = serde_json::json!("someone-else");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );

        let mut claims = idp.good_claims();
        claims["iss"] = serde_json::json!("https://other-idp.example.com");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn id_token_nonce_marker_is_rejected_despite_valid_signature() {
        // Rev 8 token purpose: an ID token presented as an API bearer is
        // rejected even when signature, issuer, and audience all check out.
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let mut claims = idp.good_claims();
        claims["nonce"] = serde_json::json!("browser-login-nonce");
        let out = provider.verify(&bearer(idp.mint(claims))).await;
        assert!(matches!(
            out,
            AuthOutcome::Denied {
                reason: DenyReason::BadCredential
            }
        ));
    }

    #[tokio::test]
    async fn bearer_profile_demands_an_rfc_9068_access_token_type() {
        let idp = start_idp().await;
        let config = idp.config(OidcValidation::Jwks);
        let provider = OidcAuthProvider::new("test", config).unwrap();

        let untyped =
            idp.mint_with_header(r#"{"alg":"ES256","kid":"test-key"}"#, &idp.good_claims());
        assert!(!provider.verify(&bearer(untyped)).await.is_allowed());

        let typed = idp.mint_with_header(
            r#"{"alg":"ES256","kid":"test-key","typ":"at+jwt"}"#,
            &idp.good_claims(),
        );
        assert!(provider.verify(&bearer(typed)).await.is_allowed());

        let media_typed = idp.mint_with_header(
            r#"{"alg":"ES256","kid":"test-key","typ":"application/at+jwt"}"#,
            &idp.good_claims(),
        );
        assert!(provider.verify(&bearer(media_typed)).await.is_allowed());
    }

    #[tokio::test]
    async fn offline_lifetime_is_capped_by_max_auth_lifetime() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.max_auth_lifetime_secs = 300;
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let mut claims = idp.good_claims();
        claims["exp"] = serde_json::json!(now_unix() + 999_999);
        let out = provider.verify(&bearer(idp.mint(claims))).await;
        let identity = out.identity().expect("verified");
        let expires_at = identity.expires_at.expect("bounded");
        assert!(
            expires_at <= now_unix() + 301,
            "offline authentication must not outlive the configured cap"
        );
    }

    #[tokio::test]
    async fn offline_lifetime_uses_iat_and_expiry_math_is_overflow_safe() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.max_auth_lifetime_secs = 300;
        let provider = OidcAuthProvider::new("test", config).unwrap();

        let mut too_old = idp.good_claims();
        too_old["iat"] = serde_json::json!(now_unix() - 331);
        too_old["exp"] = serde_json::json!(u64::MAX);
        assert!(
            !provider
                .verify(&bearer(idp.mint(too_old)))
                .await
                .is_allowed(),
            "an old token cannot restart its offline lifetime on each verification"
        );

        let mut extreme_expiry = idp.good_claims();
        extreme_expiry["exp"] = serde_json::json!(u64::MAX);
        assert!(
            provider
                .verify(&bearer(idp.mint(extreme_expiry)))
                .await
                .is_allowed(),
            "maximal exp must not overflow the leeway comparison"
        );
    }

    #[tokio::test]
    async fn mfa_and_acr_requirements_fail_closed() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.require_mfa = true;
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let out = provider.verify(&bearer(idp.mint(idp.good_claims()))).await;
        assert!(matches!(
            out,
            AuthOutcome::Denied {
                reason: DenyReason::MfaRequired
            }
        ));

        for factor in ["otp", "hwk"] {
            let mut claims = idp.good_claims();
            claims["amr"] = serde_json::json!([factor]);
            assert!(
                !provider
                    .verify(&bearer(idp.mint(claims)))
                    .await
                    .is_allowed(),
                "{factor}-only evidence is not sufficient MFA"
            );
        }
        let mut claims = idp.good_claims();
        claims["amr"] = serde_json::json!(["otp", "hwk"]);
        let out = provider.verify(&bearer(idp.mint(claims))).await;
        assert!(
            !out.is_allowed(),
            "method labels alone are not factor proof"
        );
        let mut claims = idp.good_claims();
        claims["amr"] = serde_json::json!(["mfa"]);
        assert!(
            provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );

        let mut config = idp.config(OidcValidation::Jwks);
        config.require_mfa = true;
        config.required_acr = vec!["urn:mace:incommon:iap:silver".into()];
        let provider = OidcAuthProvider::new("test", config).unwrap();
        assert!(
            !provider
                .verify(&bearer(idp.mint(idp.good_claims())))
                .await
                .is_allowed()
        );
        let mut claims = idp.good_claims();
        claims["acr"] = serde_json::json!("urn:mace:incommon:iap:silver");
        claims["amr"] = serde_json::json!(["otp"]);
        assert!(
            provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn azp_allowlist_is_enforced_when_configured() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.allowed_authorized_parties = vec!["zerocode-cli".into()];
        config.service_clients = vec!["zerocode-cli".into()];
        let provider = OidcAuthProvider::new("test", config).unwrap();

        assert!(
            !provider
                .verify(&bearer(idp.mint(idp.good_claims())))
                .await
                .is_allowed(),
            "a missing azp fails closed when a party allowlist is configured"
        );
        let mut claims = idp.good_claims();
        claims["azp"] = serde_json::json!("zerocode-cli");
        assert!(
            provider
                .verify(&bearer(idp.mint(claims.clone())))
                .await
                .is_allowed()
        );
        claims["azp"] = serde_json::json!("rogue-client");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn service_clients_resolve_to_service_identities() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.service_clients = vec!["reporting-batch".into()];
        let provider = OidcAuthProvider::new("test", config).unwrap();

        let mut claims = idp.good_claims();
        claims["client_id"] = serde_json::json!("reporting-batch");
        claims["sub"] = serde_json::json!("provider-service-subject");
        let out = provider.verify(&bearer(idp.mint(claims))).await;
        let identity = out.identity().expect("verified");
        assert_eq!(
            identity.subject,
            IdentitySubject::Service {
                issuer: idp.issuer.clone(),
                client_id: "reporting-batch".into(),
            }
        );

        // A client declared nowhere carries no positive actor signal, so it
        // is denied whatever its `sub` looks like: never a human fallback.
        for sub in ["undeclared-client", "some-distinct-subject"] {
            let mut claims = idp.good_claims();
            claims["client_id"] = serde_json::json!("undeclared-client");
            claims["sub"] = serde_json::json!(sub);
            assert!(
                !provider
                    .verify(&bearer(idp.mint(claims)))
                    .await
                    .is_allowed(),
                "undeclared client with sub {sub:?} must not authenticate"
            );
        }

        let mut claims = idp.good_claims();
        claims["client_id"] = serde_json::json!("reporting-batch");
        claims.as_object_mut().unwrap().remove("sub");
        assert!(
            matches!(
                provider.verify(&bearer(idp.mint(claims))).await.identity().map(|identity| &identity.subject),
                Some(IdentitySubject::Service { client_id, .. }) if client_id == "reporting-batch"
            ),
            "configured services do not rely on a provider-specific subject shape"
        );

        let mut claims = idp.good_claims();
        claims.as_object_mut().unwrap().remove("client_id");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed(),
            "a token without a stable client discriminator is denied"
        );
    }

    /// A resolver policy mirroring `TestIdp::config`: `ops` → `operator` for
    /// humans, `service_client` → `operator` for services.
    fn resolver_policy(
        idp: &TestIdp,
        service_client: &str,
    ) -> crate::security::principal_resolver::ResolverPolicy {
        use crate::security::principal_resolver::{OidcMapping, ResolverPolicy};
        use zeroclaw_api::grants::ResolvedGrants;
        let mut grants = ResolvedGrants::none();
        grants
            .resources
            .insert(Resource::Sessions, [Verb::Read].into());
        ResolverPolicy {
            profiles: HashMap::from([("operator".to_string(), grants)]),
            oidc: HashMap::from([(
                "test".to_string(),
                OidcMapping {
                    issuer: idp.issuer.clone(),
                    claim_path: "realm_access.roles".into(),
                    profile_map: HashMap::from([("ops".to_string(), "operator".to_string())]),
                    service_profile_map: HashMap::from([(
                        service_client.to_string(),
                        "operator".to_string(),
                    )]),
                },
            )]),
            roster: HashMap::new(),
            roster_conflict: false,
        }
    }

    /// The machine-token subject shapes real issuers mint for client
    /// credentials, all with a mapped human role claim attached.
    fn machine_subject_shapes(client_id: &str) -> [(&'static str, String); 3] {
        [
            ("auth0 @clients", format!("{client_id}@clients")),
            (
                "keycloak service-account id",
                "3f1c2d4e-5a6b-4c7d-8e9f-0a1b2c3d4e5f".to_string(),
            ),
            ("okta equal client", client_id.to_string()),
        ]
    }

    #[tokio::test]
    async fn undeclared_machine_tokens_are_denied_on_both_paths() {
        // An undeclared client with a distinct `sub` used to become a human
        // and reach `profile_map`. With no declaration and no actor claim,
        // nothing establishes the actor class, so every shape is denied.
        let idp = start_idp().await;
        let config = idp.config(OidcValidation::Jwks);
        assert!(
            !config
                .service_clients
                .contains(&"reporting-batch".to_string())
                && !config
                    .interactive_clients
                    .contains(&"reporting-batch".to_string())
                && config.actor_claim.is_empty()
        );
        let provider = OidcAuthProvider::new("test", config).unwrap();
        for (shape, sub) in machine_subject_shapes("reporting-batch") {
            let mut claims = idp.good_claims();
            claims["client_id"] = serde_json::json!("reporting-batch");
            claims["sub"] = serde_json::json!(sub);
            let outcome = provider.verify(&bearer(idp.mint(claims))).await;
            assert!(
                matches!(
                    outcome,
                    AuthOutcome::Denied {
                        reason: DenyReason::BadCredential
                    }
                ),
                "{shape}: undeclared machine token must not verify: {outcome:?}"
            );
        }

        for (shape, sub) in machine_subject_shapes("reporting-batch") {
            let idp = start_idp().await;
            Mock::given(method("POST"))
                .and(path("/introspect"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "active": true, "token_type": "Bearer", "iss": idp.issuer,
                    "sub": sub, "aud": "zeroclaw", "client_id": "reporting-batch",
                    "realm_access": {"roles": ["ops"]},
                })))
                .expect(1)
                .mount(&idp.server)
                .await;
            let provider = idp.provider(OidcValidation::Introspection);
            let outcome = provider.verify(&bearer("opaque-token")).await;
            assert!(
                !outcome.is_allowed(),
                "{shape}: undeclared active introspection must not verify: {outcome:?}"
            );
            idp.server.verify().await;
        }
    }

    #[tokio::test]
    async fn shared_client_tokens_classify_by_actor_claim_and_resolve_apart() {
        // One client (`portal`) issues authorization-code user tokens and
        // client-credentials tokens. It is declared in neither list; the
        // operator names the claim the issuer stamps on one kind only.
        use crate::security::principal_resolver::PrincipalResolver;

        let idp = start_idp().await;
        for (marks, claim, marker_value) in [
            (OidcActorKind::Service, "gty", "client-credentials"),
            (OidcActorKind::Human, "uid", "00u1abcd"),
        ] {
            let mut config = idp.config(OidcValidation::Jwks);
            config.interactive_clients.clear();
            config.actor_claim = claim.into();
            config.actor_claim_marks = marks;
            let provider = OidcAuthProvider::new("test", config).unwrap();
            let policy = resolver_policy(&idp, "portal");
            let resolver = PrincipalResolver::new(policy.clone());

            let mut user = idp.good_claims();
            user["client_id"] = serde_json::json!("portal");
            user["sub"] = serde_json::json!("alice");
            let mut machine = idp.good_claims();
            machine["client_id"] = serde_json::json!("portal");
            machine["sub"] = serde_json::json!("portal@clients");
            match marks {
                OidcActorKind::Service => machine[claim] = serde_json::json!(marker_value),
                OidcActorKind::Human => user[claim] = serde_json::json!(marker_value),
            }

            let user_identity = provider
                .verify(&bearer(idp.mint(user)))
                .await
                .identity()
                .expect("genuine user on a shared client verifies")
                .clone();
            assert_eq!(
                user_identity.subject,
                IdentitySubject::Oidc {
                    issuer: idp.issuer.clone(),
                    subject: "alice".into(),
                },
                "{claim}: the user stays human"
            );
            let resolved = resolver.resolve(&user_identity).expect("human resolves");
            assert_eq!(resolved.principal.actor, ActorKind::Human);
            assert!(resolved.grants.permits(Resource::Sessions, Verb::Read));

            let machine_identity = provider
                .verify(&bearer(idp.mint(machine)))
                .await
                .identity()
                .expect("machine token on a shared client verifies")
                .clone();
            assert_eq!(
                machine_identity.subject,
                IdentitySubject::Service {
                    issuer: idp.issuer.clone(),
                    client_id: "portal".into(),
                },
                "{claim}: the machine token is a service despite its mapped role claim"
            );
            let resolved = resolver
                .resolve(&machine_identity)
                .expect("service resolves");
            assert_eq!(resolved.principal.actor, ActorKind::Service);
            assert!(resolved.grants.permits(Resource::Sessions, Verb::Read));

            // Mixed maps keep the two apart: without a service mapping the
            // machine is entitled to nothing, and without a human mapping the
            // user is, even though both carry the mapped `ops` role.
            let mut service_only = policy.clone();
            service_only
                .oidc
                .get_mut("test")
                .unwrap()
                .profile_map
                .clear();
            let service_only = PrincipalResolver::new(service_only);
            assert!(matches!(
                service_only.resolve(&user_identity),
                Err(DenyReason::NotEntitled)
            ));
            assert!(service_only.resolve(&machine_identity).is_ok());
            let mut human_only = policy;
            human_only
                .oidc
                .get_mut("test")
                .unwrap()
                .service_profile_map
                .clear();
            let human_only = PrincipalResolver::new(human_only);
            assert!(human_only.resolve(&user_identity).is_ok());
            assert!(matches!(
                human_only.resolve(&machine_identity),
                Err(DenyReason::NotEntitled)
            ));
        }
    }

    #[tokio::test]
    async fn actor_claim_evidence_contradicting_a_declaration_is_denied() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.service_clients = vec!["reporting-batch".into()];
        config.actor_claim = "gty".into();
        config.actor_claim_marks = OidcActorKind::Service;
        let provider = OidcAuthProvider::new("test", config).unwrap();

        // Consistent: declared service carrying the service marker, declared
        // interactive client without it.
        let mut machine = idp.good_claims();
        machine["client_id"] = serde_json::json!("reporting-batch");
        machine["gty"] = serde_json::json!("client-credentials");
        assert!(
            provider
                .verify(&bearer(idp.mint(machine)))
                .await
                .is_allowed()
        );
        assert!(
            provider
                .verify(&bearer(idp.mint(idp.good_claims())))
                .await
                .is_allowed()
        );

        // Contradictions: a declared interactive client presenting machine
        // evidence, and a declared service without it.
        let mut human_with_marker = idp.good_claims();
        human_with_marker["gty"] = serde_json::json!("client-credentials");
        assert!(
            !provider
                .verify(&bearer(idp.mint(human_with_marker)))
                .await
                .is_allowed(),
            "an interactive client's token carrying the service marker is ambiguous"
        );
        let mut service_without_marker = idp.good_claims();
        service_without_marker["client_id"] = serde_json::json!("reporting-batch");
        assert!(
            !provider
                .verify(&bearer(idp.mint(service_without_marker)))
                .await
                .is_allowed(),
            "a declared service's token lacking the service marker is ambiguous"
        );

        // A null marker is absence, not presence.
        let mut null_marker = idp.good_claims();
        null_marker["client_id"] = serde_json::json!("reporting-batch");
        null_marker["gty"] = serde_json::Value::Null;
        assert!(
            !provider
                .verify(&bearer(idp.mint(null_marker)))
                .await
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn interactive_clients_need_a_subject_never_a_sub_client_relationship() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        // The declared interactive client is the positive human signal; a
        // token without a subject still authenticates nobody.
        let mut claims = idp.good_claims();
        claims.as_object_mut().unwrap().remove("sub");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );
        let mut claims = idp.good_claims();
        claims["sub"] = serde_json::json!("  ");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );
    }

    #[tokio::test]
    async fn unknown_kid_refreshes_jwks_at_most_once_per_cooldown() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        // Prime the caches (discovery + jwks fetch #1 via the good token).
        assert!(
            provider
                .verify(&bearer(idp.mint(idp.good_claims())))
                .await
                .is_allowed()
        );
        // Permit one refresh, then prove a second unknown key cannot fetch
        // again inside the cooldown. Keep the access-token type valid so
        // both requests reach the key lookup instead of the header gate.
        *provider.jwks_refresh_after.lock() = None;
        let bad = idp.mint_with_header(
            r#"{"alg":"ES256","kid":"rotated-away","typ":"at+jwt"}"#,
            &idp.good_claims(),
        );
        assert!(!provider.verify(&bearer(bad.clone())).await.is_allowed());
        assert!(!provider.verify(&bearer(bad)).await.is_allowed());
        let jwks_fetches = idp
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/jwks")
            .count();
        assert_eq!(jwks_fetches, 2, "one initial fetch and one bounded refresh");
    }

    #[tokio::test]
    async fn stale_known_kid_refreshes_the_jwks_cache() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let token = idp.mint(idp.good_claims());
        assert!(provider.verify(&bearer(token.clone())).await.is_allowed());
        let before = idp
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/jwks")
            .count();
        *provider.jwks_fresh_until.lock() = Some(Instant::now() - Duration::from_secs(1));
        *provider.jwks_refresh_after.lock() = None;
        assert!(provider.verify(&bearer(token)).await.is_allowed());
        let after = idp
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == "/jwks")
            .count();
        assert_eq!(after, before + 1, "a stale known kid must refresh");
    }

    /// How the JWKS gate answers a request it holds.
    enum GateAnswer {
        /// The fixture's key set, with this status.
        Keys(u16),
        /// Nothing at all.
        Stall,
        /// The headers and half the body, then nothing more.
        StallBody,
    }

    /// A JWKS endpoint under the test's control: it reports each request as
    /// it arrives and answers only when the test says how.
    struct JwksGate {
        arrivals: tokio::sync::mpsc::UnboundedReceiver<()>,
        answers: tokio::sync::mpsc::UnboundedSender<GateAnswer>,
        fetches: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl JwksGate {
        /// Serve `idp`'s key set from the gate, and point its discovery there.
        async fn start(idp: &TestIdp) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let jwks_uri = format!("http://{}/jwks", listener.local_addr().unwrap());
            Mock::given(method("GET"))
                .and(path("/.well-known/openid-configuration"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issuer": idp.issuer,
                    "jwks_uri": jwks_uri,
                })))
                .with_priority(1)
                .mount(&idp.server)
                .await;
            let body = serde_json::json!({"keys": [public_jwk(&idp.key, "test-key")]}).to_string();
            let (arrived, arrivals) = tokio::sync::mpsc::unbounded_channel();
            let (answers, mut answer) = tokio::sync::mpsc::unbounded_channel();
            let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counted = Arc::clone(&fetches);
            ::zeroclaw_spawn::spawn!(async move {
                // Stalled connections stay open for as long as the gate runs.
                let mut held = Vec::new();
                while let Ok((mut socket, _)) = listener.accept().await {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(count) => request.extend_from_slice(&buf[..count]),
                        }
                    }
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = arrived.send(());
                    let Some(answer) = answer.recv().await else {
                        return;
                    };
                    let response = match answer {
                        GateAnswer::Keys(status) => format!(
                            "HTTP/1.1 {status} Gate\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        ),
                        GateAnswer::Stall => String::new(),
                        GateAnswer::StallBody => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
                            body.len(),
                            &body[..body.len() / 2]
                        ),
                    };
                    // The client may have gone already; its test checks that.
                    let _ = socket.write_all(response.as_bytes()).await;
                    held.push(socket);
                }
            });
            Self {
                arrivals,
                answers,
                fetches,
            }
        }

        /// Wait until the gate holds a request.
        async fn arrival(&mut self) {
            tokio::time::timeout(Duration::from_secs(5), self.arrivals.recv())
                .await
                .expect("a JWKS request reaches the gate")
                .unwrap();
        }

        fn answer(&self, answer: GateAnswer) {
            self.answers.send(answer).unwrap();
        }

        fn fetches(&self) -> usize {
            self.fetches.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    type Check<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = AuthOutcome> + Send + 'a>>;

    /// Drive `check` until its JWKS request is held at the gate.
    async fn hold_at_gate(check: &mut Check<'_>, gate: &mut JwksGate) {
        tokio::select! {
            outcome = check.as_mut() => panic!("the check ended before its fetch was answered: {outcome:?}"),
            () = gate.arrival() => {}
        }
    }

    /// Poll each check once. A check waiting for the fetch in flight is
    /// still pending; one that was answered at once is returned.
    async fn ended_at_once(checks: &mut [Check<'_>]) -> Vec<AuthOutcome> {
        let mut ended = Vec::new();
        for check in checks {
            if let std::task::Poll::Ready(outcome) = futures_util::poll!(check.as_mut()) {
                ended.push(outcome);
            }
        }
        ended
    }

    /// Check `credential` once, answering its fetch through the gate.
    async fn prime(provider: &OidcAuthProvider, credential: &Credential, gate: &mut JwksGate) {
        let mut check = provider.verify(credential);
        hold_at_gate(&mut check, gate).await;
        gate.answer(GateAnswer::Keys(200));
        assert!(check.await.is_allowed());
    }

    fn denied(outcome: &AuthOutcome, expected: DenyReason) -> bool {
        matches!(outcome, AuthOutcome::Denied { reason } if *reason == expected)
    }

    #[tokio::test]
    async fn verifications_during_a_jwks_fetch_are_not_refused() {
        // A fresh provider (every daemon start and config reload builds one)
        // or an expired cache has to fetch the JWKS. A check made while that
        // fetch is in flight waits for it instead of being refused, and starts
        // no fetch of its own.
        for primed in [false, true] {
            let idp = start_idp().await;
            let mut gate = JwksGate::start(&idp).await;
            let provider = idp.provider(OidcValidation::Jwks);
            let credential = bearer(idp.mint(idp.good_claims()));
            if primed {
                prime(&provider, &credential, &mut gate).await;
                expire_jwks(&provider);
            }
            let mut first = provider.verify(&credential);
            hold_at_gate(&mut first, &mut gate).await;
            let mut second = vec![provider.verify(&credential)];
            let ended = ended_at_once(&mut second).await;
            assert!(
                ended.is_empty(),
                "primed={primed}: the second check did not wait: {ended:?}"
            );
            gate.answer(GateAnswer::Keys(200));
            let (first, second) = tokio::join!(first, second.pop().unwrap());
            assert!(first.is_allowed(), "primed={primed}: {first:?}");
            assert!(second.is_allowed(), "primed={primed}: {second:?}");
            assert_eq!(
                gate.fetches(),
                if primed { 2 } else { 1 },
                "primed={primed}"
            );
        }
    }

    #[tokio::test]
    async fn a_burst_of_checks_shares_one_jwks_fetch() {
        let idp = start_idp().await;
        let mut gate = JwksGate::start(&idp).await;
        let provider = idp.provider(OidcValidation::Jwks);
        let credential = bearer(idp.mint(idp.good_claims()));
        let mut first = provider.verify(&credential);
        hold_at_gate(&mut first, &mut gate).await;
        let mut burst: Vec<_> = (0..31).map(|_| provider.verify(&credential)).collect();
        let ended = ended_at_once(&mut burst).await;
        assert!(
            ended.is_empty(),
            "{} of 31 did not wait: {:?}",
            ended.len(),
            ended[0]
        );
        gate.answer(GateAnswer::Keys(200));
        let (first, mut outcomes) = tokio::join!(first, futures_util::future::join_all(burst));
        outcomes.push(first);
        assert!(outcomes.iter().all(AuthOutcome::is_allowed), "{outcomes:?}");
        assert_eq!(gate.fetches(), 1);
    }

    #[tokio::test]
    async fn a_failed_jwks_fetch_denies_every_check_waiting_for_it() {
        // The expired cache still holds the token's key; no check may fall
        // back to it when the refresh fails.
        let idp = start_idp().await;
        let mut gate = JwksGate::start(&idp).await;
        let provider = idp.provider(OidcValidation::Jwks);
        let credential = bearer(idp.mint(idp.good_claims()));
        prime(&provider, &credential, &mut gate).await;
        expire_jwks(&provider);
        let mut first = provider.verify(&credential);
        hold_at_gate(&mut first, &mut gate).await;
        let mut waiting: Vec<_> = (0..15).map(|_| provider.verify(&credential)).collect();
        let ended = ended_at_once(&mut waiting).await;
        assert!(
            ended.is_empty(),
            "{} of 15 did not wait: {:?}",
            ended.len(),
            ended[0]
        );
        gate.answer(GateAnswer::Keys(503));
        let (first, mut outcomes) = tokio::join!(first, futures_util::future::join_all(waiting));
        outcomes.push(first);
        assert!(
            outcomes
                .iter()
                .all(|outcome| denied(outcome, DenyReason::Misconfigured)),
            "{outcomes:?}"
        );
        assert_eq!(gate.fetches(), 2, "the priming fetch and one refresh");
    }

    #[tokio::test]
    async fn unknown_kids_share_the_fetch_in_flight_then_the_cooldown_holds() {
        let idp = start_idp().await;
        let mut gate = JwksGate::start(&idp).await;
        let provider = idp.provider(OidcValidation::Jwks);
        prime(&provider, &bearer(idp.mint(idp.good_claims())), &mut gate).await;
        // Past the priming fetch's cooldown, an unknown kid may fetch once.
        *provider.jwks_refresh_after.lock() = None;
        let unknown = bearer(idp.mint_with_header(
            r#"{"alg":"ES256","kid":"rotated-away","typ":"at+jwt"}"#,
            &idp.good_claims(),
        ));
        let mut first = provider.verify(&unknown);
        hold_at_gate(&mut first, &mut gate).await;
        let mut waiting: Vec<_> = (0..15).map(|_| provider.verify(&unknown)).collect();
        let ended = ended_at_once(&mut waiting).await;
        assert!(
            ended.is_empty(),
            "{} of 15 did not wait: {:?}",
            ended.len(),
            ended[0]
        );
        gate.answer(GateAnswer::Keys(200));
        let (first, mut outcomes) = tokio::join!(first, futures_util::future::join_all(waiting));
        outcomes.push(first);
        assert!(
            outcomes
                .iter()
                .all(|outcome| denied(outcome, DenyReason::BadCredential)),
            "{outcomes:?}"
        );
        assert_eq!(gate.fetches(), 2, "the priming fetch and one refresh");
        // Within the cooldown that fetch claimed, more unknown kids are denied
        // without a fetch. An answer is queued so a fetch made anyway is
        // counted rather than stuck.
        gate.answer(GateAnswer::Keys(200));
        let outcomes =
            futures_util::future::join_all((0..16).map(|_| provider.verify(&unknown))).await;
        assert!(
            outcomes
                .iter()
                .all(|outcome| denied(outcome, DenyReason::BadCredential)),
            "{outcomes:?}"
        );
        assert_eq!(gate.fetches(), 2, "no fetch during the cooldown");
    }

    #[tokio::test]
    async fn a_jwks_fetch_outlives_the_check_that_started_it() {
        // The check that starts a fetch can be dropped mid-fetch, as when its
        // client goes away. Checks already waiting and checks arriving after
        // the drop must neither hang nor be refused, and no second fetch
        // starts.
        let idp = start_idp().await;
        let mut gate = JwksGate::start(&idp).await;
        let provider = idp.provider(OidcValidation::Jwks);
        let credential = bearer(idp.mint(idp.good_claims()));
        let mut starter = provider.verify(&credential);
        hold_at_gate(&mut starter, &mut gate).await;
        let mut waiting = vec![provider.verify(&credential)];
        let ended = ended_at_once(&mut waiting).await;
        assert!(ended.is_empty(), "an earlier check did not wait: {ended:?}");
        drop(starter);
        waiting.push(provider.verify(&credential));
        let ended = ended_at_once(&mut waiting[1..]).await;
        assert!(ended.is_empty(), "a later check did not wait: {ended:?}");
        gate.answer(GateAnswer::Keys(200));
        let outcomes = tokio::time::timeout(
            Duration::from_secs(5),
            futures_util::future::join_all(waiting),
        )
        .await
        .expect("checks waiting on a dropped starter's fetch must not hang");
        assert!(outcomes.iter().all(AuthOutcome::is_allowed), "{outcomes:?}");
        assert_eq!(gate.fetches(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_check_that_saw_the_cache_stale_as_a_fetch_ended_is_not_refused() {
        // A check finds the cache stale; before it reaches the fetch, another
        // check's fetch ends and refreshes the cache. It must use the fresh
        // cache, not be refused by the cooldown that fetch claimed.
        for primed in [false, true] {
            let idp = start_idp().await;
            let mut gate = JwksGate::start(&idp).await;
            let provider = idp.provider(OidcValidation::Jwks);
            let credential = bearer(idp.mint(idp.good_claims()));
            if primed {
                prime(&provider, &credential, &mut gate).await;
                expire_jwks(&provider);
            }
            let pause = StalePause::default();
            *provider.stale_check_pause.lock() = Some(pause.clone());
            let mut late = provider.verify(&credential);
            assert!(
                futures_util::poll!(late.as_mut()).is_pending(),
                "primed={primed}: the late check is held after finding the cache stale"
            );
            pause.reached.notified().await;
            let mut first = provider.verify(&credential);
            hold_at_gate(&mut first, &mut gate).await;
            gate.answer(GateAnswer::Keys(200));
            let first = first.await;
            assert!(first.is_allowed(), "primed={primed}: {first:?}");
            // An answer is queued so a second fetch is counted rather than stuck.
            gate.answer(GateAnswer::Keys(200));
            pause.release.notify_one();
            let late = tokio::time::timeout(Duration::from_secs(5), late)
                .await
                .expect("the late check must not hang");
            assert!(late.is_allowed(), "primed={primed}: {late:?}");
            assert_eq!(
                gate.fetches(),
                if primed { 2 } else { 1 },
                "primed={primed}"
            );
        }
    }

    #[tokio::test]
    async fn a_stalled_key_fetch_denies_every_check_within_the_client_timeout() {
        // A check waits as long as the fetch in flight, and the provider's HTTP
        // client timeout bounds that fetch (15 s per request, so about 30 s
        // when discovery isn't cached yet). The test shortens it to 300 ms.
        for stall in ["jwks headers", "jwks body", "discovery"] {
            let idp = start_idp().await;
            let mut gate = None;
            if stall == "discovery" {
                Mock::given(method("GET"))
                    .and(path("/.well-known/openid-configuration"))
                    .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
                    .with_priority(1)
                    .mount(&idp.server)
                    .await;
            } else {
                gate = Some(JwksGate::start(&idp).await);
            }
            let provider = OidcAuthProvider {
                http: reqwest::Client::builder()
                    .timeout(Duration::from_millis(300))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                ..idp.provider(OidcValidation::Jwks)
            };
            let credential = bearer(idp.mint(idp.good_claims()));
            let mut first = provider.verify(&credential);
            if let Some(gate) = gate.as_mut() {
                hold_at_gate(&mut first, gate).await;
                gate.answer(if stall == "jwks body" {
                    GateAnswer::StallBody
                } else {
                    GateAnswer::Stall
                });
            } else {
                assert!(futures_util::poll!(first.as_mut()).is_pending(), "{stall}");
            }
            let mut waiting: Vec<_> = (0..7).map(|_| provider.verify(&credential)).collect();
            let ended = ended_at_once(&mut waiting).await;
            assert!(ended.is_empty(), "{stall}: did not wait: {ended:?}");
            let (first, mut outcomes) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(first, futures_util::future::join_all(waiting))
            })
            .await
            .unwrap_or_else(|_| panic!("{stall}: a stalled fetch must end at the client timeout"));
            outcomes.push(first);
            assert!(
                outcomes
                    .iter()
                    .all(|outcome| denied(outcome, DenyReason::Misconfigured)),
                "{stall}: {outcomes:?}"
            );
            let requests = idp.server.received_requests().await.unwrap();
            let discoveries = requests
                .iter()
                .filter(|request| request.url.path() == "/.well-known/openid-configuration")
                .count();
            assert_eq!(discoveries, 1, "{stall}: one discovery request");
            let jwks_fetches = gate.as_ref().map_or(0, JwksGate::fetches)
                + requests
                    .iter()
                    .filter(|request| request.url.path() == "/jwks")
                    .count();
            assert_eq!(
                jwks_fetches,
                usize::from(stall != "discovery"),
                "{stall}: JWKS requests"
            );
        }
    }

    #[test]
    fn discovered_endpoints_require_https_or_exact_loopback() {
        assert!(validate_discovered_endpoint("https://idp.example.com/jwks", "jwks_uri").is_ok());
        assert!(validate_discovered_endpoint("http://127.0.0.1/jwks", "jwks_uri").is_ok());
        assert!(validate_discovered_endpoint("http://idp.example.com/jwks", "jwks_uri").is_err());
        assert!(
            validate_discovered_endpoint("https://user:pass@idp.example.com/jwks", "jwks_uri")
                .is_err()
        );
    }

    #[test]
    fn jwk_eligibility_requires_signature_verification_permission() {
        let mut key = Jwk {
            kid: Some("test".into()),
            kty: "EC".into(),
            alg: Some("ES256".into()),
            key_use: Some("sig".into()),
            key_ops: vec!["verify".into()],
            n: None,
            e: None,
            x: None,
            y: None,
            crv: Some("P-256".into()),
        };
        assert!(is_verification_key(&key));
        key.key_ops = vec!["sign".into()];
        assert!(!is_verification_key(&key));
        key.key_ops.clear();
        key.key_use = Some("enc".into());
        assert!(!is_verification_key(&key));
    }

    #[test]
    fn jwks_rejects_missing_or_duplicate_key_ids() {
        let key = |kid: Option<&str>| Jwk {
            kid: kid.map(str::to_owned),
            kty: "EC".into(),
            alg: Some("ES256".into()),
            key_use: Some("sig".into()),
            key_ops: vec!["verify".into()],
            n: None,
            e: None,
            x: None,
            y: None,
            crv: Some("P-256".into()),
        };
        assert!(
            select_verification_keys(JwkSet {
                keys: vec![key(None)]
            })
            .is_err()
        );
        assert!(
            select_verification_keys(JwkSet {
                keys: vec![key(Some("   "))]
            })
            .is_err()
        );
        assert!(
            select_verification_keys(JwkSet {
                keys: vec![key(Some("same")), key(Some("same"))],
            })
            .is_err()
        );
        let mut ineligible = key(Some("same"));
        ineligible.key_use = Some("enc".into());
        for keys in [
            vec![ineligible.clone(), key(Some("same"))],
            vec![key(Some("same")), ineligible],
        ] {
            assert!(
                select_verification_keys(JwkSet { keys }).is_err(),
                "duplicate ids must be rejected regardless of eligibility or order"
            );
        }
        assert!(
            select_verification_keys(JwkSet {
                keys: vec![key(Some(""))],
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn unsupported_algorithms_are_denied() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        for header in [
            r#"{"alg":"HS256","kid":"test-key","typ":"at+jwt"}"#,
            r#"{"alg":"none","kid":"test-key","typ":"at+jwt"}"#,
        ] {
            let token = idp.mint_with_header(header, &idp.good_claims());
            assert!(
                !provider.verify(&bearer(token)).await.is_allowed(),
                "alg from {header} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn discovery_issuer_mismatch_fails_closed() {
        let server = MockServer::builder().start().await;
        let issuer = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": "https://evil.example.com",
                "jwks_uri": format!("{issuer}/jwks"),
            })))
            .mount(&server)
            .await;
        let config = OidcConfig {
            issuer: issuer.clone(),
            audience: "zeroclaw".into(),
            claim_path: "groups".into(),
            profile_map: HashMap::from([("ops".to_string(), "operator".to_string())]),
            ..OidcConfig::default()
        };
        let provider = OidcAuthProvider::new("test", config).unwrap();
        // Call discovery directly: an invalid JWT header would otherwise be
        // rejected before the claimed discovery branch is exercised.
        assert!(provider.discovery().await.is_err());
    }

    #[tokio::test]
    async fn introspection_active_token_verifies_with_revalidation_deadline() {
        let idp = start_idp().await;
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "active": true,
                "token_type": "Bearer",
                "iss": idp.issuer,
                "sub": "bob",
                "aud": "zeroclaw",
                "exp": now_unix() + 600,
                "client_id": "zerocode-cli",
                "realm_access": {"roles": ["ops"]},
            })))
            .mount(&idp.server)
            .await;
        let provider = idp.provider(OidcValidation::Introspection);
        let out = provider.verify(&bearer("opaque-token")).await;
        let identity = out.identity().expect("verified via introspection");
        assert_eq!(
            identity.subject,
            IdentitySubject::Oidc {
                issuer: idp.issuer.clone(),
                subject: "bob".into(),
            }
        );
        let deadline = identity.revalidate_by.expect("bounded revalidation");
        assert!(
            deadline <= now_unix() + provider.config.revalidation_secs + 1,
            "revalidation deadline must honor revalidation_secs"
        );
    }

    #[tokio::test]
    async fn introspection_binds_active_tokens_to_bearer_purpose_and_audience() {
        for (token_type, audience, allowed) in [
            (Some("Bearer"), Some("zeroclaw"), true),
            (Some("MAC"), Some("zeroclaw"), false),
            (None, Some("zeroclaw"), false),
            (Some("Bearer"), Some("other-resource"), false),
            // An active refresh credential reported with its own token type,
            // and an active response that omits the audience entirely.
            (Some("refresh_token"), Some("zeroclaw"), false),
            (Some("Bearer"), None, false),
        ] {
            let idp = start_idp().await;
            let mut response = serde_json::json!({
                "active": true,
                "iss": idp.issuer,
                "sub": "bob",
                "client_id": "zerocode-cli",
            });
            if let Some(token_type) = token_type {
                response["token_type"] = serde_json::json!(token_type);
            }
            if let Some(audience) = audience {
                response["aud"] = serde_json::json!(audience);
            }
            Mock::given(method("POST"))
                .and(path("/introspect"))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .expect(1)
                .mount(&idp.server)
                .await;
            let provider = idp.provider(OidcValidation::Introspection);
            assert_eq!(
                provider.verify(&bearer("opaque-token")).await.is_allowed(),
                allowed,
                "token_type={token_type:?}, audience={audience:?}"
            );
            let request = idp
                .server
                .received_requests()
                .await
                .unwrap()
                .into_iter()
                .find(|request| request.url.path() == "/introspect")
                .expect("introspection request");
            assert_eq!(
                request.body,
                b"token=opaque-token&token_type_hint=access_token"
            );
            idp.server.verify().await;
        }
    }

    /// Mount an untyped (fosite-shaped) active introspection answer.
    async fn mount_untyped_introspection(idp: &TestIdp, aud: serde_json::Value, client_id: &str) {
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "active": true,
                "sub": "bob",
                "aud": aud,
                "exp": now_unix() + 600,
                "client_id": client_id,
                "realm_access": {"roles": ["ops"]},
            })))
            .expect(1)
            .mount(&idp.server)
            .await;
    }

    /// Claims of an access token the `zeroclaw` client obtained at login.
    fn own_login_claims(idp: &TestIdp) -> serde_json::Value {
        let mut claims = idp.good_claims();
        claims["client_id"] = serde_json::json!("zeroclaw");
        claims
    }

    fn own_login_client_config(idp: &TestIdp) -> OidcConfig {
        let mut config = idp.config(OidcValidation::Introspection);
        config.interactive_clients = vec!["zeroclaw".into()];
        config
    }

    #[tokio::test]
    async fn untyped_introspection_accepted_only_for_own_interactive_login_token() {
        // fosite-based issuers (Pocket ID) omit token_type; the answer is
        // accepted only when aud is the configured audience (optionally plus
        // the issuer, as Pocket ID writes for identity scopes), which is also
        // the answer's client_id and a declared interactive client.
        // `ISSUER` stands for the test issuer's URL.
        for (aud, client_id, interactive, allowed) in [
            (serde_json::json!(["zeroclaw"]), "zeroclaw", true, true),
            (
                serde_json::json!(["zeroclaw", "ISSUER"]),
                "zeroclaw",
                true,
                true,
            ),
            (
                serde_json::json!(["ISSUER", "zeroclaw"]),
                "zeroclaw",
                true,
                true,
            ),
            (serde_json::json!(["ISSUER"]), "zeroclaw", true, false),
            (
                serde_json::json!(["zeroclaw", "ISSUER", "other"]),
                "zeroclaw",
                true,
                false,
            ),
            (
                serde_json::json!(["zeroclaw", "ISSUER"]),
                "zeroclaw",
                false,
                false,
            ),
            (serde_json::json!("zeroclaw"), "zeroclaw", true, true),
            (serde_json::json!(["zeroclaw"]), "zeroclaw", false, false),
            (serde_json::json!(["zeroclaw"]), "other-client", true, false),
            (
                serde_json::json!(["zeroclaw", "other"]),
                "zeroclaw",
                true,
                false,
            ),
            (serde_json::json!(["other"]), "zeroclaw", true, false),
        ] {
            let idp = start_idp().await;
            let aud: serde_json::Value =
                serde_json::from_str(&aud.to_string().replace("ISSUER", &idp.issuer)).unwrap();
            mount_untyped_introspection(&idp, aud.clone(), client_id).await;
            let mut config = own_login_client_config(&idp);
            if !interactive {
                config.interactive_clients = vec!["zerocode-cli".into()];
            }
            let provider = OidcAuthProvider::new("test", config).unwrap();
            // An issuer-signed RFC 9068 access token, as Pocket ID mints,
            // carrying the same audience as the introspection answer.
            let mut claims = own_login_claims(&idp);
            claims["aud"] = aud.clone();
            let token = idp.mint(claims);
            assert_eq!(
                provider.verify(&bearer(token)).await.is_allowed(),
                allowed,
                "aud={aud}, client_id={client_id}, interactive={interactive}"
            );
            idp.server.verify().await;
        }
    }

    #[tokio::test]
    async fn untyped_introspection_denies_credentials_not_proven_access_tokens() {
        // fosite introspection falls back to refresh-token validation and
        // writes the same untyped answer for a refresh token issued to the
        // same client and audience. Client identity does not establish
        // purpose, so the credential itself must be an issuer-signed
        // `at+jwt`.
        let foreign = start_idp().await;
        let untyped_header = r#"{"alg":"ES256","kid":"test-key","typ":"JWT"}"#;
        let refresh_header = r#"{"alg":"ES256","kid":"test-key","typ":"refresh+jwt"}"#;
        for label in [
            "opaque refresh token",
            "opaque token",
            "untyped JWT",
            "non-access JWT type",
            "at+jwt signed by another key",
        ] {
            let idp = start_idp().await;
            let token = match label {
                // fosite HMAC refresh token shape: opaque `<key>.<signature>`.
                "opaque refresh token" => "ory_rt_aGVsbG8.c2lnbmF0dXJl".to_string(),
                "opaque token" => "opaque-token".to_string(),
                "untyped JWT" => idp.mint_with_header(untyped_header, &own_login_claims(&idp)),
                "non-access JWT type" => {
                    idp.mint_with_header(refresh_header, &own_login_claims(&idp))
                }
                _ => foreign.mint(own_login_claims(&foreign)),
            };
            mount_untyped_introspection(&idp, serde_json::json!(["zeroclaw"]), "zeroclaw").await;
            let provider = OidcAuthProvider::new("test", own_login_client_config(&idp)).unwrap();
            let outcome = provider.verify(&bearer(token)).await;
            assert!(is_bad_credential(&outcome), "{label}: {outcome:?}");
            idp.server.verify().await;
        }
    }

    #[tokio::test]
    async fn explicit_purpose_markers_deny_non_access_credentials() {
        // A generic `Bearer` token type cannot tell an access token from a
        // refresh token; where the issuer stamps an explicit marker
        // (Keycloak `typ`, Cognito `token_use`), it is enforced on both
        // paths, and an access-token marker still verifies.
        let rows: [(&str, &str, bool); 7] = [
            ("typ", "Bearer", true),
            ("typ", "at+jwt", true),
            ("typ", "Refresh", false),
            ("typ", "ID", false),
            ("typ", "Offline", false),
            ("token_use", "access", true),
            ("token_use", "id", false),
        ];
        for (marker, value, allowed) in rows {
            let idp = start_idp().await;
            Mock::given(method("POST"))
                .and(path("/introspect"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "active": true, "token_type": "Bearer", "iss": idp.issuer,
                    "sub": "bob", "aud": "zeroclaw", "client_id": "zerocode-cli",
                    marker: value,
                })))
                .expect(1)
                .mount(&idp.server)
                .await;
            let provider = idp.provider(OidcValidation::Introspection);
            assert_eq!(
                provider.verify(&bearer("opaque-token")).await.is_allowed(),
                allowed,
                "introspection {marker}={value}"
            );
            idp.server.verify().await;

            let provider = idp.provider(OidcValidation::Jwks);
            let mut claims = idp.good_claims();
            claims[marker] = serde_json::json!(value);
            assert_eq!(
                provider
                    .verify(&bearer(idp.mint(claims)))
                    .await
                    .is_allowed(),
                allowed,
                "jwks payload {marker}={value}"
            );
        }
    }

    #[tokio::test]
    async fn introspection_inactive_token_is_denied() {
        let idp = start_idp().await;
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"active": false})),
            )
            .mount(&idp.server)
            .await;
        let provider = idp.provider(OidcValidation::Introspection);
        assert!(!provider.verify(&bearer("revoked-token")).await.is_allowed());
    }

    #[tokio::test]
    async fn introspection_mfa_requires_aggregate_or_acr_assurance() {
        let idp = start_idp().await;
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "active": true, "token_type": "Bearer", "iss": idp.issuer,
                "sub": "bob", "aud": "zeroclaw", "amr": ["otp"],
                "client_id": "zerocode-cli"
            })))
            .mount(&idp.server)
            .await;
        let mut config = idp.config(OidcValidation::Introspection);
        config.require_mfa = true;
        let provider = OidcAuthProvider::new("test", config).unwrap();
        assert!(!provider.verify(&bearer("opaque-token")).await.is_allowed());

        let idp = start_idp().await;
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "active": true, "token_type": "Bearer", "iss": idp.issuer,
                "sub": "bob", "aud": "zeroclaw", "amr": ["mfa"],
                "client_id": "zerocode-cli"
            })))
            .mount(&idp.server)
            .await;
        let mut config = idp.config(OidcValidation::Introspection);
        config.require_mfa = true;
        let provider = OidcAuthProvider::new("test", config).unwrap();
        assert!(provider.verify(&bearer("opaque-token")).await.is_allowed());
    }

    #[tokio::test]
    async fn introspection_transport_failure_fails_closed() {
        let idp = start_idp().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/introspect", listener.local_addr().unwrap());
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": idp.issuer,
                "introspection_endpoint": endpoint,
            })))
            .with_priority(1)
            .mount(&idp.server)
            .await;
        let refusing_endpoint = ::zeroclaw_spawn::spawn!(async move {
            while let Ok((connection, _)) = listener.accept().await {
                drop(connection);
            }
        });
        let provider = idp.provider(OidcValidation::Introspection);
        assert!(provider.discovery().await.is_ok(), "warm discovery first");
        let out = provider.verify(&bearer("opaque-token")).await;
        refusing_endpoint.abort();
        let _ = refusing_endpoint.await;
        assert!(matches!(
            out,
            AuthOutcome::Denied {
                reason: DenyReason::Misconfigured
            }
        ));
    }

    #[tokio::test]
    async fn introspection_without_client_secret_fails_closed() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Introspection);
        config.client_secret = None;
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let out = provider.verify(&bearer("opaque-token")).await;
        assert!(matches!(
            out,
            AuthOutcome::Denied {
                reason: DenyReason::Misconfigured
            }
        ));
    }

    #[tokio::test]
    async fn registry_selection_is_authoritative_for_oidc_denials() {
        // The registry never retries a credential the selected oidc
        // provider denied — even with another bearer provider registered.
        struct TrustAnyBearer;
        #[async_trait]
        impl AuthProvider for TrustAnyBearer {
            fn name(&self) -> &str {
                "native"
            }
            fn method(&self) -> AuthMethod {
                AuthMethod::Native
            }
            fn accepts(&self, credential: &Credential) -> bool {
                matches!(credential, Credential::Bearer(_))
            }
            async fn verify(&self, _credential: &Credential) -> AuthOutcome {
                AuthOutcome::Verified(AuthenticatedIdentity::shared_operator(AuthMethod::Native))
            }
        }

        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.require_mfa = true;
        let mut registry = ProviderRegistry::new();
        registry
            .register(Arc::new(OidcAuthProvider::new("corp", config).unwrap()))
            .unwrap();
        registry.register(Arc::new(TrustAnyBearer)).unwrap();

        let no_mfa = idp.mint(idp.good_claims());
        let out = registry.resolve_named("oidc.corp", &bearer(no_mfa)).await;
        assert!(
            matches!(
                out,
                AuthOutcome::Denied {
                    reason: DenyReason::MfaRequired
                }
            ),
            "the native provider must never see a credential oidc.corp denied"
        );
    }

    #[tokio::test]
    async fn verified_identity_resolves_through_the_shared_resolver() {
        // End to end across the contract: provider verifies the token into
        // an identity, the shared resolver maps its claims to grants.
        use crate::security::principal_resolver::{OidcMapping, PrincipalResolver, ResolverPolicy};
        use zeroclaw_api::grants::ResolvedGrants;

        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let out = provider.verify(&bearer(idp.mint(idp.good_claims()))).await;
        let identity = out.identity().expect("verified").clone();

        let mut grants = ResolvedGrants::none();
        grants
            .resources
            .insert(Resource::Sessions, [Verb::Read].into());
        let policy = ResolverPolicy {
            profiles: HashMap::from([("operator".to_string(), grants)]),
            oidc: HashMap::from([(
                "test".to_string(),
                OidcMapping {
                    issuer: idp.issuer.clone(),
                    claim_path: "realm_access.roles".into(),
                    profile_map: HashMap::from([("ops".to_string(), "operator".to_string())]),
                    service_profile_map: HashMap::from([(
                        "reporting-batch".to_string(),
                        "operator".to_string(),
                    )]),
                },
            )]),
            roster: HashMap::new(),
            roster_conflict: false,
        };
        let resolver = PrincipalResolver::new(policy.clone());
        let resolved = resolver.resolve(&identity).expect("resolves");
        assert_eq!(resolved.principal.actor, ActorKind::Human);
        assert!(resolved.grants.permits(Resource::Sessions, Verb::Read));
        assert!(!resolved.grants.admin);
        assert!(
            resolved.principal.id.as_str().starts_with("oidc:"),
            "issuer-keyed canonical principal"
        );

        let mut config = idp.config(OidcValidation::Jwks);
        config.service_clients = vec!["reporting-batch".into()];
        let provider = OidcAuthProvider::new("test", config).unwrap();
        let mut claims = idp.good_claims();
        claims["client_id"] = serde_json::json!("reporting-batch");
        claims["sub"] = serde_json::json!("provider-specific-service-subject");
        let service_identity = provider
            .verify(&bearer(idp.mint(claims)))
            .await
            .identity()
            .expect("configured service verifies")
            .clone();
        let service = resolver
            .resolve(&service_identity)
            .expect("configured service resolves through service map");
        assert_eq!(service.principal.actor, ActorKind::Service);
        assert!(service.grants.permits(Resource::Sessions, Verb::Read));

        let mut human_only_policy = policy;
        human_only_policy
            .oidc
            .get_mut("test")
            .expect("test mapping")
            .service_profile_map
            .clear();
        assert!(matches!(
            PrincipalResolver::new(human_only_policy).resolve(&service_identity),
            Err(DenyReason::NotEntitled)
        ));
    }
    #[tokio::test]
    async fn signed_keycloak_azp_identifies_the_declared_client_without_client_id() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Jwks);
        let mut claims = idp.good_claims();
        claims.as_object_mut().unwrap().remove("client_id");
        claims["azp"] = serde_json::json!("zerocode-cli");
        assert!(
            provider
                .verify(&bearer(idp.mint(claims.clone())))
                .await
                .is_allowed()
        );
        for client in ["undeclared-client", ""] {
            claims["azp"] = serde_json::json!(client);
            assert!(
                !provider
                    .verify(&bearer(idp.mint(claims.clone())))
                    .await
                    .is_allowed()
            );
        }
        claims["azp"] = serde_json::json!("zerocode-cli");
        claims["client_id"] = serde_json::json!("another-client");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims.clone())))
                .await
                .is_allowed()
        );
        claims["client_id"] = serde_json::json!("");
        assert!(
            !provider
                .verify(&bearer(idp.mint(claims)))
                .await
                .is_allowed()
        );
    }
    #[tokio::test]
    async fn azp_does_not_replace_the_introspection_client_id_contract() {
        let idp = start_idp().await;
        let provider = idp.provider(OidcValidation::Introspection);
        let mut raw = idp.good_claims();
        raw.as_object_mut().unwrap().remove("client_id");
        raw["azp"] = serde_json::json!("zerocode-cli");
        let claims: Claims = serde_json::from_value(raw.clone()).unwrap();
        assert!(
            !provider
                .claims_to_identity(
                    &claims,
                    raw.as_object().unwrap().clone(),
                    VerifiedVia::Introspection
                )
                .is_allowed()
        );
    }
    /// Exercise the verifier and the real resolver together, with a privileged
    /// service mapping that would make accidental service classification useful.
    async fn assert_azp_only_cannot_receive_service_grants(
        idp: &TestIdp,
        config: OidcConfig,
        mut claims: serde_json::Value,
    ) {
        use crate::security::principal_resolver::PrincipalResolver;
        use zeroclaw_api::grants::ResolvedGrants;

        let mut policy = resolver_policy(idp, "reporting-batch");
        let mut service_grants = ResolvedGrants::none();
        service_grants
            .resources
            .insert(Resource::Config, [Verb::Read].into());
        policy
            .profiles
            .insert("service-reader".into(), service_grants);
        policy
            .oidc
            .get_mut("test")
            .unwrap()
            .service_profile_map
            .insert("reporting-batch".into(), "service-reader".into());
        let resolver = PrincipalResolver::new(policy);
        let provider = OidcAuthProvider::new("test", config).unwrap();

        // A genuine client_id service token still receives its service grants.
        claims["client_id"] = serde_json::json!("reporting-batch");
        claims["azp"] = serde_json::json!("reporting-batch");
        let control = provider.verify(&bearer(idp.mint(claims.clone()))).await;
        let service = resolver
            .resolve(control.identity().expect("client_id service verifies"))
            .expect("client_id service resolves");
        assert_eq!(service.principal.actor, ActorKind::Service);
        assert!(service.grants.permits(Resource::Config, Verb::Read));

        // Same signed token/role/subject, only missing client_id: azp must not
        // reach the service profile regardless of how the actor was classified.
        claims.as_object_mut().unwrap().remove("client_id");
        let outcome = provider.verify(&bearer(idp.mint(claims))).await;
        let resolved = outcome
            .identity()
            .ok_or(DenyReason::BadCredential)
            .and_then(|identity| resolver.resolve(identity));
        assert!(
            matches!(resolved, Err(DenyReason::BadCredential)),
            "azp-only token must never acquire service grants: {resolved:?}"
        );
        assert!(matches!(
            outcome,
            AuthOutcome::Denied {
                reason: DenyReason::BadCredential
            }
        ));
    }

    #[tokio::test]
    async fn azp_only_service_client_cannot_resolve_to_service_grants() {
        let idp = start_idp().await;
        let mut config = idp.config(OidcValidation::Jwks);
        config.service_clients = vec!["reporting-batch".into()];
        assert_azp_only_cannot_receive_service_grants(&idp, config, idp.good_claims()).await;
    }

    #[tokio::test]
    async fn azp_only_actor_claim_service_cannot_resolve_to_service_grants() {
        let idp = start_idp().await;
        for marks in [OidcActorKind::Service, OidcActorKind::Human] {
            let mut config = idp.config(OidcValidation::Jwks);
            config.actor_claim = "actor_marker".into();
            config.actor_claim_marks = marks;
            let mut claims = idp.good_claims();
            // Service classification can come from presence OR absence.
            if matches!(marks, OidcActorKind::Service) {
                claims["actor_marker"] = serde_json::json!("service");
            }
            assert_azp_only_cannot_receive_service_grants(&idp, config, claims).await;
        }
    }

    #[tokio::test]
    async fn azp_only_human_still_resolves_through_the_human_profile_map() {
        use crate::security::principal_resolver::PrincipalResolver;
        let idp = start_idp().await;
        for actor_claim in [false, true] {
            let mut config = idp.config(OidcValidation::Jwks);
            if actor_claim {
                config.interactive_clients.clear();
                config.actor_claim = "actor_marker".into();
                config.actor_claim_marks = OidcActorKind::Service;
            }
            let provider = OidcAuthProvider::new("test", config).unwrap();
            let mut claims = idp.good_claims();
            claims.as_object_mut().unwrap().remove("client_id");
            claims["azp"] = serde_json::json!("zerocode-cli");
            let outcome = provider.verify(&bearer(idp.mint(claims))).await;
            let resolved = PrincipalResolver::new(resolver_policy(&idp, "reporting-batch"))
                .resolve(outcome.identity().expect("azp-only human verifies"))
                .expect("human resolves");
            assert_eq!(resolved.principal.actor, ActorKind::Human);
            assert!(resolved.grants.permits(Resource::Sessions, Verb::Read));
            assert!(!resolved.grants.permits(Resource::Config, Verb::Read));
        }
    }
}

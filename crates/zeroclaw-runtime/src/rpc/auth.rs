//! RPC inbound authentication: the daemon-side bundle of the provider
//! registry, the shared principal resolver, and the live local-identity
//! bindings, consumed by the `initialize` handshake and the per-method
//! authorization gate.
//!
//! Credential routing (RFC 7141 Rev 8) is explicit:
//! - an `auth_token` in the handshake selects the provider named by
//!   `auth_provider`, defaulting to `native` (the pairing token) when
//!   unnamed — a fixed selection, never a scan across providers, and the
//!   selected provider's denial is final;
//! - with no token, a kernel-supplied peer credential routes to the one
//!   peercred provider;
//! - with neither, only a LOCAL connection with no `[users]` roster
//!   configured keeps the legacy trusted path (the socket mode / pipe ACL
//!   is the credential). Once a roster exists, or on any remote
//!   connection, no credential means denial — never shared-operator
//!   fallback.
//!
//! The compiled policy is generation-stamped: `refresh_from_config` swaps
//! the resolver policy and the uid roster together, so profile, mapping,
//! and roster edits reach established connections at their next privileged
//! operation.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use parking_lot::{Mutex, RwLock};

use zeroclaw_api::grants::{ResolvedGrants, Resource, Verb};
use zeroclaw_api::jsonrpc::error_codes::{
    AUTH_REQUIRED, FORBIDDEN, INVALID_PARAMS, SESSION_NOT_OWNED,
};
use zeroclaw_api::principal::{
    AuthMethod, AuthOutcome, AuthenticatedIdentity, DenyReason, Principal,
};
use zeroclaw_config::pairing::{PairedTokenSubject, PairingGuard};
use zeroclaw_config::schema::Config;

use super::transport::TransportKind;
use crate::security::auth_provider::native::identity_for_subject;
use crate::security::auth_provider::{
    Credential, NativeAuthProvider, OidcAuthProvider, PasswordAuthProvider, PeercredAuthProvider,
    ProviderRegistry, UidRoster,
};
use crate::security::principal_resolver::{PrincipalResolver, ResolvedPrincipal, ResolverPolicy};

/// The authenticated state one connection holds after `initialize`.
/// Grants are a stamped resolution, not a snapshot: the gate re-resolves
/// from `identity` whenever the authorization generation moves.
#[derive(Clone, Debug)]
pub struct ConnectionAuth {
    /// The provider-verified identity (retained so grants can be
    /// re-resolved after a policy change; claims are non-secret).
    pub identity: AuthenticatedIdentity,
    /// The canonical resolved principal.
    pub principal: Principal,
    /// Effective grants at `generation`.
    pub grants: ResolvedGrants,
    /// The authorization-policy generation `grants` was resolved at.
    pub generation: u64,
    /// SHA-256 of the native pairing bearer, when this connection
    /// authenticated with one — non-secret evidence for live revocation
    /// checks against the pairing authority. Never the bearer itself.
    pub native_token_hash: Option<String>,
    /// Non-secret evidence that can be rechecked after a policy generation
    /// changes. Bearers themselves never outlive initialize.
    pub local_evidence: LocalCredentialEvidence,
}

/// Only non-secret, local authentication evidence retained on a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalCredentialEvidence {
    /// Live pairing membership is rechecked by the retained SHA-256 hash.
    NativeTokenHash,
    /// The kernel-supplied uid is reclassified against the accepted roster.
    Peercred { uid: u32 },
    /// Legacy local shared-operator mode remains valid only while no roster
    /// exists in the accepted policy.
    LocalCompatibility,
    /// An OIDC verifier policy change invalidates the connection: the bearer
    /// is deliberately not retained, so the client must initialize again.
    Oidc,
}

/// Why an RPC request was refused, as a stable identifier.
///
/// The identifier is what a denial's audit record carries as `reason`, so an
/// operator can group and alert on refusals without depending on the wording
/// of the message or on the daemon's locale. Each identifier is spelled out in
/// [`Self::as_str`] rather than derived from the variant name, so renaming a
/// variant cannot change one. The JSON-RPC code and the message follow from
/// the reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(strum_macros::EnumIter))]
#[non_exhaustive]
pub enum RpcDenialReason {
    /// No credential was presented.
    NoCredential,
    /// The credential failed verification, or no longer verifies under the
    /// accepted policy.
    BadCredential,
    /// The credential expired.
    TokenExpired,
    /// The provider's assurance requirement (MFA or ACR) was not met.
    MfaRequired,
    /// The handshake named a provider that is not configured.
    UnknownProvider,
    /// The principal maps to no permission profile, so it would hold no
    /// grants at all.
    NotEntitled,
    /// The principal is not entitled to the requested agent alias.
    AliasNotEntitled,
    /// The provider or the accepted policy is inconsistent for this identity
    /// (for example an OIDC mapping, or a profile it names, is missing), so
    /// the daemon fails closed.
    Misconfigured,
    /// The connection has not completed `initialize`.
    NotInitialized,
    /// The credential's revalidation deadline passed.
    RevalidationDue,
    /// The native pairing token behind the connection was revoked.
    PairingRevoked,
    /// A new authorization policy was published while the request was being
    /// checked.
    PolicyGenerationMoved,
    /// A local user roster is configured and the connection presented no
    /// credential.
    LocalRosterRequired,
    /// A remote connection presented no credential.
    RemoteTokenRequired,
    /// An in-process connection presented no credential. The duplex has no
    /// socket mode, pipe ACL or peer uid to vouch for it, so a token is the
    /// only way in.
    InprocTokenRequired,
    /// The principal lacks the resource and verb grant the method requires.
    GrantMissing,
    /// The principal may not write the requested config path.
    ConfigPathNotGranted,
    /// The principal may not use the requested agent.
    AgentNotEntitled,
    /// The principal may not use the agent that owns the requested cron job.
    CronJobAgentNotEntitled,
    /// The requested session workspace is not a directory the agent may both
    /// read and write.
    SessionWorkspaceNotAuthorized,
    /// The principal may not list the requested directory.
    FsListingNotGranted,
    /// The principal may not attach the requested local file.
    AttachmentSourceNotGranted,
    /// The session holds a local operator environment this connection may
    /// not use.
    SessionEnvironmentRetained,
    /// The session's environment differs from the one this connection would
    /// give it.
    SessionEnvironmentMismatch,
    /// A scoped principal requested a daemon-wide log or event stream, the
    /// event history, or persisted log records.
    GlobalStreamScoped,
    /// A principal that is not an administrator asked to start, resume, or
    /// decide a procedure. Headless steps do not carry the caller's
    /// restrictions, so only administrators may run them, whatever their
    /// tool and agent selectors.
    SopPrincipalCeilingRequired,
    /// The procedure to replace or delete cannot be loaded to check which
    /// agents it runs as.
    SopDefinitionUnreadable,
    /// The request names a session the principal does not own.
    SessionNotOwned,
    /// A remote caller asked to act on a session that holds local
    /// capabilities, such as a channel other than RPC.
    SessionLocalCapabilities,
    /// A principal that is not an administrator asked to trigger an agent
    /// cron job, which rebuilds its tools without the caller's restrictions.
    CronAgentPrincipalRequired,
    /// A remote caller's steering message reached the running turn after the
    /// session's transport ownership had moved to another connection.
    SessionTransportOwnershipChanged,
}

impl RpcDenialReason {
    /// The identifier a denial's audit record carries as `reason`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoCredential => "no_credential",
            Self::BadCredential => "bad_credential",
            Self::TokenExpired => "token_expired",
            Self::MfaRequired => "mfa_required",
            Self::UnknownProvider => "unknown_provider",
            Self::NotEntitled => "not_entitled",
            Self::AliasNotEntitled => "alias_not_entitled",
            Self::Misconfigured => "misconfigured",
            Self::NotInitialized => "not_initialized",
            Self::RevalidationDue => "revalidation_due",
            Self::PairingRevoked => "pairing_revoked",
            Self::PolicyGenerationMoved => "policy_generation_moved",
            Self::LocalRosterRequired => "local_roster_required",
            Self::RemoteTokenRequired => "remote_token_required",
            Self::InprocTokenRequired => "inproc_token_required",
            Self::GrantMissing => "grant_missing",
            Self::ConfigPathNotGranted => "config_path_not_granted",
            Self::AgentNotEntitled => "agent_not_entitled",
            Self::CronJobAgentNotEntitled => "cron_job_agent_not_entitled",
            Self::SessionWorkspaceNotAuthorized => "session_workspace_not_authorized",
            Self::FsListingNotGranted => "fs_listing_not_granted",
            Self::AttachmentSourceNotGranted => "attachment_source_not_granted",
            Self::SessionEnvironmentRetained => "session_environment_retained",
            Self::SessionEnvironmentMismatch => "session_environment_mismatch",
            Self::GlobalStreamScoped => "global_stream_scoped",
            Self::SopPrincipalCeilingRequired => "sop_principal_ceiling_required",
            Self::SopDefinitionUnreadable => "sop_definition_unreadable",
            Self::SessionNotOwned => "session_not_owned",
            Self::SessionLocalCapabilities => "session_local_capabilities",
            Self::CronAgentPrincipalRequired => "cron_agent_principal_required",
            Self::SessionTransportOwnershipChanged => "session_transport_ownership_changed",
        }
    }

    /// The JSON-RPC error code a client refused for this reason receives.
    fn code(self) -> i32 {
        match self {
            Self::NoCredential
            | Self::BadCredential
            | Self::TokenExpired
            | Self::MfaRequired
            | Self::UnknownProvider
            | Self::NotInitialized
            | Self::RevalidationDue
            | Self::PairingRevoked
            | Self::PolicyGenerationMoved
            | Self::LocalRosterRequired
            | Self::RemoteTokenRequired
            | Self::InprocTokenRequired => AUTH_REQUIRED,
            Self::NotEntitled
            | Self::AliasNotEntitled
            | Self::Misconfigured
            | Self::GrantMissing
            | Self::ConfigPathNotGranted
            | Self::AgentNotEntitled
            | Self::SessionWorkspaceNotAuthorized
            | Self::FsListingNotGranted
            | Self::AttachmentSourceNotGranted
            | Self::SessionEnvironmentRetained
            | Self::SessionEnvironmentMismatch
            | Self::GlobalStreamScoped
            | Self::SopPrincipalCeilingRequired
            | Self::SopDefinitionUnreadable
            | Self::SessionNotOwned
            | Self::CronAgentPrincipalRequired
            | Self::SessionTransportOwnershipChanged => FORBIDDEN,
            // The client is told the job was not found, the answer a missing
            // job gets, so the refusal does not confirm that the job exists.
            Self::CronJobAgentNotEntitled => INVALID_PARAMS,
            // The code a remote caller's session/new or resume gets for the
            // same refusal.
            Self::SessionLocalCapabilities => SESSION_NOT_OWNED,
        }
    }

    /// The Fluent key of the denial's message.
    fn message_key(self) -> &'static str {
        match self {
            Self::NoCredential => "rpc-auth-required-token",
            Self::BadCredential => "rpc-auth-credential-rejected",
            Self::TokenExpired => "rpc-auth-credential-expired",
            Self::MfaRequired => "rpc-auth-assurance-required",
            Self::UnknownProvider => "rpc-auth-unknown-provider",
            Self::NotEntitled => "rpc-auth-not-entitled",
            Self::AliasNotEntitled => "rpc-auth-alias-not-entitled",
            Self::Misconfigured => "rpc-auth-misconfigured",
            Self::NotInitialized => "rpc-auth-first-call-initialize",
            // A policy published mid-request asks the client to do what a
            // passed revalidation deadline does: initialize again.
            Self::RevalidationDue | Self::PolicyGenerationMoved => "rpc-auth-revalidation-due",
            Self::PairingRevoked => "rpc-auth-pairing-revoked",
            Self::LocalRosterRequired => "rpc-auth-local-roster-required",
            Self::RemoteTokenRequired => "rpc-auth-remote-token-required",
            Self::InprocTokenRequired => "rpc-auth-inproc-token-required",
            Self::GrantMissing => "rpc-auth-grant-missing",
            Self::ConfigPathNotGranted => "rpc-auth-config-path-not-granted",
            Self::AgentNotEntitled => "rpc-auth-agent-not-entitled",
            Self::CronJobAgentNotEntitled => "rpc-auth-cron-job-agent-not-entitled",
            Self::SessionWorkspaceNotAuthorized => "rpc-auth-session-workspace-not-authorized",
            Self::FsListingNotGranted => "rpc-auth-fs-listing-not-granted",
            Self::AttachmentSourceNotGranted => "rpc-auth-attachment-source-not-granted",
            Self::SessionEnvironmentRetained => "rpc-auth-session-environment-retained",
            Self::SessionEnvironmentMismatch => "rpc-auth-session-environment-mismatch",
            Self::GlobalStreamScoped => "rpc-auth-global-stream-scoped",
            // Both keys belong to the refusals that introduced them and are
            // shared with no other message.
            Self::SopPrincipalCeilingRequired => "sop-rpc-principal-ceiling-required",
            Self::SopDefinitionUnreadable => "rpc-auth-sop-definition-unreadable",
            Self::SessionNotOwned => "rpc-auth-session-not-owned",
            Self::SessionLocalCapabilities => "rpc-auth-session-local-capabilities",
            Self::CronAgentPrincipalRequired => "rpc-cron-agent-principal-required",
            Self::SessionTransportOwnershipChanged => {
                "rpc-auth-session-transport-ownership-changed"
            }
        }
    }
}

impl From<DenyReason> for RpcDenialReason {
    fn from(reason: DenyReason) -> Self {
        match reason {
            DenyReason::NoCredential => Self::NoCredential,
            DenyReason::BadCredential => Self::BadCredential,
            DenyReason::TokenExpired => Self::TokenExpired,
            DenyReason::MfaRequired => Self::MfaRequired,
            DenyReason::UnknownProvider => Self::UnknownProvider,
            DenyReason::NotEntitled => Self::NotEntitled,
            DenyReason::AliasNotEntitled => Self::AliasNotEntitled,
            DenyReason::Misconfigured => Self::Misconfigured,
            // DenyReason is non_exhaustive; anything unknown fails closed.
            _ => Self::BadCredential,
        }
    }
}

/// A handshake or authorization denial, pre-mapped to its JSON-RPC error.
///
/// The constructors below are the only way to build one. Each sets the
/// [`RpcDenialReason`], the code that follows from it, and the message in the
/// daemon's locale, so every denial carries a reason that does not depend on
/// its wording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthDenied {
    pub code: i32,
    pub message: String,
    reason: RpcDenialReason,
}

/// A request value as a denial message names it: quoted and escaped the way
/// a Rust debug string is, so a control character in an agent alias or a path
/// cannot break the message or the audit record that carries it.
fn quoted(value: &str) -> String {
    format!("{value:?}")
}

impl AuthDenied {
    fn new(reason: RpcDenialReason, message: String) -> Self {
        Self {
            code: reason.code(),
            message,
            reason,
        }
    }

    fn with_message(reason: RpcDenialReason) -> Self {
        Self::new(
            reason,
            crate::i18n::get_required_cli_string(reason.message_key()),
        )
    }

    fn with_values(reason: RpcDenialReason, values: &[(&str, &str)]) -> Self {
        Self::new(
            reason,
            crate::i18n::get_required_cli_string_with_args(reason.message_key(), values),
        )
    }

    /// Why the request was refused.
    pub fn reason(&self) -> RpcDenialReason {
        self.reason
    }

    /// The attributes of this denial's audit record: the method refused, the
    /// stable reason apart from the message, the code, and the principal and
    /// provider the connection was bound to, if any.
    ///
    /// The text goes in `denial_message`, not `message`: log exporters copy
    /// attributes out flat, and log backends reserve `message` for the
    /// record's own message.
    pub(crate) fn audit_attrs(
        &self,
        method: &str,
        auth: Option<&ConnectionAuth>,
    ) -> serde_json::Value {
        serde_json::json!({
            "method": method,
            "reason": self.reason.as_str(),
            "denial_message": self.message,
            "code": self.code,
            "principal_id": auth.map(|auth| auth.principal.id.as_str()),
            "auth_provider": auth.map(|auth| auth.principal.auth_provider_label()),
        })
    }

    pub(crate) fn from_deny_reason(reason: DenyReason) -> Self {
        Self::with_message(reason.into())
    }

    pub(crate) fn not_initialized() -> Self {
        Self::with_message(RpcDenialReason::NotInitialized)
    }

    pub(crate) fn token_expired() -> Self {
        Self::with_message(RpcDenialReason::TokenExpired)
    }

    pub(crate) fn revalidation_due() -> Self {
        Self::with_message(RpcDenialReason::RevalidationDue)
    }

    pub(crate) fn pairing_revoked() -> Self {
        Self::with_message(RpcDenialReason::PairingRevoked)
    }

    pub(crate) fn policy_generation_moved() -> Self {
        Self::with_message(RpcDenialReason::PolicyGenerationMoved)
    }

    pub(crate) fn local_roster_required() -> Self {
        Self::with_message(RpcDenialReason::LocalRosterRequired)
    }

    pub(crate) fn remote_token_required() -> Self {
        Self::with_message(RpcDenialReason::RemoteTokenRequired)
    }

    pub(crate) fn inproc_token_required() -> Self {
        Self::with_message(RpcDenialReason::InprocTokenRequired)
    }

    pub(crate) fn grant_missing(resource: Resource, verb: Verb, method: &str) -> Self {
        Self::with_values(
            RpcDenialReason::GrantMissing,
            &[
                ("resource", resource.to_string().as_str()),
                ("verb", verb.to_string().as_str()),
                ("method", method),
            ],
        )
    }

    pub(crate) fn config_path_not_granted(path: &str) -> Self {
        Self::with_values(
            RpcDenialReason::ConfigPathNotGranted,
            &[("path", quoted(path).as_str())],
        )
    }

    pub(crate) fn agent_not_entitled(agent: &str) -> Self {
        Self::with_values(
            RpcDenialReason::AgentNotEntitled,
            &[("agent", quoted(agent).as_str())],
        )
    }

    pub(crate) fn cron_job_agent_not_entitled(agent: &str, job: &str) -> Self {
        Self::with_values(
            RpcDenialReason::CronJobAgentNotEntitled,
            &[
                ("agent", quoted(agent).as_str()),
                ("job", quoted(job).as_str()),
            ],
        )
    }

    pub(crate) fn session_workspace_not_authorized(workspace: &str, agent: &str) -> Self {
        Self::with_values(
            RpcDenialReason::SessionWorkspaceNotAuthorized,
            &[
                ("workspace", quoted(workspace).as_str()),
                ("agent", quoted(agent).as_str()),
            ],
        )
    }

    pub(crate) fn fs_listing_not_granted(path: &str) -> Self {
        Self::with_values(
            RpcDenialReason::FsListingNotGranted,
            &[("path", quoted(path).as_str())],
        )
    }

    pub(crate) fn attachment_source_not_granted(path: &str, agent: &str) -> Self {
        Self::with_values(
            RpcDenialReason::AttachmentSourceNotGranted,
            &[
                ("path", quoted(path).as_str()),
                ("agent", quoted(agent).as_str()),
            ],
        )
    }

    pub(crate) fn session_environment_retained() -> Self {
        Self::with_message(RpcDenialReason::SessionEnvironmentRetained)
    }

    pub(crate) fn session_environment_mismatch() -> Self {
        Self::with_message(RpcDenialReason::SessionEnvironmentMismatch)
    }

    pub(crate) fn global_stream_scoped() -> Self {
        Self::with_message(RpcDenialReason::GlobalStreamScoped)
    }

    pub(crate) fn sop_principal_ceiling_required() -> Self {
        Self::with_message(RpcDenialReason::SopPrincipalCeilingRequired)
    }

    pub(crate) fn cron_agent_principal_required() -> Self {
        Self::with_message(RpcDenialReason::CronAgentPrincipalRequired)
    }

    pub(crate) fn session_transport_ownership_changed() -> Self {
        Self::with_message(RpcDenialReason::SessionTransportOwnershipChanged)
    }

    pub(crate) fn sop_definition_unreadable(name: &str) -> Self {
        Self::with_values(
            RpcDenialReason::SopDefinitionUnreadable,
            &[("name", quoted(name).as_str())],
        )
    }

    pub(crate) fn session_not_owned() -> Self {
        Self::with_message(RpcDenialReason::SessionNotOwned)
    }

    pub(crate) fn session_local_capabilities() -> Self {
        Self::with_message(RpcDenialReason::SessionLocalCapabilities)
    }
}

/// The daemon's inbound-auth layer: providers, resolver, and live local
/// bindings. One instance per daemon generation, shared by every
/// connection.
///
/// Published as one unit by [`RpcInboundAuth::refresh_from_config`] and
/// [`RpcInboundAuth::publish_accepted`]; its fields stay private so a
/// consumer can only observe the snapshot through the accessors that keep
/// registry, resolver, roster and flags consistent.
pub struct AcceptedAuthState {
    registry: ProviderRegistry,
    /// Each OIDC provider's issuer and client, by provider name, compiled
    /// with `registry` so a bound credential is checked against the same
    /// state that would send it.
    oidc_bindings: std::collections::HashMap<String, OidcBinding>,
    resolver: PrincipalResolver,
    uid_roster: Arc<UidRoster>,
    local_roster_configured: bool,
    trust_daemon_uid: Arc<AtomicBool>,
    daemon_uid: u32,
    deny_all: bool,
    /// The configuration this state was compiled from (see [`auth_inputs`]),
    /// or `None` for the deny-all state, which was compiled from nothing.
    auth_inputs: Option<serde_json::Value>,
}

/// The issuer and client an OIDC provider verifies tokens against. A token
/// issued under one of them is bound to it: see
/// [`RpcInboundAuth::authenticate_bound`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OidcBinding {
    pub issuer: String,
    pub client_id: String,
}

impl OidcBinding {
    #[must_use]
    pub fn of(entry: &zeroclaw_config::schema::OidcConfig) -> Self {
        Self {
            issuer: entry.issuer.clone(),
            client_id: entry.effective_client_id().to_string(),
        }
    }
}

/// The parts of a configuration an accepted authorization state is compiled
/// from: the OIDC, roster, and permission-profile sections, the daemon-uid
/// trust posture, and the password provider's settings. The pairing
/// authority is shared live state, not config.
///
/// Public so a surface that edits configuration outside the daemon can tell
/// whether its edit changes the policy a running daemon enforces, by the same
/// comparison [`RpcInboundAuth::publish_accepted`] makes.
pub fn auth_inputs(config: &Config) -> anyhow::Result<serde_json::Value> {
    Ok(serde_json::Value::Array(vec![
        serde_json::to_value(&config.oidc)?,
        serde_json::to_value(&config.users)?,
        serde_json::to_value(&config.permission_profiles)?,
        serde_json::Value::Bool(config.security.trust_daemon_uid),
        serde_json::to_value(&config.security.password_auth)?,
    ]))
}

impl AcceptedAuthState {
    fn from_config(
        config: &Config,
        pairing: Arc<PairingGuard>,
        generation: u64,
    ) -> anyhow::Result<Self> {
        let uid_roster = Arc::new(UidRoster::from_config(config));
        let trust_daemon_uid = Arc::new(AtomicBool::new(config.security.trust_daemon_uid));
        let daemon_uid = PeercredAuthProvider::current_process_uid();
        let mut registry = ProviderRegistry::new();
        registry.register(Arc::new(NativeAuthProvider::new(Arc::clone(&pairing))))?;
        registry.register(Arc::new(PeercredAuthProvider::new(
            daemon_uid,
            Arc::clone(&trust_daemon_uid),
            Arc::clone(&uid_roster),
        )))?;
        // With pairing off the gateway serves requests that carry no
        // credential, so a password would guard nothing; config validation
        // reports the combination, and the provider stays unregistered
        // whichever write path let it through. The guard's flag is fixed for
        // this daemon generation, so it is not an authorization input.
        if config.security.password_auth.enabled && pairing.require_pairing() {
            registry.register(Arc::new(PasswordAuthProvider::from_config(config)))?;
        }
        let mut aliases: Vec<&String> = config.oidc.keys().collect();
        aliases.sort();
        for alias in aliases {
            registry.register(Arc::new(OidcAuthProvider::new(
                alias.clone(),
                config.oidc[alias].clone(),
            )?))?;
        }
        let oidc_bindings = config
            .oidc
            .iter()
            .map(|(alias, entry)| (format!("oidc.{alias}"), OidcBinding::of(entry)))
            .collect();
        Ok(Self {
            registry,
            oidc_bindings,
            resolver: PrincipalResolver::with_generation(
                ResolverPolicy::from_config(config)?,
                generation,
            ),
            uid_roster,
            local_roster_configured: !config.users.is_empty(),
            trust_daemon_uid,
            daemon_uid,
            deny_all: false,
            auth_inputs: Some(auth_inputs(config)?),
        })
    }

    fn deny_all(config: &Config, pairing: Arc<PairingGuard>, generation: u64) -> Self {
        let daemon_uid = PeercredAuthProvider::current_process_uid();
        let uid_roster = Arc::new(UidRoster::from_config(config));
        let trust_daemon_uid = Arc::new(AtomicBool::new(false));
        let mut registry = ProviderRegistry::new();
        // These providers keep the handshake surface stable while resolution
        // below denies every identity until a valid auth policy is accepted.
        registry
            .register(Arc::new(NativeAuthProvider::new(pairing)))
            .expect("unique native provider");
        registry
            .register(Arc::new(PeercredAuthProvider::new(
                daemon_uid,
                Arc::clone(&trust_daemon_uid),
                Arc::clone(&uid_roster),
            )))
            .expect("unique peercred provider");
        Self {
            registry,
            oidc_bindings: std::collections::HashMap::new(),
            resolver: PrincipalResolver::with_generation(ResolverPolicy::default(), generation),
            uid_roster,
            local_roster_configured: true,
            trust_daemon_uid,
            daemon_uid,
            deny_all: true,
            auth_inputs: None,
        }
    }

    fn resolve(&self, identity: &AuthenticatedIdentity) -> Result<ResolvedPrincipal, DenyReason> {
        if self.deny_all {
            return Err(DenyReason::NotEntitled);
        }
        self.resolver.resolve(identity)
    }

    fn revalidates_local_evidence(
        &self,
        identity: &AuthenticatedIdentity,
        evidence: &LocalCredentialEvidence,
        native_token_hash: Option<&str>,
        subject_of: &dyn Fn(&str) -> Option<PairedTokenSubject>,
    ) -> Result<(), DenyReason> {
        let reverified = match evidence {
            // Rebuilt from the token's live subject exactly as the native
            // provider builds it, so a roster-bound connection revalidates
            // as its roster principal and an unbound one as the operator.
            LocalCredentialEvidence::NativeTokenHash => native_token_hash
                .and_then(subject_of)
                .map(identity_for_subject),
            LocalCredentialEvidence::Peercred { uid }
                if *uid == self.daemon_uid && self.trust_daemon_uid.load(Ordering::Relaxed) =>
            {
                Some(AuthenticatedIdentity::shared_operator(AuthMethod::Peercred))
            }
            LocalCredentialEvidence::Peercred { uid } => {
                self.uid_roster.principal_id_for(*uid).map(|principal_id| {
                    AuthenticatedIdentity::new(
                        zeroclaw_api::principal::IdentitySubject::Roster { principal_id },
                        AuthMethod::Peercred,
                    )
                })
            }
            LocalCredentialEvidence::LocalCompatibility if !self.local_roster_configured => Some(
                AuthenticatedIdentity::shared_operator(AuthMethod::SharedOperator),
            ),
            // A changed OIDC verifier must not keep accepting an identity
            // verified under a prior policy; the bearer is not retained.
            LocalCredentialEvidence::Oidc => None,
            _ => None,
        };
        match reverified {
            Some(reverified)
                if reverified.subject == identity.subject
                    && reverified.method == identity.method =>
            {
                Ok(())
            }
            _ => Err(DenyReason::BadCredential),
        }
    }
}

/// Prove that an authorization policy compiles, without a live auth layer in
/// hand.
///
/// [`RpcInboundAuth::validate_refresh_from_config`] is the same test for a
/// caller that owns the live layer. Surfaces that stage a configuration
/// without one (the gateway's Quickstart) use this so they can refuse an
/// invalid policy before their first persistent write rather than after it.
/// Pairing state does not affect whether the policy compiles, so the guard
/// here holds no tokens: loading the real ones would repeat the load-time
/// warning about damaged bindings on every staged configuration.
pub fn validate_accepted_auth_config(config: &Config) -> anyhow::Result<()> {
    let pairing = Arc::new(PairingGuard::new(false, &[], config.gateway.pairing_code));
    let _ = AcceptedAuthState::from_config(config, pairing, 1)?;
    Ok(())
}

/// The daemon's inbound-auth layer. The accepted state is a single snapshot:
/// registry, resolver/generation, uid roster, and local trust posture are
/// rebuilt and published together or not at all.
pub struct RpcInboundAuth {
    state: RwLock<Arc<AcceptedAuthState>>,
    pairing: Arc<PairingGuard>,
    /// The persistence revision the accepted state was built from.
    ///
    /// The generation counts policy installations; this counts accepted
    /// persistences of the configuration those installations came from. A
    /// consumer that has just persisted revision N can wait for the accepted
    /// state to reach N rather than guessing from the generation, and a
    /// publication carrying an older revision is refused, so a slow writer
    /// cannot reinstall superseded policy.
    accepted_revision: AtomicU64,
    /// Test-only pause inside [`Self::authenticate`], where provider
    /// verification awaits. Taken by the first authentication that reaches
    /// it.
    #[cfg(test)]
    authenticate_pause:
        std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// Test-only pause right before the final response-enqueue check in
    /// device refresh. Taken by the first refresh that reaches it.
    #[cfg(test)]
    refresh_release_pause:
        std::sync::Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    /// Device-refresh owner for this daemon generation. Absent until
    /// [`Self::attach_device_refresh`]; standalone gateways never attach one.
    device_refresh: Mutex<Option<DeviceRefreshOwner>>,
}

/// Compare-and-set capability for one managed provider-binding edit.
///
/// The ticket stays private. Callers carry this value from preparation,
/// before the config file is replaced, to finalization or abort.
pub struct DeviceRefreshFence {
    inner: crate::security::cert_ledger::RefreshProviderFence,
}

struct DeviceRefreshOwner {
    data_dir: std::path::PathBuf,
    ledger: Option<Arc<crate::security::cert_ledger::CertLedger>>,
    secrets: Arc<zeroclaw_config::secrets::SecretStore>,
    /// True only when this daemon will serve the audited WSS device plane.
    serve_device_rpc: bool,
    refresher: Option<Arc<crate::security::auth_provider::GrantRefresher>>,
}

impl RpcInboundAuth {
    pub fn from_config(config: &Config, pairing: Arc<PairingGuard>) -> anyhow::Result<Self> {
        let state = match AcceptedAuthState::from_config(config, Arc::clone(&pairing), 1) {
            Ok(state) => state,
            Err(error) => {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({ "error": format!("{error}") })),
                    "Authorization config is invalid; installing a deny-all policy until it is repaired and reloaded"
                );
                AcceptedAuthState::deny_all(config, Arc::clone(&pairing), 1)
            }
        };
        Ok(Self {
            state: RwLock::new(Arc::new(state)),
            pairing,
            accepted_revision: AtomicU64::new(0),
            #[cfg(test)]
            authenticate_pause: std::sync::Mutex::new(None),
            #[cfg(test)]
            refresh_release_pause: std::sync::Mutex::new(None),
            device_refresh: Mutex::new(None),
        })
    }

    /// Reconcile an existing certificate ledger with the accepted provider
    /// bindings and, when this daemon serves audited device RPC, claim the
    /// single refresher for that ledger.
    ///
    /// Does not create a ledger. A missing ledger means there is no grant to
    /// retire. Reconciliation failure stops startup: accepting an unrecorded
    /// binding transition could resurrect a retired grant on a later start.
    /// Cleanup failure after a successful reconciliation is logged and does
    /// not stop startup.
    pub fn attach_device_refresh(
        &self,
        config: &Config,
        serve_device_rpc: bool,
    ) -> anyhow::Result<()> {
        let data_dir = config.data_dir.clone();
        let bindings = refresh_provider_bindings(config);
        // When device RPC is served and at least one provider opts in to
        // `device_refresh`, bootstrap the ledger schema so the very first
        // device enrollment finds a current provider incarnation instead of
        // silently dropping its refresh token until a later restart.
        let ledger = if serve_device_rpc && !bindings.is_empty() {
            Some(Arc::new(
                crate::security::cert_ledger::CertLedger::open_or_create_for_refresh(&data_dir)
                    .map_err(|error| {
                        anyhow::Error::msg(format!(
                            "certificate ledger at {} could not be opened for device-refresh reconciliation: {error:#}. Repair that ledger and restart; do not delete it to skip reconciliation",
                            data_dir.display()
                        ))
                    })?,
            ))
        } else {
            crate::security::cert_ledger::CertLedger::open_existing_for_refresh_reconciliation(
                &data_dir,
            )
            .map_err(|error| {
                anyhow::Error::msg(format!(
                    "certificate ledger at {} could not be opened for device-refresh reconciliation: {error:#}. Repair that ledger and restart; do not delete it to skip reconciliation",
                    data_dir.display()
                ))
            })?
            .map(Arc::new)
        };
        if let Some(ledger) = ledger.as_ref() {
            ledger
                .reconcile_refresh_provider_bindings(&bindings)
                .map_err(|error| {
                    anyhow::Error::msg(format!(
                        "device refresh grants could not be reconciled with the accepted provider policy: {error:#}. Startup stops so a changed binding cannot become redeemable. Repair the certificate ledger and restart"
                    ))
                })?;
            if let Err(error) = ledger.sweep_retired_refresh_grants() {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({ "error": format!("{error:#}") })),
                    "retired device refresh grants could not be deleted; they remain unredeemable"
                );
            }
        }
        // Always seal rotated grants with encryption enabled; whether refresh
        // is allowed at all is checked live against `config.secrets.encrypt`.
        let secrets = Arc::new(zeroclaw_config::secrets::SecretStore::new(
            &config.install_root_dir(),
            true,
        ));
        let refresher = if serve_device_rpc {
            match ledger.as_ref() {
                Some(ledger) => Some(Arc::new(
                    crate::security::auth_provider::GrantRefresher::new(
                        Arc::clone(ledger),
                        Arc::clone(&secrets),
                    )
                    .map_err(|error| {
                        anyhow::Error::msg(format!(
                            "device refresh owner could not be claimed for the certificate ledger: {error}. Another process may already own refresh for this ledger"
                        ))
                    })?,
                )),
                None => None,
            }
        } else {
            None
        };
        *self.device_refresh.lock() = Some(DeviceRefreshOwner {
            data_dir,
            ledger,
            secrets,
            serve_device_rpc,
            refresher,
        });
        Ok(())
    }

    /// Fence provider bindings that the candidate would change, before the
    /// config file is replaced. No attached owner, or no existing ledger,
    /// means there is no grant to retire and the save may proceed.
    ///
    /// A fence-write failure refuses the edit. The caller must not save.
    pub fn prepare_device_refresh_fence(
        &self,
        candidate: &Config,
    ) -> anyhow::Result<Option<DeviceRefreshFence>> {
        let mut slot = self.device_refresh.lock();
        let Some(owner) = slot.as_mut() else {
            return Ok(None);
        };
        let candidate_bindings = refresh_provider_bindings(candidate);
        let ledger = if owner.serve_device_rpc && !candidate_bindings.is_empty() {
            owner.ensure_or_create_ledger()?
        } else {
            let Some(ledger) = owner.ensure_ledger()? else {
                return Ok(None);
            };
            ledger
        };
        let fence = ledger.prepare_refresh_provider_bindings(&candidate_bindings)?;
        if !fence.affects_bindings() {
            return Ok(None);
        }
        Ok(Some(DeviceRefreshFence { inner: fence }))
    }

    /// Rotate or remove the fenced bindings after the candidate became the
    /// accepted policy. Failure leaves those bindings fenced, so refresh stays
    /// unavailable rather than restoring the outgoing incarnation.
    pub fn finalize_device_refresh_fence(
        &self,
        fence: DeviceRefreshFence,
        accepted: &Config,
    ) -> anyhow::Result<()> {
        let mut slot = self.device_refresh.lock();
        let Some(owner) = slot.as_mut() else {
            anyhow::bail!("device refresh fence cannot be finalized without an owner");
        };
        let Some(ledger) = owner.ledger.as_ref() else {
            anyhow::bail!("device refresh fence cannot be finalized without its ledger");
        };
        ledger.finalize_refresh_provider_bindings(
            &fence.inner,
            &refresh_provider_bindings(accepted),
        )?;
        if let Err(error) = ledger.sweep_retired_refresh_grants() {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({ "error": format!("{error:#}") })),
                "retired device refresh grants could not be deleted after the provider fence was finalized"
            );
        }
        Ok(())
    }

    /// Clear a fence after a save that provably did not replace the config.
    /// A row that has since received a newer ticket is left fenced.
    pub fn abort_device_refresh_fence(&self, fence: DeviceRefreshFence) -> anyhow::Result<()> {
        let slot = self.device_refresh.lock();
        let Some(owner) = slot.as_ref() else {
            anyhow::bail!("device refresh fence cannot be aborted without an owner");
        };
        let Some(ledger) = owner.ledger.as_ref() else {
            anyhow::bail!("device refresh fence cannot be aborted without its ledger");
        };
        ledger.abort_refresh_provider_fence(&fence.inner)?;
        Ok(())
    }

    /// The shared refresher, if this authority serves device RPC and a ledger
    /// exists. Claims it once when the ledger appeared after startup.
    pub fn device_refresher(
        &self,
    ) -> anyhow::Result<Option<Arc<crate::security::auth_provider::GrantRefresher>>> {
        let mut slot = self.device_refresh.lock();
        let Some(owner) = slot.as_mut() else {
            return Ok(None);
        };
        if !owner.serve_device_rpc {
            return Ok(None);
        }
        if let Some(refresher) = owner.refresher.as_ref() {
            return Ok(Some(Arc::clone(refresher)));
        }
        let Some(ledger) = owner.ensure_ledger()? else {
            return Ok(None);
        };
        let refresher = Arc::new(
            crate::security::auth_provider::GrantRefresher::new(
                Arc::clone(&ledger),
                Arc::clone(&owner.secrets),
            )
            .map_err(|error| {
                anyhow::Error::msg(format!(
                    "device refresh owner could not be claimed: {error}"
                ))
            })?,
        );
        owner.refresher = Some(Arc::clone(&refresher));
        Ok(Some(refresher))
    }

    /// Ledger and secret store for a device-authenticated RPC call.
    /// `None` when this authority does not serve device refresh.
    pub fn device_refresh_ledger(
        &self,
    ) -> anyhow::Result<
        Option<(
            Arc<crate::security::cert_ledger::CertLedger>,
            Arc<zeroclaw_config::secrets::SecretStore>,
        )>,
    > {
        let mut slot = self.device_refresh.lock();
        let Some(owner) = slot.as_mut() else {
            return Ok(None);
        };
        if !owner.serve_device_rpc {
            return Ok(None);
        }
        let Some(ledger) = owner.ensure_ledger()? else {
            return Ok(None);
        };
        Ok(Some((ledger, Arc::clone(&owner.secrets))))
    }

    /// The accepted issuer and client binding for `provider` (for example
    /// `oidc.corp`), read from the current accepted authorization snapshot.
    pub fn accepted_oidc_binding(&self, provider: &str) -> Option<OidcBinding> {
        let state = self.state();
        if state.deny_all {
            return None;
        }
        state.oidc_bindings.get(provider).cloned()
    }

    /// Verify a refreshed access token against the accepted `oidc.<alias>`
    /// provider and the grant's issuer and subject.
    ///
    /// `Ok(None)` is a definitive refusal. `Err` means verification did not
    /// finish, including a provider transport failure reported as
    /// misconfiguration, and must not delete the grant by itself.
    pub async fn verify_refreshed_device_access(
        &self,
        provider: &str,
        access_token: &str,
        expected: &crate::security::auth_provider::GrantBinding,
    ) -> anyhow::Result<Option<crate::security::auth_provider::RefreshVerification>> {
        use zeroclaw_api::principal::{
            ActorKind, AuthMethod, AuthOutcome, DenyReason, IdentitySubject,
        };

        let state = self.state();
        if state.deny_all {
            return Ok(None);
        }
        let Some(accepted) = state.oidc_bindings.get(provider) else {
            return Ok(None);
        };
        if accepted.issuer != expected.issuer || accepted.client_id != expected.client_id {
            return Ok(None);
        }
        let generation = state.resolver.generation();
        let outcome = state
            .registry
            .resolve_named(
                provider,
                &crate::security::auth_provider::Credential::Bearer(access_token.to_owned()),
            )
            .await;
        let identity = match outcome {
            AuthOutcome::Verified(identity) => identity,
            AuthOutcome::Denied {
                reason: DenyReason::Misconfigured,
            } => {
                anyhow::bail!("refreshed access token could not be verified");
            }
            AuthOutcome::Denied { .. } => return Ok(None),
        };
        if identity.method != AuthMethod::Oidc || identity.subject.actor_kind() != ActorKind::Human
        {
            return Ok(None);
        }
        let IdentitySubject::Oidc { issuer, .. } = &identity.subject else {
            return Ok(None);
        };
        if issuer != &expected.issuer
            || identity.subject.principal_id().as_str() != expected.principal.as_str()
        {
            return Ok(None);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        if identity
            .expires_at
            .is_some_and(|expires_at| expires_at <= now)
            || identity
                .revalidate_by
                .is_some_and(|deadline| deadline <= now)
        {
            return Ok(None);
        }
        if state.resolve(&identity).is_err() {
            return Ok(None);
        }
        let current = self.state();
        if current.resolver.generation() != generation {
            let binding_still_matches = !current.deny_all
                && current.oidc_bindings.get(provider).is_some_and(|binding| {
                    binding.issuer == expected.issuer && binding.client_id == expected.client_id
                });
            if !binding_still_matches || current.resolve(&identity).is_err() {
                return Ok(None);
            }
        }
        Ok(Some(crate::security::auth_provider::RefreshVerification {
            authority_generation: Some(generation),
            expires_at: identity.expires_at,
            revalidate_by: identity.revalidate_by,
        }))
    }

    /// Test-only: park the next device refresh right before its final
    /// response-enqueue check (after the outbound frame permit is reserved).
    #[cfg(test)]
    pub(crate) fn pause_next_refresh_release(
        &self,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.refresh_release_pause.lock().unwrap() =
            Some((Arc::clone(&arrived), Arc::clone(&release)));
        (arrived, release)
    }

    #[cfg(test)]
    pub(crate) async fn wait_refresh_release_pause(&self) {
        let pause = self.refresh_release_pause.lock().unwrap().take();
        if let Some((arrived, release)) = pause {
            arrived.notify_one();
            release.notified().await;
        }
    }

    /// Test-only: park the next authentication where provider verification
    /// awaits. Returns `(arrived, release)`.
    #[cfg(all(test, unix))]
    pub(crate) fn pause_next_authentication(
        &self,
    ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let arrived = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *self.authenticate_pause.lock().unwrap() =
            Some((Arc::clone(&arrived), Arc::clone(&release)));
        (arrived, release)
    }

    /// Test-only: whether a policy publication has claimed the accepted-state
    /// lock and is waiting behind a reader that still holds it, such as an
    /// [`AuthorityLease`]. False once no reader holds it, whether the
    /// publication is then running, finished, or never came.
    #[cfg(test)]
    pub(crate) fn publication_queued_behind_a_lease(&self) -> bool {
        self.state.is_locked_exclusive() && self.state.try_read_recursive().is_some()
    }

    /// Test-only permissive layer: empty auth config, fresh pairing guard.
    /// Local connections resolve through the legacy shared-operator path.
    pub fn for_tests(config: &Config) -> Arc<Self> {
        let pairing = Arc::new(PairingGuard::from_gateway_config(&config.gateway));
        Arc::new(Self::from_config(config, pairing).expect("test auth config is valid"))
    }

    fn state(&self) -> Arc<AcceptedAuthState> {
        Arc::clone(&self.state.read())
    }

    /// Current authorization generation from the accepted snapshot.
    pub fn generation(&self) -> u64 {
        self.state().resolver.generation()
    }

    /// Run `body` while the accepted-policy read lock is held, so a
    /// publication cannot move the generation until `body` returns.
    pub fn with_accepted_generation<T>(&self, body: impl FnOnce(u64) -> T) -> T {
        let state = self.state.read();
        body(state.resolver.generation())
    }

    /// Resolve against one coherent accepted snapshot.
    pub fn resolve(
        &self,
        identity: &AuthenticatedIdentity,
    ) -> Result<ResolvedPrincipal, DenyReason> {
        self.state().resolve(identity)
    }

    /// The live pairing authority, for per-operation revocation checks.
    pub fn pairing(&self) -> &Arc<PairingGuard> {
        &self.pairing
    }

    /// The handshake's advertised provider names.
    pub fn provider_names(&self) -> Vec<String> {
        self.state()
            .registry
            .names()
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// Re-compile policy from the current config: resolver policy, uid
    /// roster, and the roster-configured flag move together, and every
    /// previously stamped generation becomes stale. Returns the new
    /// generation.
    ///
    /// The resolver validates and installs FIRST: if the auth sections are
    /// invalid it returns the error and nothing here changes — the previous
    /// policy, roster, flags, and generation all stay in effect.
    pub fn refresh_from_config(&self, config: &Config) -> anyhow::Result<u64> {
        let mut slot = self.state.write();
        let generation = slot.resolver.generation().saturating_add(1);
        let next = AcceptedAuthState::from_config(config, Arc::clone(&self.pairing), generation)?;
        *slot = Arc::new(next);
        Ok(generation)
    }

    /// The revision of the configuration the accepted state was built from.
    pub fn accepted_revision(&self) -> u64 {
        self.accepted_revision.load(Ordering::Acquire)
    }

    /// Publish an accepted policy built from a configuration that has been
    /// persisted as `revision`.
    ///
    /// Takes the same write lock over the accepted state that
    /// [`Self::refresh_from_config`] takes, so the state and the revision it
    /// carries are installed together. A `revision` that is not newer than
    /// the accepted one is refused as a no-op and the current generation is
    /// returned, which is what keeps a writer that was slow to publish from
    /// reinstalling superseded policy over a newer one.
    ///
    /// A persistence that leaves every authorization input as it was (see
    /// `auth_inputs`) records its revision without moving the generation.
    /// Nothing the accepted state is compiled from changed, and moving the
    /// generation would make every established binding re-resolve over an
    /// unrelated edit, which an OIDC binding cannot survive.
    ///
    /// Returns the generation in force after the call.
    pub fn publish_accepted(&self, config: &Config, revision: u64) -> anyhow::Result<u64> {
        let mut slot = self.state.write();
        if revision <= self.accepted_revision.load(Ordering::Acquire) {
            return Ok(slot.resolver.generation());
        }
        config.validate_auth()?;
        if slot.auth_inputs.as_ref() == Some(&auth_inputs(config)?) {
            self.accepted_revision.store(revision, Ordering::Release);
            return Ok(slot.resolver.generation());
        }
        let generation = slot.resolver.generation().saturating_add(1);
        let next = AcceptedAuthState::from_config(config, Arc::clone(&self.pairing), generation)?;
        *slot = Arc::new(next);
        self.accepted_revision.store(revision, Ordering::Release);
        Ok(generation)
    }

    /// The accepted state, but only once it has caught up to `revision`.
    ///
    /// Fail-closed: a consumer that needs to act on a policy it just
    /// persisted gets a denial rather than the previous state when the
    /// publication has not landed yet.
    pub fn accepted_at_least(&self, revision: u64) -> Result<Arc<AcceptedAuthState>, DenyReason> {
        let state = self.state();
        if self.accepted_revision.load(Ordering::Acquire) >= revision {
            Ok(state)
        } else {
            Err(DenyReason::Misconfigured)
        }
    }

    /// Prove that an auth snapshot can be compiled before a caller persists
    /// a config edit. The caller still uses [`Self::refresh_from_config`] to
    /// publish it after the save boundary.
    pub fn validate_refresh_from_config(&self, config: &Config) -> anyhow::Result<()> {
        let generation = self.generation().saturating_add(1);
        let _ = AcceptedAuthState::from_config(config, Arc::clone(&self.pairing), generation)?;
        Ok(())
    }

    /// Recheck non-secret local evidence and resolve one newly accepted
    /// generation. OIDC changes require initialize because this stage never
    /// retains the bearer that could be reverified.
    pub fn revalidate_and_resolve(
        &self,
        auth: &ConnectionAuth,
    ) -> Result<ResolvedPrincipal, DenyReason> {
        let state = self.state();
        state.revalidates_local_evidence(
            &auth.identity,
            &auth.local_evidence,
            auth.native_token_hash.as_deref(),
            &|hash| self.pairing.subject_for_hash(hash),
        )?;
        state.resolve(&auth.identity)
    }

    /// Resolve an established binding against the accepted policy, rechecking
    /// its local credential evidence only when its stamped generation is no
    /// longer current.
    ///
    /// At an unchanged generation that evidence cannot have been invalidated:
    /// the OIDC verifiers, the uid roster, and the daemon-uid trust posture
    /// change only through a new publication, and the caller checks expiry,
    /// the revalidation deadline, and pairing liveness on every operation.
    /// This is the rule the dispatcher's gate applies, and it is what keeps an
    /// OIDC binding, whose bearer is never retained, usable until a
    /// publication changes the authorization inputs; a config save that
    /// leaves them unchanged does not move the generation. After such a
    /// change, [`Self::revalidate_and_resolve`] applies and an OIDC binding
    /// must initialize again.
    pub fn resolve_current(&self, auth: &ConnectionAuth) -> Result<ResolvedPrincipal, DenyReason> {
        let state = self.state();
        if auth.generation != state.resolver.generation() {
            state.revalidates_local_evidence(
                &auth.identity,
                &auth.local_evidence,
                auth.native_token_hash.as_deref(),
                &|hash| self.pairing.subject_for_hash(hash),
            )?;
        }
        state.resolve(&auth.identity)
    }

    /// Whether the credential behind `auth` is still live: not expired, not
    /// past its revalidation deadline, and, for a native pairing token, still
    /// paired.
    pub fn credential_is_live(&self, auth: &ConnectionAuth) -> Result<(), AuthDenied> {
        credential_unexpired(auth)?;
        if let Some(hash) = auth.native_token_hash.as_deref()
            && !self.pairing.token_hash_is_paired(hash)
        {
            return Err(AuthDenied::pairing_revoked());
        }
        Ok(())
    }

    /// Hold the accepted authorization state and the paired-token set still
    /// until the returned lease is dropped: no policy publication can install
    /// a new state and no pairing can be revoked meanwhile.
    ///
    /// A surface that must not let a revocation land between its final
    /// authority check and the effect that check guards takes the lease,
    /// checks with [`AuthorityLease::current_grants`], performs the effect,
    /// then drops it. A publication or revocation that arrives meanwhile
    /// completes after the effect, so the effect is ordered before it.
    ///
    /// Keep the hold short and synchronous. While a publication or revocation
    /// is queued behind it, new readers of the same lock wait too, so do not
    /// reach this layer's other methods on the holding thread; the lease
    /// answers from what it holds.
    pub fn hold_authority(&self) -> AuthorityLease<'_> {
        // State before pairing: a publication takes the state lock and may
        // consult the pairing set, never the reverse.
        let state = self.state.read();
        let pairings = self.pairing.hold_paired_tokens();
        AuthorityLease { state, pairings }
    }
}

impl DeviceRefreshOwner {
    fn ensure_ledger(
        &mut self,
    ) -> anyhow::Result<Option<Arc<crate::security::cert_ledger::CertLedger>>> {
        if self.ledger.is_none() {
            self.ledger = crate::security::cert_ledger::CertLedger::open_existing_for_refresh(
                &self.data_dir,
            )?
            .map(Arc::new);
        }
        Ok(self.ledger.as_ref().map(Arc::clone))
    }

    fn ensure_or_create_ledger(
        &mut self,
    ) -> anyhow::Result<Arc<crate::security::cert_ledger::CertLedger>> {
        if let Some(ledger) = self.ledger.as_ref() {
            return Ok(Arc::clone(ledger));
        }
        let ledger = Arc::new(
            crate::security::cert_ledger::CertLedger::open_or_create_for_refresh(&self.data_dir)?,
        );
        self.ledger = Some(Arc::clone(&ledger));
        Ok(ledger)
    }
}

fn refresh_provider_bindings(
    config: &Config,
) -> Vec<crate::security::cert_ledger::RefreshProviderBinding> {
    let mut aliases: Vec<&String> = config.oidc.keys().collect();
    aliases.sort();
    aliases
        .into_iter()
        .filter_map(|alias| {
            let entry = &config.oidc[alias];
            if !entry.device_refresh {
                return None;
            }
            let issuer = entry.issuer.trim();
            let client_id = entry.effective_client_id().trim();
            if issuer.is_empty() || client_id.is_empty() {
                return None;
            }
            Some(crate::security::cert_ledger::RefreshProviderBinding {
                alias: alias.clone(),
                issuer: issuer.to_string(),
                client_id: client_id.to_string(),
            })
        })
        .collect()
}

/// The accepted authorization state and the paired-token set, held still by
/// [`RpcInboundAuth::hold_authority`].
pub struct AuthorityLease<'a> {
    state: parking_lot::RwLockReadGuard<'a, Arc<AcceptedAuthState>>,
    pairings: zeroclaw_config::pairing::HeldPairedTokens<'a>,
}

impl AuthorityLease<'_> {
    /// [`RpcInboundAuth::current_grants`] answered from the held state: the
    /// credential is unexpired and still paired, and the grants resolve under
    /// the policy that stays in force until the lease is dropped.
    pub fn current_grants(&self, auth: &ConnectionAuth) -> Result<ResolvedGrants, AuthDenied> {
        credential_unexpired(auth)?;
        if let Some(hash) = auth.native_token_hash.as_deref()
            && !self.pairings.contains_hash(hash)
        {
            return Err(AuthDenied::pairing_revoked());
        }
        if auth.generation != self.state.resolver.generation() {
            self.state
                .revalidates_local_evidence(
                    &auth.identity,
                    &auth.local_evidence,
                    auth.native_token_hash.as_deref(),
                    &|hash| self.pairings.subject_of_hash(hash),
                )
                .map_err(AuthDenied::from_deny_reason)?;
        }
        self.state
            .resolve(&auth.identity)
            .map(|resolved| resolved.grants)
            .map_err(AuthDenied::from_deny_reason)
    }
}

/// Whether `auth`'s credential is inside its lifetime: not expired and not
/// past its revalidation deadline.
fn credential_unexpired(auth: &ConnectionAuth) -> Result<(), AuthDenied> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    if let Some(expires_at) = auth.principal.expires_at
        && expires_at <= now
    {
        return Err(AuthDenied::token_expired());
    }
    if let Some(revalidate_by) = auth.principal.revalidate_by
        && revalidate_by <= now
    {
        return Err(AuthDenied::revalidation_due());
    }
    Ok(())
}

impl RpcInboundAuth {
    /// The grants `auth` holds under the accepted policy in force now, not
    /// the ones stamped on it at admission: a live credential, a fresh
    /// resolution, and a generation that did not move underneath that
    /// resolution.
    ///
    /// A surface that acts on an admitted binding after a wait calls this at
    /// the effect, so a revocation that lands during the wait binds it.
    pub fn current_grants(&self, auth: &ConnectionAuth) -> Result<ResolvedGrants, AuthDenied> {
        self.credential_is_live(auth)?;
        let resolved = self
            .resolve_current(auth)
            .map_err(AuthDenied::from_deny_reason)?;
        if resolved.generation != self.generation() {
            // The accepted state moved between the resolution and this read.
            // Fail closed rather than act under a policy nobody observed.
            return Err(AuthDenied::policy_generation_moved());
        }
        Ok(resolved.grants)
    }

    /// Authenticate one `initialize` handshake into a [`ConnectionAuth`].
    pub async fn authenticate(
        &self,
        transport: TransportKind,
        transport_credential: Credential,
        auth_token: Option<&str>,
        auth_provider: Option<&str>,
    ) -> Result<ConnectionAuth, AuthDenied> {
        self.authenticate_checked(
            transport,
            transport_credential,
            auth_token,
            auth_provider,
            None,
        )
        .await
    }

    /// [`Self::authenticate`] for a bearer bound to one OIDC provider as it
    /// was configured when the bearer was issued. Refused before the bearer
    /// is sent anywhere when, in the accepted state this verification uses,
    /// the provider by that name names another issuer or client, or is gone.
    pub async fn authenticate_bound(
        &self,
        transport: TransportKind,
        auth_token: &str,
        auth_provider: &str,
        binding: &OidcBinding,
    ) -> Result<ConnectionAuth, AuthDenied> {
        self.authenticate_checked(
            transport,
            Credential::None,
            Some(auth_token),
            Some(auth_provider),
            Some(binding),
        )
        .await
    }

    async fn authenticate_checked(
        &self,
        transport: TransportKind,
        transport_credential: Credential,
        auth_token: Option<&str>,
        auth_provider: Option<&str>,
        binding: Option<&OidcBinding>,
    ) -> Result<ConnectionAuth, AuthDenied> {
        #[cfg(test)]
        {
            let pause = self.authenticate_pause.lock().unwrap().take();
            if let Some((arrived, release)) = pause {
                arrived.notify_one();
                release.notified().await;
            }
        }
        let state = self.state();
        // Checked against the same state whose registry would send the
        // bearer: a provider repointed or removed since it was issued never
        // receives it.
        if let Some(binding) = binding
            && state.oidc_bindings.get(auth_provider.unwrap_or_default()) != Some(binding)
        {
            return Err(AuthDenied::from_deny_reason(DenyReason::UnknownProvider));
        }
        // The generation the provider is about to verify against. Provider
        // verification below may await an IdP round trip; a trusted config
        // write can install a new generation during that await. Captured
        // here so the post-await gate can tell whether verification completed
        // under a policy that has since been superseded.
        let verification_generation = state.resolver.generation();
        let (outcome, native_token_hash, local_evidence) = if let Some(token) = auth_token {
            // Explicit credential wins over the transport-intrinsic one.
            // Unnamed bearers select the native pairing provider — a fixed
            // default, not a scan.
            let selection = auth_provider.unwrap_or("native");
            let credential = Credential::Bearer(token.to_owned());
            let hash = (selection == "native").then(|| PairingGuard::token_hash(token));
            (
                state.registry.resolve_named(selection, &credential).await,
                hash,
                if selection == "native" {
                    LocalCredentialEvidence::NativeTokenHash
                } else {
                    LocalCredentialEvidence::Oidc
                },
            )
        } else if transport_credential.is_transport_intrinsic() {
            (
                state.registry.route_transport(&transport_credential).await,
                None,
                match transport_credential {
                    Credential::Peercred { uid } => LocalCredentialEvidence::Peercred { uid },
                    _ => unreachable!(),
                },
            )
        } else {
            match transport {
                // Local compatibility (RFC 7141 §migration): with no local
                // roster configured, the socket mode / pipe ACL remains
                // the credential and the connection is the shared
                // operator. The moment a roster exists this path closes —
                // a failed or absent credential never falls back.
                TransportKind::Local if !state.local_roster_configured => (
                    AuthOutcome::Verified(AuthenticatedIdentity::shared_operator(
                        AuthMethod::SharedOperator,
                    )),
                    None,
                    LocalCredentialEvidence::LocalCompatibility,
                ),
                TransportKind::Local => {
                    return Err(AuthDenied::local_roster_required());
                }
                TransportKind::Wss => {
                    return Err(AuthDenied::remote_token_required());
                }
                // An in-process duplex is same-host but vouched for by
                // nothing: no socket mode, no pipe ACL, no peer uid. It gets
                // no compatibility path, roster or not.
                TransportKind::Inproc => {
                    return Err(AuthDenied::inproc_token_required());
                }
            }
        };

        let identity = match outcome {
            AuthOutcome::Verified(identity) => identity,
            AuthOutcome::Denied { reason } => return Err(AuthDenied::from_deny_reason(reason)),
        };
        // Provider verification above may have awaited an IdP round trip
        // (OIDC introspection / transport routing). A trusted config write
        // can publish a new generation during that await — removing the
        // resolving profile, or tightening the provider's verification
        // requirements. Admitting the request against the pre-await snapshot
        // would accept evidence produced under a superseded policy and admit
        // it for the first time under authority that no longer holds.
        //
        // If the generation moved across the await, recheck the evidence
        // against the state now in force BEFORE resolving — exactly the rule
        // an established binding follows at a moved generation
        // (`resolve_current`). Local evidence (native pairing, peercred,
        // local-compat) is rechecked inline against the new roster/trust
        // posture; OIDC evidence cannot be reverified here (the bearer is
        // deliberately not retained), so a moved generation fails closed and
        // the client must initialize again rather than being admitted on a
        // verification the new verifier policy never sanctioned. At an
        // unchanged generation the evidence cannot have been invalidated, so
        // the recheck is skipped and grants resolve directly.
        let current = self.state();
        if verification_generation != current.resolver.generation() {
            current
                .revalidates_local_evidence(
                    &identity,
                    &local_evidence,
                    native_token_hash.as_deref(),
                    &|hash| self.pairing.subject_for_hash(hash),
                )
                .map_err(AuthDenied::from_deny_reason)?;
        }
        // Resolve grants against the state currently in force, not the
        // pre-await snapshot: a profile removed during the await fails closed
        // here (NotEntitled) instead of admitting a stale grant.
        let resolved = current
            .resolve(&identity)
            .map_err(AuthDenied::from_deny_reason)?;
        Ok(ConnectionAuth {
            identity,
            principal: resolved.principal,
            grants: resolved.grants,
            generation: resolved.generation,
            native_token_hash,
            local_evidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use strum::IntoEnumIterator;
    use zeroclaw_api::grants::{Resource, Verb};
    use zeroclaw_api::principal::{ActorKind, PrincipalId};
    use zeroclaw_config::pairing::PairingCodePolicy;
    use zeroclaw_config::schema::{OidcConfig, PermissionProfileConfig, UserConfig};

    fn base_config() -> Config {
        Config::default()
    }

    fn shared_operator_identity() -> AuthenticatedIdentity {
        AuthenticatedIdentity::shared_operator(AuthMethod::SharedOperator)
    }

    fn config_with_roster(uid: u32) -> Config {
        let mut config = base_config();
        config.permission_profiles.insert(
            "operator".into(),
            PermissionProfileConfig {
                grants: std::collections::HashMap::from([(Resource::Sessions, vec![Verb::Read])]),
                ..PermissionProfileConfig::default()
            },
        );
        config.users.insert(
            "alice".into(),
            UserConfig {
                principal_id: None,
                uid: Some(uid),
                password_hash: None,
                permission_profiles: vec!["operator".into()],
            },
        );
        config
    }

    fn auth_for(config: &Config, tokens: &[&str]) -> RpcInboundAuth {
        let tokens: Vec<String> = tokens.iter().map(|t| (*t).to_string()).collect();
        RpcInboundAuth::from_config(
            config,
            Arc::new(PairingGuard::new(
                true,
                &tokens,
                PairingCodePolicy::default(),
            )),
        )
        .expect("valid")
    }

    /// Wait until `queued()` holds, failing if `writer` finishes first.
    fn wait_until_queued(queued: impl Fn() -> bool, writer: &std::thread::JoinHandle<impl Send>) {
        let started = std::time::Instant::now();
        while !queued() {
            assert!(
                !writer.is_finished(),
                "the writer finished while a lease was held"
            );
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the writer never reached its lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Negative control for the upload race tests: while a lease is held a
    /// publication queues and the probe reports it; once the lease is
    /// released the publication goes through and the probe turns false. A
    /// lease released before an upload's write therefore changes what those
    /// tests observe at the write.
    #[test]
    fn a_publication_waits_for_a_held_lease_and_proceeds_once_it_is_released() {
        let auth = Arc::new(auth_for(&base_config(), &["zc_tok"]));
        let before = auth.generation();
        let lease = auth.hold_authority();
        let publisher = {
            let auth = Arc::clone(&auth);
            std::thread::spawn(move || auth.refresh_from_config(&base_config()).unwrap())
        };
        wait_until_queued(|| auth.publication_queued_behind_a_lease(), &publisher);
        drop(lease);
        assert_eq!(publisher.join().unwrap(), before + 1);
        assert!(!auth.publication_queued_behind_a_lease());
        assert_eq!(auth.generation(), before + 1);
    }

    /// The same control for an unpairing, which queues at the paired-token
    /// lock rather than the accepted-state lock.
    #[test]
    fn an_unpairing_waits_for_a_held_lease_and_proceeds_once_it_is_released() {
        let auth = Arc::new(auth_for(&base_config(), &["zc_tok"]));
        let lease = auth.hold_authority();
        let revoker = {
            let auth = Arc::clone(&auth);
            std::thread::spawn(move || auth.pairing().revoke_token("zc_tok"))
        };
        wait_until_queued(
            || auth.pairing().token_write_queued_behind_a_hold(),
            &revoker,
        );
        drop(lease);
        assert!(
            revoker.join().unwrap(),
            "the token was paired and is now revoked"
        );
        assert!(!auth.pairing().token_write_queued_behind_a_hold());
        assert!(!auth.pairing().token_is_paired("zc_tok"));
    }

    /// A lease answers from what it holds: a publication that landed before
    /// it was taken is what it sees.
    #[test]
    fn a_lease_taken_after_a_publication_sees_that_publication() {
        let auth = auth_for(&base_config(), &["zc_tok"]);
        let generation = auth.refresh_from_config(&base_config()).unwrap();
        let lease = auth.hold_authority();
        assert_eq!(lease.state.resolver.generation(), generation);
    }

    /// Under a lease, a roster-bound connection at a moved generation
    /// revalidates from the held token set as its roster principal: it keeps
    /// only that user's grants, never the operator's, and loses them once its
    /// token is revoked.
    #[tokio::test]
    async fn a_lease_revalidates_a_bound_connection_as_its_roster_principal() {
        let config = config_with_bound_token();
        let auth = auth_from_gateway(&config);
        let conn = bound_connection(&auth).await;
        let mut next = config.clone();
        next.permission_profiles
            .insert("extra".into(), PermissionProfileConfig::default());
        auth.refresh_from_config(&next).expect("valid refresh");

        {
            let lease = auth.hold_authority();
            assert_ne!(lease.state.resolver.generation(), conn.generation);
            let grants = lease
                .current_grants(&conn)
                .expect("the bound identity revalidates under the lease");
            assert!(grants.permits(Resource::Sessions, Verb::Read));
            assert!(!grants.admin, "never the operator's full access");
        }

        assert!(auth.pairing().revoke_token("zc_bound"));
        let lease = auth.hold_authority();
        assert_eq!(
            lease.current_grants(&conn).unwrap_err().code,
            AUTH_REQUIRED,
            "a revoked bound token loses its grants under a lease too"
        );
    }

    #[tokio::test]
    async fn local_with_no_roster_keeps_the_legacy_trusted_path() {
        let auth = auth_for(&base_config(), &[]);
        let conn = auth
            .authenticate(TransportKind::Local, Credential::None, None, None)
            .await
            .expect("legacy local path");
        assert_eq!(conn.principal.id.as_str(), PrincipalId::SHARED_OPERATOR);
        assert!(conn.grants.admin, "single-operator behavior is unchanged");
    }

    #[tokio::test]
    async fn inproc_with_no_roster_gets_no_compatibility_path() {
        // Same daemon state as the legacy local path above; the in-process
        // duplex still has to present a credential.
        let auth = auth_for(&base_config(), &[]);
        let denied = auth
            .authenticate(TransportKind::Inproc, Credential::None, None, None)
            .await
            .unwrap_err();
        assert_eq!(denied.code, AUTH_REQUIRED);
        assert_eq!(denied.reason(), RpcDenialReason::InprocTokenRequired);
        // The refusal names the one way in: a duplex has no peer uid, so
        // pointing at a mapped local uid would send the caller nowhere.
        assert_eq!(
            denied.message,
            crate::i18n::get_required_cli_string("rpc-auth-inproc-token-required")
        );
        assert!(denied.message.contains("auth_token"), "{}", denied.message);
        assert!(!denied.message.contains("uid"), "{}", denied.message);
    }

    #[tokio::test]
    async fn inproc_with_a_paired_token_authenticates_as_that_token_does_elsewhere() {
        let auth = auth_for(&base_config(), &["zc_tok"]);
        let conn = auth
            .authenticate(
                TransportKind::Inproc,
                Credential::None,
                Some("zc_tok"),
                None,
            )
            .await
            .expect("paired token is accepted on the duplex");
        assert_eq!(conn.principal.id.as_str(), PrincipalId::SHARED_OPERATOR);
    }

    #[tokio::test]
    async fn local_with_a_roster_closes_the_no_credential_path() {
        let auth = auth_for(&config_with_roster(4242), &[]);
        let denied = auth
            .authenticate(TransportKind::Local, Credential::None, None, None)
            .await
            .unwrap_err();
        assert_eq!(denied.code, AUTH_REQUIRED);
    }

    #[tokio::test]
    async fn remote_without_a_token_is_denied() {
        let auth = auth_for(&base_config(), &["zc_tok"]);
        let denied = auth
            .authenticate(TransportKind::Wss, Credential::None, None, None)
            .await
            .unwrap_err();
        assert_eq!(denied.code, AUTH_REQUIRED);
    }

    #[tokio::test]
    async fn remote_pairing_token_authenticates_and_records_liveness_hash() {
        let auth = auth_for(&base_config(), &["zc_tok"]);
        let conn = auth
            .authenticate(TransportKind::Wss, Credential::None, Some("zc_tok"), None)
            .await
            .expect("paired token authenticates");
        assert_eq!(conn.principal.id.as_str(), PrincipalId::SHARED_OPERATOR);
        assert_eq!(
            conn.native_token_hash.as_deref(),
            Some(PairingGuard::token_hash("zc_tok").as_str()),
            "the connection retains only the hash, for live revocation checks"
        );
        assert!(
            auth.pairing()
                .token_hash_is_paired(conn.native_token_hash.as_deref().unwrap())
        );
    }

    /// `alice` (Sessions:Read only) with one pairing token bound to her and
    /// one unbound token, loaded the way the daemon loads them.
    fn config_with_bound_token() -> Config {
        let mut config = config_with_roster(4242);
        config.gateway.paired_tokens = vec!["zc_shared".into()];
        config
            .gateway
            .paired_token_users
            .insert(PairingGuard::token_hash("zc_bound"), "alice".into());
        config
    }

    fn auth_from_gateway(config: &Config) -> RpcInboundAuth {
        RpcInboundAuth::from_config(
            config,
            Arc::new(PairingGuard::from_gateway_config(&config.gateway)),
        )
        .expect("valid")
    }

    async fn bound_connection(auth: &RpcInboundAuth) -> ConnectionAuth {
        auth.authenticate(TransportKind::Wss, Credential::None, Some("zc_bound"), None)
            .await
            .expect("a bound pairing token authenticates")
    }

    #[tokio::test]
    async fn bound_pairing_token_resolves_to_its_roster_grants() {
        let auth = auth_from_gateway(&config_with_bound_token());
        let conn = bound_connection(&auth).await;
        assert_eq!(conn.principal.id.as_str(), "user:alice");
        assert_eq!(conn.principal.auth_method, AuthMethod::Native);
        assert!(
            conn.principal.is_authenticated(),
            "a bound token is a distinct, scoped principal"
        );
        assert!(conn.grants.permits(Resource::Sessions, Verb::Read));
        assert!(!conn.grants.admin, "never the operator's full access");
        assert!(!conn.grants.permits(Resource::Config, Verb::Update));
        assert_eq!(
            conn.native_token_hash.as_deref(),
            Some(PairingGuard::token_hash("zc_bound").as_str()),
            "liveness is still checked by the token's hash"
        );
    }

    #[tokio::test]
    async fn unbound_pairing_token_beside_a_roster_stays_the_shared_operator() {
        let auth = auth_from_gateway(&config_with_bound_token());
        let conn = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("zc_shared"),
                None,
            )
            .await
            .expect("an unbound pairing token authenticates");
        assert_eq!(conn.principal.id.as_str(), PrincipalId::SHARED_OPERATOR);
        assert!(conn.grants.admin);
    }

    /// An unbound token beside a roster revalidates at a moved generation,
    /// directly and under a lease, as the shared operator it was admitted as.
    #[tokio::test]
    async fn unbound_connection_revalidates_as_the_shared_operator() {
        let config = config_with_bound_token();
        let auth = auth_from_gateway(&config);
        let conn = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("zc_shared"),
                None,
            )
            .await
            .expect("an unbound pairing token authenticates");
        let mut next = config.clone();
        next.permission_profiles
            .insert("extra".into(), PermissionProfileConfig::default());
        auth.refresh_from_config(&next).expect("valid refresh");
        assert_ne!(auth.generation(), conn.generation);

        let resolved = auth
            .resolve_current(&conn)
            .expect("the connection revalidates as the shared operator");
        assert_eq!(resolved.principal.id.as_str(), PrincipalId::SHARED_OPERATOR);
        let lease = auth.hold_authority();
        assert!(
            lease
                .current_grants(&conn)
                .expect("the connection revalidates under the lease")
                .admin
        );
    }

    #[tokio::test]
    async fn bound_connection_survives_a_policy_generation_change() {
        let config = config_with_bound_token();
        let auth = auth_from_gateway(&config);
        let conn = bound_connection(&auth).await;

        let mut next = config.clone();
        next.permission_profiles
            .insert("extra".into(), PermissionProfileConfig::default());
        auth.refresh_from_config(&next).expect("valid refresh");
        assert_ne!(auth.generation(), conn.generation);

        let resolved = auth
            .resolve_current(&conn)
            .expect("the connection revalidates as its roster principal");
        assert_eq!(resolved.principal.id.as_str(), "user:alice");
        assert!(
            auth.current_grants(&conn)
                .expect("still live")
                .permits(Resource::Sessions, Verb::Read)
        );
    }

    #[tokio::test]
    async fn bound_token_of_a_removed_user_is_not_entitled() {
        let config = config_with_bound_token();
        let auth = auth_from_gateway(&config);
        let conn = bound_connection(&auth).await;

        let mut next = config.clone();
        next.users.clear();
        auth.refresh_from_config(&next).expect("valid refresh");

        assert_eq!(
            auth.resolve_current(&conn).unwrap_err(),
            DenyReason::NotEntitled,
            "an established connection loses its grants, it never widens"
        );
        let denied = auth
            .authenticate(TransportKind::Wss, Credential::None, Some("zc_bound"), None)
            .await
            .unwrap_err();
        assert_eq!(denied.code, FORBIDDEN, "a fresh handshake is refused too");
    }

    #[tokio::test]
    async fn revoking_a_bound_token_ends_its_connection() {
        let auth = auth_from_gateway(&config_with_bound_token());
        let conn = bound_connection(&auth).await;
        assert!(auth.pairing().revoke_token("zc_bound"));
        let denied = auth.credential_is_live(&conn).unwrap_err();
        assert_eq!(denied.code, AUTH_REQUIRED);
    }

    #[tokio::test]
    async fn wrong_token_is_denied_with_no_fallback() {
        let auth = auth_for(&base_config(), &["zc_tok"]);
        let denied = auth
            .authenticate(TransportKind::Wss, Credential::None, Some("zc_wrong"), None)
            .await
            .unwrap_err();
        assert_eq!(denied.code, AUTH_REQUIRED);
    }

    #[tokio::test]
    async fn unknown_provider_selection_is_denied() {
        let auth = auth_for(&base_config(), &["zc_tok"]);
        let denied = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("zc_tok"),
                Some("oidc.ghost"),
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code, AUTH_REQUIRED);
    }

    #[tokio::test]
    async fn peercred_routes_to_the_roster_principal() {
        let auth = auth_for(&config_with_roster(4242), &[]);
        let conn = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .expect("roster uid authenticates");
        assert_eq!(conn.principal.id.as_str(), "user:alice");
        assert_eq!(conn.principal.actor, ActorKind::Human);
        assert!(conn.grants.permits(Resource::Sessions, Verb::Read));
        assert!(!conn.grants.admin);
    }

    #[tokio::test]
    async fn unmatched_peercred_is_denied_even_with_no_roster() {
        // daemon uid is current process uid; an arbitrary other uid with
        // no roster entry must not reach the legacy path — the provider's
        // denial is authoritative.
        let auth = auth_for(&base_config(), &[]);
        let foreign_uid = PeercredAuthProvider::current_process_uid().wrapping_add(1);
        let denied = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: foreign_uid },
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(denied.code, AUTH_REQUIRED);
    }

    #[tokio::test]
    async fn refresh_bumps_generation_and_rebinds_the_roster() {
        let auth = auth_for(&config_with_roster(4242), &[]);
        let before = auth.generation();
        // Roster entry removed: local no-credential path stays CLOSED?
        // No — with the roster gone the compatibility path reopens, and
        // the previously mapped uid loses its principal.
        let generation = auth
            .refresh_from_config(&base_config())
            .expect("a valid base config refreshes");
        assert!(generation > before);
        let denied = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            denied.code, AUTH_REQUIRED,
            "unbound uid denies after refresh"
        );
    }

    #[tokio::test]
    async fn rejected_refresh_preserves_the_complete_accepted_snapshot() {
        let config = config_with_roster(4242);
        let auth = auth_for(&config, &[]);
        let before_generation = auth.generation();
        let before_names = auth.provider_names();

        let mut rejected = config;
        rejected.users.clear();
        rejected.security.trust_daemon_uid = false;
        rejected.oidc.insert("broken".into(), OidcConfig::default());
        assert!(auth.refresh_from_config(&rejected).is_err());
        assert_eq!(auth.generation(), before_generation);
        assert_eq!(auth.provider_names(), before_names);
        assert!(
            auth.authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .is_ok(),
            "a rejected candidate must not leak its roster or trust changes"
        );
    }

    #[test]
    fn refresh_rebuilds_the_live_oidc_provider_registry() {
        let auth = auth_for(&config_with_roster(4242), &[]);
        assert!(!auth.provider_names().iter().any(|name| name == "oidc.corp"));

        let mut with_oidc = config_with_roster(4242);
        with_oidc.oidc.insert(
            "corp".into(),
            OidcConfig {
                issuer: "https://sso.example.com".into(),
                audience: "zeroclaw".into(),
                claim_path: "groups".into(),
                profile_map: std::collections::HashMap::from([("ops".into(), "operator".into())]),
                ..OidcConfig::default()
            },
        );
        auth.refresh_from_config(&with_oidc)
            .expect("valid OIDC config refreshes");
        assert!(auth.provider_names().iter().any(|name| name == "oidc.corp"));

        auth.refresh_from_config(&config_with_roster(4242))
            .expect("valid OIDC removal refreshes");
        assert!(!auth.provider_names().iter().any(|name| name == "oidc.corp"));
    }

    #[tokio::test]
    async fn invalid_startup_denies_shared_operator_routes() {
        let mut invalid = base_config();
        invalid.oidc.insert("broken".into(), OidcConfig::default());
        let auth = auth_for(&invalid, &["zc_tok"]);
        for (transport, token) in [
            (TransportKind::Local, None),
            (TransportKind::Wss, Some("zc_tok")),
        ] {
            auth.authenticate(transport, Credential::None, token, None)
                .await
                .expect_err("invalid startup policy must deny every principal");
        }
    }

    #[tokio::test]
    async fn stale_peercred_is_reverified_before_grants_are_reused() {
        let config = config_with_roster(4242);
        let auth = auth_for(&config, &[]);
        let conn = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .expect("initial peer credential");
        auth.refresh_from_config(&base_config())
            .expect("valid replacement policy");
        assert!(
            auth.revalidate_and_resolve(&conn).is_err(),
            "a removed uid cannot retain old grants through a stale connection"
        );
    }

    #[tokio::test]
    async fn startup_with_wss_and_a_pairing_path_constructs() {
        let mut config = base_config();
        config.wss.enabled = true;
        config.gateway.require_pairing = true;
        assert!(
            RpcInboundAuth::from_config(
                &config,
                Arc::new(PairingGuard::new(true, &[], PairingCodePolicy::default()))
            )
            .is_ok(),
            "pairing-capable WSS config is startable; handshakes deny until paired"
        );
    }

    #[test]
    fn deny_all_state_is_installed_only_for_invalid_auth_sections() {
        // A wss listener with no credential path is rejected by config
        // validation, so no supported surface can save it; if one is already
        // on disk the daemon still boots with an ordinary policy and the
        // listener denies every remote handshake. It is NOT a deny-all state.
        let mut unusable_listener = base_config();
        unusable_listener.wss.enabled = true;
        unusable_listener.gateway.require_pairing = false;
        assert!(
            unusable_listener.validate().is_err(),
            "config validation must reject a credential-path-less wss listener"
        );
        let auth = RpcInboundAuth::from_config(
            &unusable_listener,
            Arc::new(PairingGuard::new(false, &[], PairingCodePolicy::default())),
        )
        .expect("the daemon still boots so an operator can repair it");
        assert!(
            auth.resolve(&shared_operator_identity()).is_ok(),
            "the local shared operator keeps the repair path"
        );

        // An authorization section that does not compile is the deny-all
        // case: the roster references a profile that is not configured.
        let mut dangling = base_config();
        dangling.users.insert(
            "alice".into(),
            UserConfig {
                principal_id: None,
                uid: Some(4242),
                password_hash: None,
                permission_profiles: vec!["not-configured".into()],
            },
        );
        let auth = RpcInboundAuth::from_config(
            &dangling,
            Arc::new(PairingGuard::new(false, &[], PairingCodePolicy::default())),
        )
        .expect("an invalid policy installs deny-all rather than refusing to load");
        assert!(
            auth.resolve(&shared_operator_identity()).is_err(),
            "a deny-all state refuses even the shared operator's ordinary grants"
        );
    }

    #[tokio::test]
    async fn deny_all_refuses_the_daemon_uid_so_only_the_on_disk_repair_remains() {
        // The Recovery section of docs/book/src/security/authentication.md
        // splits the two lockout states on exactly this behaviour: a policy
        // that compiles keeps the daemon's own uid on the trusted local path,
        // and a deny-all accepted state does not, so nothing reachable over
        // RPC repairs it.
        let mut dangling = base_config();
        dangling.security.trust_daemon_uid = true;
        dangling.users.insert(
            "alice".into(),
            UserConfig {
                principal_id: None,
                uid: Some(4242),
                password_hash: None,
                permission_profiles: vec!["not-configured".into()],
            },
        );
        let daemon_uid = PeercredAuthProvider::current_process_uid();
        let auth = auth_for(&dangling, &["zc_tok"]);
        auth.authenticate(
            TransportKind::Local,
            Credential::Peercred { uid: daemon_uid },
            None,
            None,
        )
        .await
        .expect_err("a deny-all state refuses the daemon's own uid as well");

        // The same roster on a policy that compiles keeps that route open, so
        // the refusal above is the deny-all state and not the roster entry.
        let mut repaired = dangling;
        repaired
            .permission_profiles
            .insert("not-configured".into(), PermissionProfileConfig::default());
        let auth = auth_for(&repaired, &["zc_tok"]);
        auth.authenticate(
            TransportKind::Local,
            Credential::Peercred { uid: daemon_uid },
            None,
            None,
        )
        .await
        .expect("a compiling policy keeps the daemon uid on the trusted local path");
    }

    fn oidc_config() -> Config {
        let mut config = config_with_roster(4242);
        config.oidc.insert(
            "corp".into(),
            OidcConfig {
                issuer: "https://sso.example.com".into(),
                audience: "zeroclaw".into(),
                claim_path: "groups".into(),
                profile_map: std::collections::HashMap::from([("ops".into(), "operator".into())]),
                ..OidcConfig::default()
            },
        );
        config
    }

    /// The binding `initialize` produces for a verified OIDC access token.
    fn oidc_binding(auth: &RpcInboundAuth) -> ConnectionAuth {
        let serde_json::Value::Object(claims) = serde_json::json!({ "groups": ["ops"] }) else {
            unreachable!()
        };
        let identity = AuthenticatedIdentity::new(
            zeroclaw_api::principal::IdentitySubject::Oidc {
                issuer: "https://sso.example.com".into(),
                subject: "alice".into(),
            },
            AuthMethod::Oidc,
        )
        .with_provider_alias("corp")
        .with_claims(claims);
        let resolved = auth.resolve(&identity).expect("the OIDC identity resolves");
        ConnectionAuth {
            identity,
            principal: resolved.principal,
            grants: resolved.grants,
            generation: resolved.generation,
            native_token_hash: None,
            local_evidence: LocalCredentialEvidence::Oidc,
        }
    }

    #[test]
    fn resolve_current_keeps_an_oidc_binding_until_the_generation_moves() {
        let config = oidc_config();
        let auth = auth_for(&config, &[]);
        let binding = oidc_binding(&auth);

        let resolved = auth
            .resolve_current(&binding)
            .expect("an OIDC binding at its own generation stays usable");
        assert!(resolved.grants.permits(Resource::Sessions, Verb::Read));
        assert!(
            auth.revalidate_and_resolve(&binding).is_err(),
            "revalidation is for a changed generation, where an OIDC bearer cannot be reverified"
        );

        auth.refresh_from_config(&config)
            .expect("republishing the same policy compiles");
        assert!(
            auth.resolve_current(&binding).is_err(),
            "after a publication the OIDC binding must initialize again"
        );
    }

    #[test]
    fn publish_accepted_moves_the_generation_only_when_authorization_inputs_change() {
        let config = oidc_config();
        let auth = auth_for(&config, &[]);
        let binding = oidc_binding(&auth);
        let generation = auth.generation();

        let mut unrelated = config.clone();
        unrelated.gateway.port = unrelated.gateway.port.wrapping_add(1);
        assert_eq!(
            auth.publish_accepted(&unrelated, 1)
                .expect("an unrelated save publishes"),
            generation,
            "a save that changes no authorization input keeps the generation"
        );
        assert_eq!(auth.accepted_revision(), 1);
        auth.resolve_current(&binding)
            .expect("an OIDC binding survives an unrelated save");

        let mut narrowed = unrelated;
        narrowed
            .permission_profiles
            .insert("reader".into(), PermissionProfileConfig::default());
        let moved = auth
            .publish_accepted(&narrowed, 2)
            .expect("a profile change publishes");
        assert!(moved > generation, "a profile change moves the generation");
        assert!(
            auth.resolve_current(&binding).is_err(),
            "after an authorization change the OIDC binding must initialize again"
        );
    }

    /// A roster uid changed by a save must take effect on both sides: the old
    /// uid stops authenticating and the new one starts. Asserting only that the
    /// generation moved would pass even if the accepted roster never changed.
    #[tokio::test]
    async fn publishing_a_uid_swap_moves_authorization_to_the_new_uid() {
        let config = config_with_roster(4242);
        let auth = auth_for(&config, &[]);
        auth.authenticate(
            TransportKind::Local,
            Credential::Peercred { uid: 4242 },
            None,
            None,
        )
        .await
        .expect("the rostered uid authenticates before the swap");

        let mut swapped = config;
        swapped.users.get_mut("alice").unwrap().uid = Some(4343);
        auth.publish_accepted(&swapped, 1)
            .expect("a roster uid swap publishes");

        let denied = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .expect_err("the superseded uid must stop authenticating");
        assert_eq!(denied.code, AUTH_REQUIRED);
        auth.authenticate(
            TransportKind::Local,
            Credential::Peercred { uid: 4343 },
            None,
            None,
        )
        .await
        .expect("the newly rostered uid authenticates after the swap");
    }

    /// Two writers publishing concurrently: the one that persisted an older
    /// revision must not reinstall its superseded policy over the newer one.
    /// The accepted roster, not just the revision counter, has to hold.
    #[tokio::test]
    async fn a_stale_concurrent_publication_cannot_reinstall_superseded_policy() {
        let config = config_with_roster(4242);
        let auth = auth_for(&config, &[]);

        let mut newer = config.clone();
        newer.users.get_mut("alice").unwrap().uid = Some(4343);
        auth.publish_accepted(&newer, 2)
            .expect("the newer revision publishes");

        // The slow writer's candidate still carries the old uid at revision 1.
        auth.publish_accepted(&config, 1)
            .expect("a stale publication is a no-op, not an error");
        assert_eq!(
            auth.accepted_revision(),
            2,
            "a stale publication must not move the accepted revision back"
        );

        let denied = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .expect_err("the superseded uid must not be reinstated by a stale publish");
        assert_eq!(denied.code, AUTH_REQUIRED);
        auth.authenticate(
            TransportKind::Local,
            Credential::Peercred { uid: 4343 },
            None,
            None,
        )
        .await
        .expect("the newer roster still governs after the stale publish");
    }

    /// Removing daemon-uid trust must reach connections already established on
    /// it, not only new ones: the established binding has to revalidate and
    /// lose its authorization at the next resolve.
    #[tokio::test]
    async fn removing_daemon_uid_trust_denies_an_established_connection() {
        let mut trusting = config_with_roster(4242);
        trusting.security.trust_daemon_uid = true;
        let auth = auth_for(&trusting, &[]);
        let daemon_uid = PeercredAuthProvider::current_process_uid();
        let established = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: daemon_uid },
                None,
                None,
            )
            .await
            .expect("the daemon uid is trusted before the change");
        auth.resolve_current(&established)
            .expect("the established connection resolves while the trust stands");

        let mut untrusting = trusting;
        untrusting.security.trust_daemon_uid = false;
        auth.publish_accepted(&untrusting, 1)
            .expect("removing daemon uid trust publishes");

        assert!(
            auth.resolve_current(&established).is_err(),
            "an established daemon-uid connection must lose authorization once the trust is removed"
        );
    }

    /// A connection established through the no-roster compatibility path must
    /// be re-evaluated once a roster exists: compatibility is the migration
    /// state, and adding a roster ends it for connections already open.
    #[tokio::test]
    async fn adding_a_roster_denies_an_established_compatibility_connection() {
        let compat = base_config();
        let auth = auth_for(&compat, &[]);
        // With no roster the socket mode is the credential: a local connection
        // presenting none is admitted as the shared operator.
        let established = auth
            .authenticate(TransportKind::Local, Credential::None, None, None)
            .await
            .expect("the compatibility path admits a local connection with no roster");
        auth.resolve_current(&established)
            .expect("the compatibility connection resolves while no roster exists");

        auth.publish_accepted(&config_with_roster(4343), 1)
            .expect("adding a roster publishes");

        assert!(
            auth.resolve_current(&established).is_err(),
            "adding a roster must end the compatibility admission for an open connection"
        );
    }

    /// Tightening `required_acr` through a save must reach connections already
    /// established on the old requirement, not only fresh tokens: the OIDC
    /// binding has to initialize again rather than keep resolving. Rejection of
    /// a fresh token that lacks the acr is covered by the provider's own tests
    /// in `security::auth_provider::oidc`.
    #[test]
    fn tightening_required_acr_forces_an_established_oidc_binding_to_reinitialize() {
        let config = oidc_config();
        let auth = auth_for(&config, &[]);
        let binding = oidc_binding(&auth);
        auth.resolve_current(&binding)
            .expect("the OIDC binding resolves under the accepted requirement");

        let mut tightened = config;
        tightened
            .oidc
            .get_mut("corp")
            .expect("the fixture provider exists")
            .required_acr = vec!["urn:example:assurance:mfa".into()];
        let moved = auth
            .publish_accepted(&tightened, 1)
            .expect("an ACR tightening publishes");
        assert!(
            moved > binding.generation,
            "tightening the acr requirement must move the generation"
        );
        assert!(
            auth.resolve_current(&binding).is_err(),
            "an established OIDC binding must initialize again after the acr tightens"
        );
    }

    #[test]
    fn publish_accepted_moves_the_generation_for_every_authorization_input() {
        type Mutation = fn(&mut Config);
        let mutations: [(&str, Mutation); 8] = [
            ("an OIDC field", |config| {
                config.oidc.get_mut("corp").unwrap().audience = "zeroclaw-next".into();
            }),
            ("a nested OIDC claim mapping", |config| {
                let corp = config.oidc.get_mut("corp").unwrap();
                corp.profile_map =
                    std::collections::HashMap::from([("admins".into(), "operator".into())]);
            }),
            ("a roster uid", |config| {
                config.users.get_mut("alice").unwrap().uid = Some(4343);
            }),
            ("a new roster entry", |config| {
                config.users.insert(
                    "bob".into(),
                    UserConfig {
                        principal_id: None,
                        uid: Some(4344),
                        password_hash: None,
                        permission_profiles: vec!["operator".into()],
                    },
                );
            }),
            ("a permission profile grant", |config| {
                config
                    .permission_profiles
                    .get_mut("operator")
                    .unwrap()
                    .grants
                    .insert(Resource::Cost, vec![Verb::Read]);
            }),
            ("the daemon uid trust posture", |config| {
                config.security.trust_daemon_uid = !config.security.trust_daemon_uid;
            }),
            ("the password provider switch", |config| {
                config.security.password_auth.enabled = !config.security.password_auth.enabled;
            }),
            ("a roster password hash", |config| {
                config.users.get_mut("alice").unwrap().password_hash =
                    Some(POLICY_SHAPED_HASH.into());
            }),
        ];
        for (input, mutate) in mutations {
            let config = oidc_config();
            let auth = auth_for(&config, &[]);
            let generation = auth.generation();
            let mut changed = config;
            mutate(&mut changed);
            let moved = auth
                .publish_accepted(&changed, 1)
                .unwrap_or_else(|e| panic!("{input}: the change publishes: {e}"));
            assert!(moved > generation, "{input} must move the generation");
        }
    }

    /// A PHC string inside the password policy, with filler salt and output.
    /// Compiling a policy never hashes, so no real password is needed.
    const POLICY_SHAPED_HASH: &str = "$scrypt$ln=15,r=8,p=3$BwcHBwcHBwcHBwcHBwcHBw$\
                                      CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk";

    #[test]
    fn password_provider_is_registered_only_while_enabled() {
        let mut config = config_with_roster(4242);
        config.users.get_mut("alice").unwrap().password_hash = Some(POLICY_SHAPED_HASH.into());
        assert_eq!(
            auth_for(&config, &[]).provider_names(),
            vec!["native", "peercred"],
            "a stored hash alone registers nothing"
        );

        config.security.password_auth.enabled = true;
        assert_eq!(
            auth_for(&config, &[]).provider_names(),
            vec!["native", "peercred", "password"]
        );
    }

    #[test]
    fn password_provider_needs_pairing_to_register() {
        let mut config = config_with_roster(4242);
        config.users.get_mut("alice").unwrap().password_hash = Some(POLICY_SHAPED_HASH.into());
        config.security.password_auth.enabled = true;
        let unpaired = RpcInboundAuth::from_config(
            &config,
            Arc::new(PairingGuard::new(false, &[], PairingCodePolicy::default())),
        )
        .expect("valid");
        assert_eq!(
            unpaired.provider_names(),
            vec!["native", "peercred"],
            "with pairing off the provider must stay unregistered"
        );
    }

    #[test]
    fn deny_all_state_never_registers_the_password_provider() {
        let mut config = config_with_roster(4242);
        config.security.password_auth.enabled = true;
        config.users.get_mut("alice").unwrap().permission_profiles = vec!["not-configured".into()];
        let auth = auth_for(&config, &[]);
        assert_eq!(auth.provider_names(), vec!["native", "peercred"]);
    }

    #[tokio::test]
    async fn a_bearer_selecting_the_password_provider_is_refused() {
        // A password is never read out of `auth_token`. The stored hash is
        // of the very token sent, so if the bearer were checked as a
        // password it would verify; it must be refused as the mis-kinded
        // credential it is, by the provider that is registered.
        let password = "zeroclaw-test-passphrase";
        let mut config = config_with_roster(4242);
        config.users.get_mut("alice").unwrap().password_hash = Some(
            zeroclaw_config::password_hash::hash_password(password).expect("hash a test password"),
        );
        config.security.password_auth.enabled = true;
        let auth = auth_for(&config, &[]);
        assert!(auth.provider_names().iter().any(|name| name == "password"));
        let denied = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some(password),
                Some("password"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            denied,
            AuthDenied::from_deny_reason(DenyReason::BadCredential)
        );
    }

    #[tokio::test]
    async fn password_and_peer_credential_on_one_entry_are_one_principal() {
        let password = "zeroclaw-test-passphrase";
        let mut config = config_with_roster(4242);
        config.users.get_mut("alice").unwrap().password_hash = Some(
            zeroclaw_config::password_hash::hash_password(password).expect("hash a test password"),
        );
        config.security.password_auth.enabled = true;
        let auth = auth_for(&config, &[]);

        let by_uid = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .expect("roster uid authenticates");
        let verified = auth
            .state()
            .registry
            .resolve_named(
                "password",
                &Credential::Password {
                    username: "alice".into(),
                    password: zeroize::Zeroizing::new(password.into()),
                },
            )
            .await;
        let identity = verified.identity().expect("the password verifies");
        let by_password = auth.resolve(identity).expect("the identity resolves");

        assert_eq!(by_password.principal.id, by_uid.principal.id);
        assert_eq!(by_password.principal.auth_method, AuthMethod::Password);
        assert!(by_password.grants.permits(Resource::Sessions, Verb::Read));
        assert!(!by_password.grants.admin);
    }

    #[test]
    fn publish_accepted_replaces_a_deny_all_state_with_the_repaired_policy() {
        let mut dangling = base_config();
        dangling.users.insert(
            "alice".into(),
            UserConfig {
                principal_id: None,
                uid: Some(4242),
                password_hash: None,
                permission_profiles: vec!["not-configured".into()],
            },
        );
        let auth = auth_for(&dangling, &[]);
        assert!(auth.resolve(&shared_operator_identity()).is_err());

        let mut repaired = dangling;
        repaired
            .permission_profiles
            .insert("not-configured".into(), PermissionProfileConfig::default());
        auth.publish_accepted(&repaired, 1)
            .expect("the repaired policy publishes");
        assert!(
            auth.resolve(&shared_operator_identity()).is_ok(),
            "publishing a compiling policy lifts the deny-all state"
        );
    }

    #[test]
    fn publish_accepted_refuses_an_older_revision() {
        let config = config_with_roster(4242);
        let auth = RpcInboundAuth::from_config(
            &config,
            Arc::new(PairingGuard::new(false, &[], PairingCodePolicy::default())),
        )
        .expect("the fixture policy compiles");
        assert_eq!(auth.accepted_revision(), 0);

        let first = auth
            .publish_accepted(&config, 1)
            .expect("the first publication installs");
        assert_eq!(auth.accepted_revision(), 1);
        assert_eq!(auth.generation(), first);

        // A writer that persisted revision 1 and published late must not
        // reinstall its policy over revision 2.
        let mut newer = config.clone();
        newer
            .permission_profiles
            .insert("reader".into(), PermissionProfileConfig::default());
        let second = auth
            .publish_accepted(&newer, 2)
            .expect("the newer publication installs");
        assert_eq!(auth.accepted_revision(), 2);

        let stale = auth
            .publish_accepted(&config, 1)
            .expect("a stale publication is a no-op, not an error");
        assert_eq!(stale, second, "the generation must not move");
        assert_eq!(auth.accepted_revision(), 2, "the revision must not move");

        assert!(
            auth.accepted_at_least(2).is_ok(),
            "the accepted state has reached revision 2"
        );
        assert!(
            auth.accepted_at_least(3).is_err(),
            "a revision that has not been published yet fails closed"
        );
    }

    // ── Stage 6 evidence: two IdPs coexist; policy rollback fails closed ──

    async fn introspection_idp(subject: &str, groups: &[&str]) -> wiremock::MockServer {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let issuer = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "introspection_endpoint": format!("{issuer}/introspect"),
            })))
            .mount(&server)
            .await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "active": true,
                "token_type": "Bearer",
                "client_id": "daemon-client",
                "iss": issuer,
                "sub": subject,
                "aud": "zeroclaw",
                "exp": now + 600,
                "groups": groups,
            })))
            .mount(&server)
            .await;
        server
    }

    fn oidc_entry(issuer: &str, group: &str, profile: &str) -> zeroclaw_config::schema::OidcConfig {
        zeroclaw_config::schema::OidcConfig {
            issuer: issuer.to_string(),
            audience: "zeroclaw".into(),
            client_id: "daemon".into(),
            client_secret: Some("s3cret".into()),
            validation: zeroclaw_config::schema::OidcValidation::Introspection,
            claim_path: "groups".into(),
            profile_map: std::collections::HashMap::from([(
                group.to_string(),
                profile.to_string(),
            )]),
            // The provider classifies the actor from an operator declaration;
            // an undeclared client is refused however well the token verifies.
            // These fixtures stand in for interactive human sign-ins.
            interactive_clients: vec!["daemon-client".into()],
            ..zeroclaw_config::schema::OidcConfig::default()
        }
    }

    /// A bearer bound to one OIDC provider is verified only by it: when the
    /// accepted state's provider by that name names another issuer or
    /// client, or there is none, the bearer is refused before it is sent
    /// anywhere.
    #[tokio::test]
    async fn a_bound_bearer_never_reaches_another_provider() {
        let corp = introspection_idp("alice", &["ops"]).await;
        let mut config = base_config();
        config.permission_profiles.insert(
            "operator".into(),
            PermissionProfileConfig {
                grants: std::collections::HashMap::from([(Resource::Sessions, vec![Verb::Read])]),
                ..PermissionProfileConfig::default()
            },
        );
        config
            .oidc
            .insert("corp".into(), oidc_entry(&corp.uri(), "ops", "operator"));
        let auth = auth_for(&config, &[]);
        let bound = OidcBinding::of(&config.oidc["corp"]);
        let introspections = || async {
            corp.received_requests()
                .await
                .unwrap_or_default()
                .iter()
                .filter(|request| request.url.path() == "/introspect")
                .count()
        };
        auth.authenticate_bound(TransportKind::Wss, "corp-at", "oidc.corp", &bound)
            .await
            .expect("the provider it is bound to verifies it");
        let sent = introspections().await;
        let elsewhere = OidcBinding {
            issuer: "https://elsewhere.example".into(),
            ..bound.clone()
        };
        let other_client = OidcBinding {
            client_id: "another-client".into(),
            ..bound.clone()
        };
        for (case, binding, provider) in [
            ("another issuer", &elsewhere, "oidc.corp"),
            ("another client", &other_client, "oidc.corp"),
            ("no such provider", &bound, "oidc.gone"),
        ] {
            assert!(
                auth.authenticate_bound(TransportKind::Wss, "corp-at", provider, binding)
                    .await
                    .is_err(),
                "{case}: a bound bearer was admitted"
            );
        }
        assert_eq!(introspections().await, sent, "a bound bearer was sent");
    }

    /// Two independent issuers verify side by side, resolve to distinct
    /// canonical principals with their own grant sets, and never accept
    /// each other's tokens. Removing one entry from config and refreshing
    /// policy revokes that issuer's resolution (fail closed) while the
    /// other keeps working: the rollback path is a config edit away.
    #[tokio::test]
    async fn two_idps_coexist_and_config_rollback_revokes_one() {
        let corp = introspection_idp("alice", &["ops"]).await;
        let partner = introspection_idp("bob", &["ext"]).await;

        let mut config = base_config();
        config.permission_profiles.insert(
            "operator".into(),
            PermissionProfileConfig {
                grants: std::collections::HashMap::from([(
                    Resource::Sessions,
                    vec![Verb::Read, Verb::Create],
                )]),
                ..PermissionProfileConfig::default()
            },
        );
        config.permission_profiles.insert(
            "guest".into(),
            PermissionProfileConfig {
                grants: std::collections::HashMap::from([(Resource::Sessions, vec![Verb::Read])]),
                ..PermissionProfileConfig::default()
            },
        );
        config
            .oidc
            .insert("corp".into(), oidc_entry(&corp.uri(), "ops", "operator"));
        config
            .oidc
            .insert("partner".into(), oidc_entry(&partner.uri(), "ext", "guest"));

        let auth = auth_for(&config, &[]);

        // Both issuers verify, to DISTINCT canonical principals.
        let corp_conn = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("corp-at"),
                Some("oidc.corp"),
            )
            .await
            .expect("corp verifies");
        let partner_conn = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("partner-at"),
                Some("oidc.partner"),
            )
            .await
            .expect("partner verifies");
        assert_ne!(
            corp_conn.principal.id, partner_conn.principal.id,
            "issuer+subject keying keeps the principals distinct"
        );
        assert!(corp_conn.grants.permits(Resource::Sessions, Verb::Create));
        assert!(
            !partner_conn
                .grants
                .permits(Resource::Sessions, Verb::Create)
        );
        assert!(partner_conn.grants.permits(Resource::Sessions, Verb::Read));

        // Explicit selection: a corp token presented to the partner
        // provider is that provider's denial, never a cross-check.
        let cross = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("corp-at"),
                Some("oidc.partner"),
            )
            .await
            .expect("the partner IdP answers for tokens sent to it");
        assert_ne!(
            cross.principal.id, corp_conn.principal.id,
            "the partner introspection authority answers with its own subject"
        );

        // Rollback: drop [oidc.partner] from config and refresh. Alias
        // lookup is policy driven, so the dropped alias is no longer a
        // known provider and the connection must authenticate afresh:
        // it fails closed immediately, before any token is examined.
        config.oidc.remove("partner");
        auth.refresh_from_config(&config)
            .expect("dropping an alias is a valid refresh");
        let denied = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("partner-at"),
                Some("oidc.partner"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            denied.code, AUTH_REQUIRED,
            "revoked issuer fails closed: a dropped alias is an unknown provider"
        );
        let still_ok = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("corp-at"),
                Some("oidc.corp"),
            )
            .await
            .expect("the surviving issuer is unaffected");
        assert_eq!(still_ok.principal.id, corp_conn.principal.id);
    }

    /// A trusted config write that removes the resolving profile WHILE an
    /// introspection round trip is in flight must not admit the request with
    /// the pre-await authority. `authenticate` resolves grants against the
    /// state in force after the IdP await, so a profile deleted during the
    /// await fails closed (NotEntitled) rather than admitting a stale grant.
    #[tokio::test]
    async fn policy_removed_during_introspection_await_fails_closed() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        // A bespoke IdP whose introspection response is delayed, giving the
        // test a deterministic window to move the policy under the await.
        let server = MockServer::start().await;
        let issuer = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "introspection_endpoint": format!("{issuer}/introspect"),
            })))
            .mount(&server)
            .await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "active": true,
                        "token_type": "Bearer",
                        "client_id": "daemon-client",
                        "iss": issuer,
                        "sub": "alice",
                        "aud": "zeroclaw",
                        "exp": now + 600,
                        "groups": ["ops"],
                    }))
                    .set_delay(std::time::Duration::from_millis(400)),
            )
            .mount(&server)
            .await;

        let mut config = base_config();
        config.permission_profiles.insert(
            "operator".into(),
            PermissionProfileConfig {
                grants: std::collections::HashMap::from([(
                    Resource::Sessions,
                    vec![Verb::Read, Verb::Create],
                )]),
                ..PermissionProfileConfig::default()
            },
        );
        config
            .oidc
            .insert("corp".into(), oidc_entry(&issuer, "ops", "operator"));

        let auth = std::sync::Arc::new(auth_for(&config, &[]));

        // Baseline: without any concurrent edit the token resolves to the
        // operator grants, proving the fixture verifies at all.
        let baseline = auth
            .authenticate(
                TransportKind::Wss,
                Credential::None,
                Some("corp-at"),
                Some("oidc.corp"),
            )
            .await
            .expect("baseline verifies");
        assert!(baseline.grants.permits(Resource::Sessions, Verb::Create));

        // Now race a policy edit against the delayed introspection: start the
        // handshake, then remove the "ops" -> "operator" mapping mid-await.
        let auth_task = std::sync::Arc::clone(&auth);
        let handshake = zeroclaw_spawn::spawn!(async move {
            auth_task
                .authenticate(
                    TransportKind::Wss,
                    Credential::None,
                    Some("corp-at"),
                    Some("oidc.corp"),
                )
                .await
        });

        // Let the handshake enter the introspection await, then drop the
        // profile mapping and refresh policy before the IdP responds. The
        // "operator" profile still exists (so the refresh is a valid policy),
        // but the "ops" claim value no longer maps to it, so the verified
        // identity is entitled to nothing under the new generation.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        config.oidc.insert(
            "corp".into(),
            oidc_entry(&issuer, "other-group", "operator"),
        );
        auth.refresh_from_config(&config)
            .expect("remapping a claim value is a valid refresh");

        let outcome = handshake.await.expect("handshake task joins");
        // The introspection verified the identity under the pre-await
        // generation, but a new generation was published before it completed.
        // An OIDC binding cannot be reverified inline (the bearer is not
        // retained), so the moved generation fails the handshake closed and
        // the client must initialize again — the request is never admitted on
        // a verification the superseded policy produced. This is a
        // reverification failure (AUTH_REQUIRED), stronger than a mere
        // entitlement denial: the identity is not accepted at all.
        let denied = outcome.expect_err("stale-authority admission must be refused");
        assert_eq!(
            denied.code, AUTH_REQUIRED,
            "an OIDC identity verified under a superseded generation must reinitialize, \
             not be admitted on stale verification"
        );
    }

    /// Companion to the removal race: even when the resolving profile still
    /// exists AND the claim still maps to it under the new generation, an OIDC
    /// handshake whose verification completed under a superseded generation
    /// must NOT be admitted on that stale verification. This isolates the
    /// generation gate from grant resolution — grants would still resolve, so
    /// only the moved-generation reverification requirement can reject it.
    #[tokio::test]
    async fn oidc_verification_under_superseded_generation_reinitializes() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let issuer = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": issuer,
                "introspection_endpoint": format!("{issuer}/introspect"),
            })))
            .mount(&server)
            .await;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({
                        "active": true,
                        "token_type": "Bearer",
                        "client_id": "daemon-client",
                        "iss": issuer,
                        "sub": "alice",
                        "aud": "zeroclaw",
                        "exp": now + 600,
                        "groups": ["ops"],
                    }))
                    .set_delay(std::time::Duration::from_millis(400)),
            )
            .mount(&server)
            .await;

        let mut config = base_config();
        config.permission_profiles.insert(
            "operator".into(),
            PermissionProfileConfig {
                grants: std::collections::HashMap::from([(
                    Resource::Sessions,
                    vec![Verb::Read, Verb::Create],
                )]),
                ..PermissionProfileConfig::default()
            },
        );
        config
            .oidc
            .insert("corp".into(), oidc_entry(&issuer, "ops", "operator"));

        let auth = std::sync::Arc::new(auth_for(&config, &[]));

        let auth_task = std::sync::Arc::clone(&auth);
        let handshake = zeroclaw_spawn::spawn!(async move {
            auth_task
                .authenticate(
                    TransportKind::Wss,
                    Credential::None,
                    Some("corp-at"),
                    Some("oidc.corp"),
                )
                .await
        });

        // Refresh with an IDENTICAL claim mapping mid-await: the "ops" claim
        // still maps to "operator" under the new generation, so grants would
        // resolve. Only the moved-generation reverification requirement can
        // refuse the handshake.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        config
            .oidc
            .insert("corp".into(), oidc_entry(&issuer, "ops", "operator"));
        auth.refresh_from_config(&config)
            .expect("an identical-mapping refresh is a valid generation bump");

        let outcome = handshake.await.expect("handshake task joins");
        let denied = outcome.expect_err("verification under a superseded generation is refused");
        assert_eq!(
            denied.code, AUTH_REQUIRED,
            "a moved generation forces OIDC reinitialize even when the claim still maps"
        );
    }

    // ── Denials: stable reasons, their codes, and their wording ──

    /// Operators group and alert on these identifiers, so renaming, removing,
    /// or adding one has to be a deliberate edit to this list.
    #[test]
    fn denial_reason_identifiers_are_pinned_in_declaration_order() {
        let identifiers: Vec<&str> = RpcDenialReason::iter()
            .map(RpcDenialReason::as_str)
            .collect();
        assert_eq!(
            identifiers,
            [
                "no_credential",
                "bad_credential",
                "token_expired",
                "mfa_required",
                "unknown_provider",
                "not_entitled",
                "alias_not_entitled",
                "misconfigured",
                "not_initialized",
                "revalidation_due",
                "pairing_revoked",
                "policy_generation_moved",
                "local_roster_required",
                "remote_token_required",
                "inproc_token_required",
                "grant_missing",
                "config_path_not_granted",
                "agent_not_entitled",
                "cron_job_agent_not_entitled",
                "session_workspace_not_authorized",
                "fs_listing_not_granted",
                "attachment_source_not_granted",
                "session_environment_retained",
                "session_environment_mismatch",
                "global_stream_scoped",
                "sop_principal_ceiling_required",
                "sop_definition_unreadable",
                "session_not_owned",
                "session_local_capabilities",
                "cron_agent_principal_required",
                "session_transport_ownership_changed",
            ]
        );
        let unique: std::collections::HashSet<&str> = identifiers.iter().copied().collect();
        assert_eq!(
            unique.len(),
            identifiers.len(),
            "identifiers must be unique"
        );
        for identifier in identifiers {
            assert!(
                !identifier.is_empty()
                    && identifier
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_'),
                "{identifier:?} must be lowercase ASCII letters and underscores only"
            );
        }
    }

    /// A provider's outcome is recorded under the spelling the API already
    /// serializes it as, and is refused with the code it had before denials
    /// carried a reason.
    #[test]
    fn credential_denials_keep_the_api_spelling_and_their_codes() {
        let outcomes = [
            (DenyReason::NoCredential, AUTH_REQUIRED),
            (DenyReason::BadCredential, AUTH_REQUIRED),
            (DenyReason::TokenExpired, AUTH_REQUIRED),
            (DenyReason::MfaRequired, AUTH_REQUIRED),
            (DenyReason::UnknownProvider, AUTH_REQUIRED),
            (DenyReason::NotEntitled, FORBIDDEN),
            (DenyReason::AliasNotEntitled, FORBIDDEN),
            (DenyReason::Misconfigured, FORBIDDEN),
        ];
        for (outcome, code) in outcomes {
            let reason = RpcDenialReason::from(outcome);
            assert_eq!(
                serde_json::to_value(outcome).expect("a deny reason serializes"),
                reason.as_str(),
                "{outcome:?} must be recorded under its serialized spelling"
            );
            let denied = AuthDenied::from_deny_reason(outcome);
            assert_eq!(denied.reason(), reason, "{outcome:?}");
            assert_eq!(denied.code, code, "{outcome:?} must keep its code");
        }
        assert_eq!(
            AuthDenied::token_expired(),
            AuthDenied::from_deny_reason(DenyReason::TokenExpired),
            "an expired binding is refused exactly as an expired credential is"
        );
    }

    /// One denial per reason, built through the constructor the daemon uses
    /// for it, with the code a refused client receives written out here
    /// rather than read back from the mapping under test, and the values the
    /// message must name.
    fn sample_denial(reason: RpcDenialReason) -> (AuthDenied, i32, &'static [&'static str]) {
        /// A provider's outcome, refused the way the handshake refuses it.
        fn outcome(deny: DenyReason, code: i32) -> (AuthDenied, i32, &'static [&'static str]) {
            (AuthDenied::from_deny_reason(deny), code, &[])
        }

        // No wildcard arm: a new reason does not compile until it has a case.
        match reason {
            RpcDenialReason::NoCredential => outcome(DenyReason::NoCredential, AUTH_REQUIRED),
            RpcDenialReason::BadCredential => outcome(DenyReason::BadCredential, AUTH_REQUIRED),
            RpcDenialReason::TokenExpired => outcome(DenyReason::TokenExpired, AUTH_REQUIRED),
            RpcDenialReason::MfaRequired => outcome(DenyReason::MfaRequired, AUTH_REQUIRED),
            RpcDenialReason::UnknownProvider => outcome(DenyReason::UnknownProvider, AUTH_REQUIRED),
            RpcDenialReason::NotEntitled => outcome(DenyReason::NotEntitled, FORBIDDEN),
            RpcDenialReason::AliasNotEntitled => outcome(DenyReason::AliasNotEntitled, FORBIDDEN),
            RpcDenialReason::Misconfigured => outcome(DenyReason::Misconfigured, FORBIDDEN),
            RpcDenialReason::NotInitialized => (AuthDenied::not_initialized(), AUTH_REQUIRED, &[]),
            RpcDenialReason::RevalidationDue => {
                (AuthDenied::revalidation_due(), AUTH_REQUIRED, &[])
            }
            RpcDenialReason::PairingRevoked => (AuthDenied::pairing_revoked(), AUTH_REQUIRED, &[]),
            RpcDenialReason::PolicyGenerationMoved => {
                (AuthDenied::policy_generation_moved(), AUTH_REQUIRED, &[])
            }
            RpcDenialReason::LocalRosterRequired => {
                (AuthDenied::local_roster_required(), AUTH_REQUIRED, &[])
            }
            RpcDenialReason::RemoteTokenRequired => {
                (AuthDenied::remote_token_required(), AUTH_REQUIRED, &[])
            }
            RpcDenialReason::InprocTokenRequired => {
                (AuthDenied::inproc_token_required(), AUTH_REQUIRED, &[])
            }
            RpcDenialReason::GrantMissing => (
                AuthDenied::grant_missing(Resource::Config, Verb::Update, "config/set"),
                FORBIDDEN,
                &["config:update", "config/set"],
            ),
            RpcDenialReason::ConfigPathNotGranted => (
                AuthDenied::config_path_not_granted("agents.main.model"),
                FORBIDDEN,
                &["\"agents.main.model\""],
            ),
            RpcDenialReason::AgentNotEntitled => (
                AuthDenied::agent_not_entitled("main"),
                FORBIDDEN,
                &["\"main\""],
            ),
            RpcDenialReason::CronJobAgentNotEntitled => (
                AuthDenied::cron_job_agent_not_entitled("main", "nightly-digest"),
                INVALID_PARAMS,
                &["\"main\"", "\"nightly-digest\""],
            ),
            RpcDenialReason::SessionWorkspaceNotAuthorized => (
                AuthDenied::session_workspace_not_authorized("/srv/workspace", "main"),
                FORBIDDEN,
                &["\"/srv/workspace\"", "\"main\""],
            ),
            RpcDenialReason::FsListingNotGranted => (
                AuthDenied::fs_listing_not_granted("/etc"),
                FORBIDDEN,
                &["\"/etc\""],
            ),
            RpcDenialReason::AttachmentSourceNotGranted => (
                AuthDenied::attachment_source_not_granted("/etc/passwd", "main"),
                FORBIDDEN,
                &["\"/etc/passwd\"", "\"main\""],
            ),
            RpcDenialReason::SessionEnvironmentRetained => {
                (AuthDenied::session_environment_retained(), FORBIDDEN, &[])
            }
            RpcDenialReason::SessionEnvironmentMismatch => {
                (AuthDenied::session_environment_mismatch(), FORBIDDEN, &[])
            }
            RpcDenialReason::GlobalStreamScoped => {
                (AuthDenied::global_stream_scoped(), FORBIDDEN, &[])
            }
            RpcDenialReason::SopPrincipalCeilingRequired => {
                (AuthDenied::sop_principal_ceiling_required(), FORBIDDEN, &[])
            }
            RpcDenialReason::SessionTransportOwnershipChanged => (
                AuthDenied::session_transport_ownership_changed(),
                FORBIDDEN,
                &[],
            ),
            RpcDenialReason::CronAgentPrincipalRequired => {
                (AuthDenied::cron_agent_principal_required(), FORBIDDEN, &[])
            }
            RpcDenialReason::SopDefinitionUnreadable => (
                AuthDenied::sop_definition_unreadable("nightly-report"),
                FORBIDDEN,
                &["\"nightly-report\""],
            ),
            RpcDenialReason::SessionNotOwned => (AuthDenied::session_not_owned(), FORBIDDEN, &[]),
            RpcDenialReason::SessionLocalCapabilities => (
                AuthDenied::session_local_capabilities(),
                SESSION_NOT_OWNED,
                &[],
            ),
        }
    }

    #[test]
    fn every_denial_reason_builds_a_denial_with_its_code_and_a_resolved_message() {
        for reason in RpcDenialReason::iter() {
            let (denied, code, values) = sample_denial(reason);
            assert_eq!(denied.reason(), reason);
            assert_eq!(denied.code, code, "{reason:?} carries the wrong code");
            assert!(
                !denied.message.starts_with('{'),
                "{reason:?} rendered the missing-key sentinel {:?}",
                denied.message
            );
            for value in values {
                assert!(
                    denied.message.contains(value),
                    "{reason:?} message {:?} must name {value}",
                    denied.message
                );
            }
        }
    }

    #[test]
    fn a_newline_or_quote_in_a_value_stays_escaped_in_the_message() {
        let newline = AuthDenied::agent_not_entitled("evil\nline");
        assert!(
            newline.message.contains(r#""evil\nline""#),
            "the newline must be escaped inside the quotes: {:?}",
            newline.message
        );
        assert!(
            !newline.message.contains('\n'),
            "a raw newline would split the message and its audit record: {:?}",
            newline.message
        );

        let quote = AuthDenied::agent_not_entitled(r#"main" or agent "admin"#);
        assert!(
            quote.message.contains(r#""main\" or agent \"admin""#),
            "an embedded quote must not end the quoted value: {:?}",
            quote.message
        );
    }

    /// The catalogue must render what the dispatcher's literals and `format!`
    /// calls produced before they moved into it. Each expected string is that
    /// old code's output for the same sample values, which the constructors
    /// pass already quoted.
    #[test]
    fn english_denial_wording_matches_the_literals_it_replaced() {
        /// A catalogue key, the values it is rendered with, and the exact
        /// text the replaced literal produced for them.
        type WordingCase<'a> = (&'a str, &'a [(&'a str, &'a str)], &'a str);

        let cases: [WordingCase<'_>; 14] = [
            (
                "rpc-auth-grant-missing",
                &[
                    ("resource", "config"),
                    ("verb", "update"),
                    ("method", "config/set"),
                ],
                "Principal is not granted config:update (required by config/set)",
            ),
            (
                "rpc-auth-config-path-not-granted",
                &[("path", "\"agents.main.model\"")],
                "Principal is not granted config write access to \"agents.main.model\"",
            ),
            (
                "rpc-auth-agent-not-entitled",
                &[("agent", "\"main\"")],
                "Principal is not entitled to agent \"main\"",
            ),
            (
                "rpc-auth-cron-job-agent-not-entitled",
                &[("agent", "\"main\""), ("job", "\"nightly-digest\"")],
                "Principal is not entitled to agent \"main\", which owns cron job \
                 \"nightly-digest\"",
            ),
            (
                "rpc-auth-session-workspace-not-authorized",
                &[("workspace", "\"/srv/workspace\""), ("agent", "\"main\"")],
                "Session workspace \"/srv/workspace\" is not an existing directory agent \
                 \"main\" may both read and write; add it to the agent's risk profile \
                 allowed_roots to authorize it",
            ),
            (
                "rpc-auth-fs-listing-not-granted",
                &[("path", "\"/etc\"")],
                "Principal is not granted a listing of \"/etc\": only absolute local paths \
                 that an enabled agent it may use can read can be listed",
            ),
            (
                "rpc-auth-attachment-source-not-granted",
                &[("path", "\"/etc/passwd\""), ("agent", "\"main\"")],
                "Principal is not granted attachment source \"/etc/passwd\": only an absolute \
                 local path that agent \"main\" may read can be attached by path",
            ),
            (
                "rpc-auth-session-environment-retained",
                &[],
                "Session retains a local operator environment; create a new session on this \
                 connection",
            ),
            (
                "rpc-auth-session-environment-mismatch",
                &[],
                "Session environment differs from this connection; create a new session",
            ),
            (
                "rpc-auth-global-stream-scoped",
                &[],
                "Scoped principals cannot read the daemon-wide logs and events: their records \
                 are not attributed to an owning principal, so the log and event streams, the \
                 event history, and the persisted log are limited to administrators and the \
                 shared operator",
            ),
            (
                "rpc-auth-sop-definition-unreadable",
                &[("name", "\"nightly-report\"")],
                "Principal may not replace or delete procedure \"nightly-report\": its \
                 definition cannot be loaded to check which agents it runs as",
            ),
            (
                "rpc-auth-session-not-owned",
                &[],
                "Session not found or not owned by this principal",
            ),
            (
                "rpc-auth-session-local-capabilities",
                &[],
                "Remote caller cannot use this session's local capabilities",
            ),
            (
                "rpc-auth-session-transport-ownership-changed",
                &[],
                "Session transport ownership changed",
            ),
        ];
        for (key, values, expected) in cases {
            assert_eq!(
                crate::i18n::get_english_cli_string_with_args(key, values),
                expected,
                "{key} must keep the English wording of the literal it replaced"
            );
        }
    }

    #[tokio::test]
    async fn the_audit_record_keeps_the_reason_apart_from_the_message() {
        let auth = auth_for(&config_with_roster(4242), &[]);
        let conn = auth
            .authenticate(
                TransportKind::Local,
                Credential::Peercred { uid: 4242 },
                None,
                None,
            )
            .await
            .expect("roster uid authenticates");

        let denied = AuthDenied::agent_not_entitled("main");
        let record = denied.audit_attrs("cost/query", Some(&conn));
        assert_eq!(record["method"], "cost/query");
        assert_eq!(record["reason"], "agent_not_entitled");
        assert_eq!(record["denial_message"], denied.message.as_str());
        assert_eq!(record["code"], FORBIDDEN);
        assert_eq!(record["principal_id"], "user:alice");
        assert_eq!(record["auth_provider"], "peercred");

        let unbound = AuthDenied::not_initialized().audit_attrs("session/list", None);
        assert_eq!(unbound["reason"], "not_initialized");
        assert!(
            unbound["principal_id"].is_null(),
            "an unbound connection has no principal to record"
        );
        assert!(
            unbound["auth_provider"].is_null(),
            "an unbound connection has no provider to record"
        );
    }

    #[tokio::test]
    async fn verify_refreshed_device_access_enforces_binding_subject_entitlement_and_errors() {
        use crate::security::auth_provider::GrantBinding;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zeroclaw_api::principal::PrincipalId;

        let ok_idp = introspection_idp("alice", &["ops"]).await;
        let mut config = base_config();
        config.permission_profiles.insert(
            "operator".into(),
            PermissionProfileConfig {
                grants: std::collections::HashMap::from([(Resource::Sessions, vec![Verb::Read])]),
                ..PermissionProfileConfig::default()
            },
        );
        config
            .oidc
            .insert("corp".into(), oidc_entry(&ok_idp.uri(), "ops", "operator"));
        let auth = auth_for(&config, &[]);

        let expected = GrantBinding {
            alias: "corp".into(),
            issuer: ok_idp.uri(),
            client_id: "daemon".into(),
            principal: PrincipalId::for_oidc(&ok_idp.uri(), "alice"),
        };
        let verified = auth
            .verify_refreshed_device_access("oidc.corp", "fresh-at", &expected)
            .await
            .expect("valid verification succeeds")
            .expect("entitled matching human is accepted");
        assert_eq!(verified.authority_generation, Some(auth.generation()));
        assert!(verified.expires_at.is_some());

        // Wrong subject is a definitive refusal (`Ok(None)`).
        let wrong_sub = GrantBinding {
            principal: PrincipalId::for_oidc(&ok_idp.uri(), "bob"),
            ..expected.clone()
        };
        assert!(
            auth.verify_refreshed_device_access("oidc.corp", "fresh-at", &wrong_sub)
                .await
                .unwrap()
                .is_none(),
            "subject mismatch must return definitive refusal"
        );

        // Repointed / mismatched provider binding is refused without sending the token.
        let wrong_client = GrantBinding {
            client_id: "other-client".into(),
            ..expected.clone()
        };
        assert!(
            auth.verify_refreshed_device_access("oidc.corp", "fresh-at", &wrong_client)
                .await
                .unwrap()
                .is_none(),
            "provider binding mismatch must fail closed"
        );

        // Lost entitlement (no mapped group) is a definitive refusal (`Ok(None)`).
        let unentitled_idp = introspection_idp("alice", &["guests"]).await;
        let mut unentitled_cfg = config.clone();
        unentitled_cfg.oidc.insert(
            "corp".into(),
            oidc_entry(&unentitled_idp.uri(), "ops", "operator"),
        );
        let unentitled_auth = auth_for(&unentitled_cfg, &[]);
        let unentitled_expected = GrantBinding {
            issuer: unentitled_idp.uri(),
            principal: PrincipalId::for_oidc(&unentitled_idp.uri(), "alice"),
            ..expected.clone()
        };
        assert!(
            unentitled_auth
                .verify_refreshed_device_access("oidc.corp", "fresh-at", &unentitled_expected)
                .await
                .unwrap()
                .is_none(),
            "lost entitlement must be a definitive refusal"
        );

        // IdP HTTP 500 during verification is retryable (`Err`), never a definitive refusal.
        let broken_idp = MockServer::start().await;
        let broken_issuer = broken_idp.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/openid-configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "issuer": broken_issuer,
                "introspection_endpoint": format!("{broken_issuer}/introspect"),
            })))
            .mount(&broken_idp)
            .await;
        Mock::given(method("POST"))
            .and(path("/introspect"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&broken_idp)
            .await;
        let mut broken_cfg = config.clone();
        broken_cfg
            .oidc
            .insert("corp".into(), oidc_entry(&broken_issuer, "ops", "operator"));
        let broken_auth = auth_for(&broken_cfg, &[]);
        let broken_expected = GrantBinding {
            issuer: broken_issuer.clone(),
            principal: PrincipalId::for_oidc(&broken_issuer, "alice"),
            ..expected
        };
        assert!(
            broken_auth
                .verify_refreshed_device_access("oidc.corp", "fresh-at", &broken_expected)
                .await
                .is_err(),
            "verification transport failure must return Err so the grant is not deleted"
        );
    }

    #[test]
    fn device_refresh_bootstraps_fresh_ledger_on_startup_and_runtime_opt_in() {
        use crate::security::cert_ledger::{CertLedger, RefreshProviderBinding};

        let binding = RefreshProviderBinding {
            alias: "corp".into(),
            issuer: "https://idp.example".into(),
            client_id: "daemon".into(),
        };

        // Case 1: Opt-in off at startup does NOT create tls/ledger.db.
        let off_dir = tempfile::tempdir().unwrap();
        let mut off_cfg = Config {
            data_dir: off_dir.path().to_path_buf(),
            ..Config::default()
        };
        off_cfg
            .permission_profiles
            .insert("operator".into(), PermissionProfileConfig::default());
        off_cfg.oidc.insert(
            "corp".into(),
            oidc_entry("https://idp.example", "ops", "operator"),
        );
        let off_auth = auth_for(&off_cfg, &[]);
        off_auth.attach_device_refresh(&off_cfg, true).unwrap();
        assert!(
            !off_dir.path().join("tls").join("ledger.db").exists(),
            "disabled device_refresh must not create a fresh ledger"
        );

        // Case 2: Runtime opt-in (`device_refresh: false -> true`) on that same
        // fresh daemon bootstraps the ledger and publishes an unfenced
        // incarnation after finalize, while abort clears the uncommitted row.
        let mut opted_in_cfg = off_cfg.clone();
        opted_in_cfg.oidc.get_mut("corp").unwrap().device_refresh = true;
        let aborted_fence = off_auth
            .prepare_device_refresh_fence(&opted_in_cfg)
            .unwrap()
            .expect("enabling device_refresh fences the new binding");
        let probe = CertLedger::open_existing_for_refresh(&off_cfg.data_dir)
            .unwrap()
            .expect("runtime opt-in creates the ledger before save");
        assert!(
            probe
                .lookup_refresh_provider_binding(&binding)
                .unwrap()
                .is_none(),
            "fenced runtime opt-in must not be active before save finalizes"
        );
        off_auth.abort_device_refresh_fence(aborted_fence).unwrap();
        assert!(
            probe
                .lookup_refresh_provider_binding(&binding)
                .unwrap()
                .is_none(),
            "aborted runtime opt-in must not leave an active binding"
        );

        let committed_fence = off_auth
            .prepare_device_refresh_fence(&opted_in_cfg)
            .unwrap()
            .expect("second opt-in fences the new binding");
        off_auth
            .finalize_device_refresh_fence(committed_fence, &opted_in_cfg)
            .unwrap();
        assert!(
            probe
                .lookup_refresh_provider_binding(&binding)
                .unwrap()
                .is_some(),
            "finalized runtime opt-in must publish a current provider incarnation"
        );

        // Case 3: Fresh daemon starting with `device_refresh = true` and
        // `serve_device_rpc = true` bootstraps the ledger and incarnation
        // before transports start.
        let on_dir = tempfile::tempdir().unwrap();
        let mut on_cfg = opted_in_cfg;
        on_cfg.data_dir = on_dir.path().to_path_buf();
        let on_auth = auth_for(&on_cfg, &[]);
        on_auth.attach_device_refresh(&on_cfg, true).unwrap();
        let on_probe = CertLedger::open_existing_for_refresh(&on_cfg.data_dir)
            .unwrap()
            .expect("startup opt-in must bootstrap the ledger");
        assert!(
            on_probe
                .lookup_refresh_provider_binding(&binding)
                .unwrap()
                .is_some(),
            "startup opt-in must publish a current provider incarnation"
        );
    }
}

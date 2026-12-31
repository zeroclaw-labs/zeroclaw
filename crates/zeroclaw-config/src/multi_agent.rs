//! Multi-agent runtime types: alias newtypes, access-mode enum, peer
//! external entries, and the nested config structs that wire into
//! [`crate::schema::AliasedAgentConfig`] and [`crate::schema::Config`].

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use zeroclaw_macros::Configurable;

crate::define_provider_ref!(AgentAlias, "agents");
crate::define_provider_ref!(PeerGroupName, "peer_groups");
crate::define_provider_ref!(PeerUsername, "channels.peers");

/// A cross-agent filesystem grant from a workspace allowlist entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    /// Read access only. Cross-agent `file_read` is permitted; writes are not.
    Read,
    /// Write access only. Cross-agent `file_write` is permitted; reads are not.
    Write,
    /// Both read and write. The agent can `file_read` and `file_write` against
    /// the target's workspace.
    ReadWrite,
}

/// A cross-agent memory read grant.
///
/// The legacy string form (`"researcher"`) remains an unrestricted grant
/// for that agent. The structured form adds an optional exact-match category
/// allowlist, e.g. `{ agent = "researcher", categories = ["facts"] }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum MemoryGrant {
    /// Backward-compatible unrestricted grant.
    Agent(AgentAlias),
    /// Structured grant with an optional category restriction.
    Scoped {
        agent: AgentAlias,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        categories: Option<Vec<String>>,
    },
}

impl MemoryGrant {
    /// Return the source agent named by this grant.
    #[must_use]
    pub fn agent(&self) -> &AgentAlias {
        match self {
            Self::Agent(agent) | Self::Scoped { agent, .. } => agent,
        }
    }

    /// Return the source agent mutably so alias cascades can preserve the
    /// grant's category scope while renaming references.
    pub fn agent_mut(&mut self) -> &mut AgentAlias {
        match self {
            Self::Agent(agent) | Self::Scoped { agent, .. } => agent,
        }
    }

    /// Return the exact category allowlist, or `None` for unrestricted access.
    #[must_use]
    pub fn categories(&self) -> Option<&[String]> {
        match self {
            Self::Agent(_) => None,
            Self::Scoped { categories, .. } => categories.as_deref(),
        }
    }

    /// Convenience accessor matching the existing alias-reference API.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.agent().as_str()
    }
}

/// Selects the memory backend used by an agent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MemoryBackendKind {
    /// No memory backend. Recall returns empty; stores are no-ops.
    None,
    /// Embedded SQLite (`crates/zeroclaw-memory/src/sqlite.rs`). Default for
    /// new installs because every supported platform can run it without
    /// extra services.
    #[default]
    Sqlite,
    /// PostgreSQL with optional pgvector
    /// (`crates/zeroclaw-memory/src/postgres.rs`, feature `memory-postgres`).
    Postgres,
    /// MariaDB/MySQL (`crates/zeroclaw-memory/src/mariadb.rs`, feature
    /// `memory-mariadb`). Keyword recall only; no embeddings or vector search.
    #[serde(alias = "mysql")]
    Mariadb,
    /// Qdrant vector store (`crates/zeroclaw-memory/src/qdrant.rs`).
    Qdrant,
    /// Markdown files in the agent's workspace
    /// (`crates/zeroclaw-memory/src/markdown.rs`).
    Markdown,
}

/// Per-agent workspace and cross-agent access configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent_workspace"]
#[serde(default)]
pub struct AgentWorkspaceConfig {
    /// Optional explicit workspace path. `None` = derive from
    /// `<install>/agents/<alias>/workspace/`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// Outbound cross-agent workspace allowlist: each entry lets this agent into the named sibling.
    /// The value is the access mode. An empty map adds no sibling grants.
    pub access: BTreeMap<AgentAlias, AccessMode>,
    /// Escape hatch: when `true`, the agent can read or write anywhere
    /// the host filesystem permits. Off by default; flipping this on is
    /// auditable.
    pub unrestricted_filesystem: bool,
    /// Cross-agent memory allowlist. An empty list grants access only to local
    /// memory. Legacy string entries grant all categories; structured entries
    /// can restrict reads to exact category names.
    pub read_memory_from: Vec<MemoryGrant>,
    /// Cross-agent knowledge allowlist. Grants read access to the named
    /// siblings' knowledge-graph rows; an empty list keeps reads scoped
    /// to this agent's own rows. Pre-attribution rows must first be assigned
    /// through `knowledge.legacy_owner_agent` when ownership is ambiguous.
    pub read_knowledge_from: Vec<AgentAlias>,
}

/// Per-agent memory backend selection and its persistence contract.
#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent_memory"]
#[serde(default)]
pub struct AgentMemoryConfig {
    /// The backend kind this agent uses. Defaults to `Sqlite` for new
    /// agents; once an agent has on-disk data the value is locked.
    pub backend: MemoryBackendKind,
    /// Whether recalled memories are injected into this agent's turns as a
    /// `[Memory context]` block. `false` turns the block off for this agent
    /// on every turn origin. The memory tools (`memory_recall`,
    /// `memory_store`, ...), autosave and the workspace `MEMORY.md` are not
    /// affected. Default `true`.
    pub auto_recall: bool,
}

impl Default for AgentMemoryConfig {
    fn default() -> Self {
        Self {
            backend: MemoryBackendKind::default(),
            auto_recall: true,
        }
    }
}

/// Preferred output modality for a peer group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum OutputModality {
    /// Always reply in kind — voice note if user sent voice, text otherwise.
    #[default]
    Mirror,
    /// Always deliver via TTS as a voice note, regardless of input modality.
    /// Applies to proactive messages (cron, announces) as well as replies.
    Voice,
    /// Always deliver as text, even if user sent a voice note.
    Text,
}

/// `[peer_groups.<name>]` — mutual-opt-in peer group on a channel type.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "peer_group"]
#[serde(default)]
pub struct PeerGroupConfig {
    /// Either a channel type (`"telegram"`) or a dotted channel alias
    /// (`"telegram.work"`). A bare type applies to every alias of that
    /// type; a dotted form scopes the group to that single instance.
    pub channel: crate::providers::ChannelRef,
    /// Member agents by alias.
    pub agents: Vec<AgentAlias>,
    /// Non-agent members by channel-native username.
    pub external_peers: Vec<PeerUsername>,
    /// Per-group blocklist; subtracts from the resolved peer set.
    pub ignore: Vec<PeerUsername>,
    /// Preferred output modality for all peers in this group.
    /// Defaults to `mirror` (input-driven). Set to `voice` to have the
    /// agent always reply and deliver proactive messages (cron, announces)
    /// as TTS voice notes on channels that support audio output.
    pub output_modality: OutputModality,
    /// When `true`, members of this peer group are authorized to issue
    /// `/model --agent <model>` on the agent this group is bound to.
    /// Default `false` (deny-by-default). The runtime resolves this live
    /// from `Config::peer_groups` at command-dispatch time via
    /// `Config::channel_agent_scope_admins`; no cache, no per-channel
    /// duplicate sender list.
    #[serde(default)]
    pub admin_for_agent_scope: bool,
    /// When `true`, the `send_via` tool may attach workspace files to an
    /// immediate send addressed to this group's recipient. Default `false`:
    /// file attachments to this group are refused. Attachments also need a
    /// channel that can deliver files, and are capped by `[tools.send_via]`.
    #[serde(default)]
    pub attachments_enabled: bool,
    /// Explicit outbound delivery addresses for external peers, keyed by an
    /// exact `external_peers` entry. `external_peers` stays admission data: a
    /// route never authorizes anyone, and a peer that `ignore` covers is not
    /// routable. Routes apply on channels that identify external peers by
    /// user rather than by a place to post; a channel declares this itself,
    /// and a send on any other channel refuses a route instead of ignoring it.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[nested]
    pub routes: HashMap<String, PeerRouteConfig>,
}

/// `[peer_groups.<name>.routes."<peer>"]` — where messages addressed to one
/// external peer of the group are posted.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "peer_group.routes"]
#[serde(default)]
pub struct PeerRouteConfig {
    /// Destination the operator chose for messages to this peer, in the
    /// channel's own address format (for example a channel or thread ID). The
    /// sender posts directly to it, even outside the channel's listening
    /// filter. Everyone with access to the destination can read routed
    /// messages.
    pub destination: String,
    /// Mention this peer in routed messages and allow only that user to be
    /// pinged; the channel renders the mention. When `false` or unset, routed
    /// messages ping nobody.
    pub mention: bool,
}

impl PeerGroupConfig {
    /// Whether this group's `channel` covers `channel_key`: an exact dotted
    /// alias, or a bare type covering every alias of that type.
    #[must_use]
    pub fn covers_channel(&self, channel_key: &str) -> bool {
        let group_channel = self.channel.as_str();
        if group_channel == channel_key {
            return true;
        }
        !group_channel.contains('.')
            && channel_key
                .split_once('.')
                .is_some_and(|(channel_type, _)| channel_type == group_channel)
    }

    /// This group's route for `peer`, if the route key names one of the
    /// group's `external_peers` (never a wildcard). Ignore lists are applied by
    /// the callers, which know the authorized scope.
    fn route_for(&self, peer: &str) -> Option<ResolvedPeerRoute> {
        let wanted = peer_identity_key(peer);
        if wanted.is_empty() || wanted == "*" {
            return None;
        }
        let listed = self
            .external_peers
            .iter()
            .any(|entry| peer_identity_key(entry.as_str()) == wanted);
        if !listed {
            return None;
        }
        self.routes
            .iter()
            .find(|(key, _)| peer_identity_key(key) == wanted)
            .map(|(key, route)| ResolvedPeerRoute {
                peer: key.trim().to_string(),
                destination: route.destination.trim().to_string(),
                mention: route.mention,
            })
    }
}

/// An external peer's configured route, resolved for one send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPeerRoute {
    /// The peer the route addresses, as written in the route key.
    pub peer: String,
    /// Where the message is posted.
    pub destination: String,
    /// Whether the message mentions the peer.
    pub mention: bool,
}

/// Result of looking up an external peer's route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerRouteLookup {
    /// Exactly one destination applies.
    Routed(ResolvedPeerRoute),
    /// No group in scope routes the peer, or the peer is ignored there.
    Unrouted,
    /// Groups in scope route the peer differently; their names, sorted.
    Conflict(Vec<String>),
}

/// Identity comparison for peer entries: case-insensitive, with surrounding
/// whitespace and a leading `@` removed, as `ignore` matching does.
fn peer_identity_key(entry: &str) -> String {
    entry.trim().trim_start_matches('@').to_lowercase()
}

/// Whether any group in scope covering `channel_key` ignores `peer`, either by
/// name or with an `ignore = ["*"]` wildcard.
fn ignored_in_scope<'a>(
    scope: impl IntoIterator<Item = &'a PeerGroupConfig>,
    channel_key: &str,
    peer: &str,
) -> bool {
    let wanted = peer_identity_key(peer);
    scope
        .into_iter()
        .filter(|group| group.covers_channel(channel_key))
        .flat_map(|group| group.ignore.iter())
        .map(|entry| peer_identity_key(entry.as_str()))
        .any(|entry| entry == "*" || entry == wanted)
}

/// Look up `peer`'s route on `channel_key`.
///
/// `scope` must already be limited to the peer groups the sending agent
/// belongs to: route lookup and conflict checks stay inside that authorized
/// scope. Groups covering the channel by bare type and by dotted alias are both
/// considered, and a peer ignored by any of them is unrouted.
pub fn lookup_peer_route<'a>(
    scope: impl IntoIterator<Item = (&'a str, &'a PeerGroupConfig)> + Clone,
    channel_key: &str,
    peer: &str,
) -> PeerRouteLookup {
    if ignored_in_scope(scope.clone().into_iter().map(|(_, g)| g), channel_key, peer) {
        return PeerRouteLookup::Unrouted;
    }
    let mut found: Vec<(&str, ResolvedPeerRoute)> = scope
        .into_iter()
        .filter(|(_, group)| group.covers_channel(channel_key))
        .filter_map(|(name, group)| group.route_for(peer).map(|route| (name, route)))
        .collect();
    found.sort_by(|a, b| a.0.cmp(b.0));
    let Some((_, first)) = found.first() else {
        return PeerRouteLookup::Unrouted;
    };
    let agrees = found
        .iter()
        .all(|(_, route)| route.destination == first.destination && route.mention == first.mention);
    if agrees {
        PeerRouteLookup::Routed(first.clone())
    } else {
        PeerRouteLookup::Conflict(found.iter().map(|(name, _)| (*name).to_string()).collect())
    }
}

/// External peers of `group` with an eligible route on `channel_key`, sorted
/// (empty unless `group` covers `channel_key`):
/// the route key names one of the group's `external_peers`, and no group in
/// `scope` (the sending agent's groups) ignores the peer on that channel.
pub fn routed_peers_of_group<'a>(
    group: &PeerGroupConfig,
    scope: impl IntoIterator<Item = &'a PeerGroupConfig> + Clone,
    channel_key: &str,
) -> Vec<String> {
    if !group.covers_channel(channel_key) {
        return Vec::new();
    }
    let mut peers: Vec<String> = group
        .routes
        .keys()
        .filter_map(|key| group.route_for(key).map(|route| route.peer))
        .filter(|peer| !ignored_in_scope(scope.clone(), channel_key, peer))
        .collect();
    peers.sort();
    peers.dedup_by(|a, b| peer_identity_key(a) == peer_identity_key(b));
    peers
}

/// Inbound A2A discovery server configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "a2a_server"]
#[serde(default)]
pub struct A2aServerConfig {
    /// Master switch for the inbound A2A surface. Default `false`: no
    /// well-known route, no per-alias cards, no inbound endpoints.
    pub enabled: bool,
    /// Optional advertise-only host override for card endpoint URLs. The
    /// routes always serve on the gateway's own listener; this only changes
    /// the host printed in advertised endpoints when A2A is fronted at a
    /// different address. `None` derives from the gateway host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind: Option<String>,
    /// Optional advertise-only port override, paired with `bind`. `None`
    /// derives from the gateway port. Advertise-only: nothing binds here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Operator-supplied base URL advertised in agent card endpoints.
    pub public_base_url: String,
}

/// A2A section wrapper that leaves room for future sibling configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "a2a"]
#[serde(default)]
pub struct A2aServerSection {
    /// Inbound A2A discovery server (`[a2a.server]`).
    #[nested]
    pub server: A2aServerConfig,
    /// Outbound A2A client (`[a2a.client]`): the agent-to-agent delegation
    /// surface that calls remote A2A peers. Default-closed; opt in via
    /// `[a2a.client] enabled = true`. See the A2ATool RFC.
    #[nested]
    pub client: A2aClientConfig,
}

/// `[a2a.client]` — outbound A2A client (caller role).
///
/// Symmetric counterpart to [`A2aServerConfig`]: the server is the inbound
/// (responder) surface, the client is the outbound (caller) surface that
/// delegates tasks to remote A2A-compliant agents. Default-closed — the
/// four `a2a_*` tools register only when `enabled = true`, so an
/// unconfigured install carries no A2A outbound footprint. Peers are
/// declared statically under `[[a2a.client.peers]]`; DNS auto-discovery is
/// a non-goal (peers are explicitly configured, not auto-discovered).
#[derive(Debug, Clone, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "a2a.client"]
#[serde(default)]
pub struct A2aClientConfig {
    /// Master switch for the outbound A2A client. Default `false`: no
    /// `a2a_*` tools register, no peer connections are attempted.
    pub enabled: bool,
    /// Per-request timeout (seconds) for JSON-RPC calls to a peer, covering
    /// `message/send` blocking waits. A peer that does not return a
    /// terminal/interrupted task state within this window yields a
    /// `ToolResult::err` with no retry. Default 120s.
    #[serde(default = "default_a2a_client_request_timeout_secs")]
    pub request_timeout_secs: u64,
    /// Agent Card cache TTL (seconds). `0` disables caching: every
    /// `a2a_discover` / `a2a_send` re-fetches the peer's card. A positive
    /// value caches the parsed card keyed by peer name to avoid repeated
    /// well-known fetches within the window. Default 300s.
    #[serde(default = "default_a2a_client_card_cache_ttl_secs")]
    pub card_cache_ttl_secs: u64,
    /// Allow peers on private/loopback/link-local hosts. Default `false`
    /// (secure-by-default: A2A is an outbound SSRF surface, same posture as
    /// `http_request`). Set `true` for local/intra-net deployments where a
    /// peer lives on `127.0.0.1` or an RFC1918 segment. Reuses the exact
    /// `helpers::domain_guard` policy `http_request` uses — no duplicated
    /// private-host authority.
    #[serde(default)]
    pub allow_private_hosts: bool,
    /// Explicit allowlist of private hosts a peer may target even when
    /// `allow_private_hosts = false`. Entries are domains, hostnames, or IPs
    /// (with `*.suffix` glob support), normalized via
    /// `helpers::domain_guard::normalize_allowed_domains`. Per-host pinning
    /// without loosening the global private-host posture. Default empty.
    #[serde(default)]
    pub allowed_private_hosts: Vec<String>,
    /// Maximum response body size (bytes) accepted from a peer for a card
    /// fetch, JSON-RPC result, or error. A response exceeding this is
    /// rejected before deserialization so a malicious or compromised peer
    /// cannot exhaust daemon memory with a large or chunked body. `0` means
    /// no limit (not recommended). Default 1MB, mirroring `http_request`.
    #[serde(default = "default_a2a_client_max_response_bytes")]
    pub max_response_bytes: usize,
    /// Declared remote peers (`[[a2a.client.peers]]`). Empty (with
    /// `enabled = true`) registers the tools but every call fails fast
    /// with "unknown peer" — useful for staging the config before peers
    /// are wired.
    #[nested]
    #[natural_key = "name"]
    pub peers: Vec<A2aClientPeerConfig>,
}

fn default_a2a_client_request_timeout_secs() -> u64 {
    120
}

fn default_a2a_client_card_cache_ttl_secs() -> u64 {
    300
}

fn default_a2a_client_max_response_bytes() -> usize {
    1_000_000 // 1MB, mirrors http_request's default_http_max_response_size
}

impl Default for A2aClientConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            request_timeout_secs: default_a2a_client_request_timeout_secs(),
            card_cache_ttl_secs: default_a2a_client_card_cache_ttl_secs(),
            allow_private_hosts: false,
            allowed_private_hosts: Vec::new(),
            max_response_bytes: default_a2a_client_max_response_bytes(),
            peers: Vec::new(),
        }
    }
}

/// `[[a2a.client.peers]]` — one declared remote A2A peer.
///
/// A peer is an A2A server origin (another ZeroClaw install, or any
/// A2A-compliant agent) identified by its base URL. The optional bearer
/// `token` is resolved from an env var when the value is a `${VAR}`
/// placeholder, reusing the same env-interpolation path as
/// `http_request`'s auth secrets. `tags` are operator metadata surfaced
/// by `a2a_discover` for filtering; they are not protocol-level.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "a2a_client_peer"]
#[serde(default)]
pub struct A2aClientPeerConfig {
    /// Globally unique peer name. Used as the `peer` argument to every
    /// `a2a_*` tool; the agent never types a URL.
    pub name: String,
    /// Base URL of the remote A2A server origin, e.g.
    /// `https://team.example.com`. The well-known card path and the
    /// JSON-RPC task path are derived from this.
    pub base_url: String,
    /// Bearer token for the peer. A `${VAR}` value is resolved from the
    /// environment at call time; a literal value is used as-is. Empty
    /// sends no `Authorization` header (public/anonymous peer). Marked
    /// `#[secret]` so config/schema/UI surfaces treat it as write-only
    /// encrypted credential material rather than a readable value (mirrors
    /// `http_request`'s secret posture).
    ///
    /// **Auth extension boundary** (binding RFC condition): bearer is the
    /// MVP's first authentication mode, not the permanent abstraction. This
    /// field is the single canonical peer-credential surface — future OAuth
    /// or mTLS support will extend the peer schema with additional optional
    /// fields (e.g. `oauth_*` / `mtls_*`) or a tagged `auth` enum, without
    /// duplicating credential or policy resolution or requiring a breaking
    /// change to this field. The `resolve_peer_token` path in the client
    /// is the single auth-resolution seam that such an extension would
    /// branch on.
    #[secret]
    #[credential_class = "encrypted_secret"]
    #[cfg_attr(feature = "schema-export", schemars(extend("x-secret" = true)))]
    #[serde(default)]
    pub token: String,
    /// Optional operator tags for `a2a_discover` filtering (e.g.
    /// `["production"]`). Not interpreted by the protocol.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Per-agent A2A publication and exposed-skill configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize, Configurable)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
#[prefix = "agent_a2a"]
#[serde(default)]
pub struct AgentA2aConfig {
    /// Publish this alias as a discoverable A2A agent. Default `false`:
    /// the alias is excluded from the discovery catalog and serves no
    /// per-alias card even when the server is enabled.
    pub published: bool,
    /// Filter selecting which resolved skill ids appear on this alias's
    /// card. Empty = no skills advertised. Entries that do not resolve to
    /// a real skill in the alias's bundles are dropped (the bundles are
    /// canonical; this only selects from them).
    pub exposed_skills: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_memory_auto_recall_defaults_on() {
        assert!(AgentMemoryConfig::default().auto_recall);
        // A table that names only the backend keeps recall on.
        let cfg: AgentMemoryConfig = toml::from_str("backend = \"sqlite\"").unwrap();
        assert!(cfg.auto_recall);
        let cfg: AgentMemoryConfig = toml::from_str("").unwrap();
        assert!(cfg.auto_recall);
    }

    #[test]
    fn agent_memory_auto_recall_can_be_turned_off() {
        let cfg: AgentMemoryConfig = toml::from_str("auto_recall = false").unwrap();
        assert!(!cfg.auto_recall);
        assert_eq!(cfg.backend, MemoryBackendKind::default());
    }

    #[test]
    fn agent_alias_round_trips_through_serde() {
        // TOML's root must be a table; in real usage AgentAlias lives inside
        // structs. Round-tripping through JSON exercises the same serde path
        // as serialization inside a struct.
        let alias = AgentAlias::new("researcher");
        let json = serde_json::to_string(&alias).unwrap();
        assert_eq!(json, "\"researcher\"");
        let back: AgentAlias = serde_json::from_str(&json).unwrap();
        assert_eq!(alias, back);
    }

    #[test]
    fn access_mode_serializes_snake_case() {
        let cases = [
            (AccessMode::Read, "\"read\""),
            (AccessMode::Write, "\"write\""),
            (AccessMode::ReadWrite, "\"read_write\""),
        ];
        for (mode, expected) in cases {
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(json, expected, "mode={mode:?}");
            let back: AccessMode = serde_json::from_str(&json).unwrap();
            assert_eq!(back, mode);
        }
    }

    #[test]
    fn external_peers_round_trip_as_inline_string_array() {
        let toml_input = r#"
external_peers = ["@user_1", "@user_2"]
"#;
        #[derive(Deserialize)]
        struct Wrapper {
            external_peers: Vec<PeerUsername>,
        }
        let parsed: Wrapper = toml::from_str(toml_input).unwrap();
        assert_eq!(parsed.external_peers.len(), 2);
        assert_eq!(parsed.external_peers[0].as_str(), "@user_1");
        assert_eq!(parsed.external_peers[1].as_str(), "@user_2");
    }

    #[test]
    fn alias_newtypes_are_distinct_at_type_level() {
        // Compile-time: AgentAlias and PeerGroupName don't accidentally
        // assign to each other. The cast through `String` is the only path.
        let agent = AgentAlias::new("alpha");
        let group: PeerGroupName = PeerGroupName::new(agent.as_str());
        assert_eq!(agent.as_str(), group.as_str());
    }

    #[test]
    fn memory_backend_kind_serializes_snake_case() {
        let cases = [
            (MemoryBackendKind::None, "\"none\""),
            (MemoryBackendKind::Sqlite, "\"sqlite\""),
            (MemoryBackendKind::Postgres, "\"postgres\""),
            (MemoryBackendKind::Mariadb, "\"mariadb\""),
            (MemoryBackendKind::Qdrant, "\"qdrant\""),
            (MemoryBackendKind::Markdown, "\"markdown\""),
        ];
        for (kind, expected) in cases {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, expected, "backend={kind:?}");
            let back: MemoryBackendKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
        }
    }

    /// The Lucid backend was removed, so `lucid` no longer names a variant
    /// and a config holding it fails to deserialize. Load replaces it with
    /// `sqlite` before deserializing (`migration::RETIRED_VALUES`); without
    /// that, the resilient load would drop the whole `[agents]` section.
    #[test]
    fn memory_backend_kind_no_longer_accepts_lucid() {
        for spelled in ["\"lucid\"", "\"Lucid\""] {
            assert!(
                serde_json::from_str::<MemoryBackendKind>(spelled).is_err(),
                "{spelled}"
            );
        }
        let agent: Result<AgentMemoryConfig, _> = toml::from_str("backend = \"lucid\"\n");
        assert!(agent.is_err(), "{agent:?}");
    }

    #[test]
    fn memory_backend_kind_default_is_sqlite() {
        assert_eq!(MemoryBackendKind::default(), MemoryBackendKind::Sqlite);
    }

    #[test]
    fn memory_backend_kind_accepts_mysql_as_mariadb_alias() {
        let parsed: MemoryBackendKind = serde_json::from_str("\"mysql\"").unwrap();
        assert_eq!(parsed, MemoryBackendKind::Mariadb);
        assert_eq!(
            serde_json::to_string(&parsed).unwrap(),
            "\"mariadb\"",
            "aliases normalize to the canonical backend name"
        );
    }

    #[test]
    fn agent_workspace_config_round_trips_with_access_map() {
        let toml_input = r#"
unrestricted_filesystem = false
read_memory_from = ["beta"]
read_knowledge_from = ["gamma"]

[access]
beta = "read"
gamma = "read_write"
"#;
        let parsed: AgentWorkspaceConfig = toml::from_str(toml_input).unwrap();
        assert_eq!(parsed.path, None);
        assert!(!parsed.unrestricted_filesystem);
        assert_eq!(parsed.read_memory_from.len(), 1);
        assert_eq!(parsed.read_memory_from[0].as_str(), "beta");
        assert_eq!(parsed.read_knowledge_from.len(), 1);
        assert_eq!(parsed.read_knowledge_from[0], "gamma");
        assert_eq!(parsed.access.len(), 2);
        let beta = AgentAlias::new("beta");
        let gamma = AgentAlias::new("gamma");
        assert_eq!(parsed.access.get(&beta), Some(&AccessMode::Read));
        assert_eq!(parsed.access.get(&gamma), Some(&AccessMode::ReadWrite));
    }

    #[test]
    fn agent_workspace_config_default_is_jailed() {
        let cfg = AgentWorkspaceConfig::default();
        assert_eq!(cfg.path, None);
        assert!(cfg.access.is_empty());
        assert!(!cfg.unrestricted_filesystem);
        assert!(cfg.read_memory_from.is_empty());
        assert!(cfg.read_knowledge_from.is_empty());
    }

    #[test]
    fn memory_grant_round_trips_legacy_and_scoped_forms() {
        let parsed: AgentWorkspaceConfig = toml::from_str(
            r#"
read_memory_from = [
  "beta",
  { agent = "gamma" },
  { agent = "delta", categories = ["family", "events"] },
]
"#,
        )
        .unwrap();

        assert_eq!(parsed.read_memory_from[0].as_str(), "beta");
        assert!(parsed.read_memory_from[0].categories().is_none());
        assert_eq!(parsed.read_memory_from[1].as_str(), "gamma");
        assert!(parsed.read_memory_from[1].categories().is_none());
        assert_eq!(parsed.read_memory_from[2].as_str(), "delta");
        assert_eq!(
            parsed.read_memory_from[2].categories(),
            Some(["family".to_string(), "events".to_string()].as_slice())
        );

        let written = toml::to_string(&parsed).unwrap();
        assert!(written.contains("read_memory_from = [\"beta\", { agent = \"gamma\" },"));
        assert!(written.contains("categories = [\"family\", \"events\"]"));
    }

    #[test]
    fn memory_grant_set_prop_preserves_legacy_and_mixed_inputs() {
        let mut config = AgentWorkspaceConfig::default();

        config
            .set_prop("agent_workspace.read_memory_from", "beta, gamma")
            .unwrap();
        assert_eq!(
            config
                .read_memory_from
                .iter()
                .map(MemoryGrant::as_str)
                .collect::<Vec<_>>(),
            vec!["beta", "gamma"]
        );

        config
            .set_prop(
                "agent_workspace.read_memory_from",
                r#"["beta", {"agent":"gamma", "categories":["facts"]}]"#,
            )
            .unwrap();
        assert_eq!(config.read_memory_from.len(), 2);
        assert_eq!(config.read_memory_from[1].as_str(), "gamma");
        assert_eq!(
            config.read_memory_from[1].categories(),
            Some(["facts".to_string()].as_slice())
        );
    }

    #[test]
    fn agent_memory_config_round_trips() {
        let toml_input = r#"backend = "postgres""#;
        let parsed: AgentMemoryConfig = toml::from_str(toml_input).unwrap();
        assert_eq!(parsed.backend, MemoryBackendKind::Postgres);
    }

    #[test]
    fn agent_memory_config_default_is_sqlite() {
        assert_eq!(
            AgentMemoryConfig::default().backend,
            MemoryBackendKind::Sqlite
        );
    }

    #[test]
    fn peer_group_config_round_trips_with_external_peers_and_ignore() {
        let toml_input = r#"
channel = "telegram.prod"
agents = ["alpha", "beta"]
external_peers = ["@user_1", "@user_2"]
ignore = ["@known_spammer"]
"#;
        let parsed: PeerGroupConfig = toml::from_str(toml_input).unwrap();
        assert_eq!(parsed.channel, "telegram.prod");
        assert_eq!(parsed.agents.len(), 2);
        assert_eq!(parsed.agents[0], "alpha");
        assert_eq!(parsed.agents[1], "beta");
        assert_eq!(parsed.external_peers.len(), 2);
        assert_eq!(parsed.external_peers[0].as_str(), "@user_1");
        assert_eq!(parsed.ignore.len(), 1);
        assert_eq!(parsed.ignore[0].as_str(), "@known_spammer");
    }

    #[test]
    fn peer_group_config_default_is_empty() {
        let cfg = PeerGroupConfig::default();
        assert!(cfg.channel.is_empty());
        assert!(cfg.agents.is_empty());
        assert!(cfg.external_peers.is_empty());
        assert!(cfg.ignore.is_empty());
        // Default modality preserves the existing input-driven behavior.
        assert_eq!(cfg.output_modality, OutputModality::Mirror);
    }

    #[test]
    fn output_modality_serializes_snake_case() {
        let cases = [
            (OutputModality::Mirror, "\"mirror\""),
            (OutputModality::Voice, "\"voice\""),
            (OutputModality::Text, "\"text\""),
        ];
        for (modality, expected) in cases {
            let json = serde_json::to_string(&modality).unwrap();
            assert_eq!(json, expected, "modality={modality:?}");
            let back: OutputModality = serde_json::from_str(&json).unwrap();
            assert_eq!(back, modality);
        }
    }

    #[test]
    fn peer_group_output_modality_parses_voice_and_defaults_to_mirror() {
        let with_voice: PeerGroupConfig = toml::from_str(
            r#"
channel = "telegram"
external_peers = ["@alice"]
output_modality = "voice"
"#,
        )
        .unwrap();
        assert_eq!(with_voice.output_modality, OutputModality::Voice);
        assert_eq!(with_voice.external_peers[0].as_str(), "@alice");

        let defaulted: PeerGroupConfig = toml::from_str(r#"channel = "telegram""#).unwrap();
        assert_eq!(defaulted.output_modality, OutputModality::Mirror);
    }

    #[test]
    fn a2a_server_config_default_is_closed_with_no_overrides() {
        let cfg = A2aServerConfig::default();
        assert!(!cfg.enabled);
        assert!(cfg.bind.is_none());
        assert!(cfg.port.is_none());
        assert!(cfg.public_base_url.is_empty());
    }

    #[test]
    fn a2a_server_config_round_trips() {
        let toml_input = r#"
enabled = true
bind = "0.0.0.0"
port = 9000
public_base_url = "https://agents.example.com"
"#;
        let parsed: A2aServerConfig = toml::from_str(toml_input).unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.bind.as_deref(), Some("0.0.0.0"));
        assert_eq!(parsed.port, Some(9000));
        assert_eq!(parsed.public_base_url, "https://agents.example.com");
    }

    #[test]
    fn a2a_client_config_default_is_closed_with_sane_timeouts() {
        let cfg = A2aClientConfig::default();
        assert!(!cfg.enabled);
        // Zero timeout would fire immediately on every call; the defaults
        // must be the documented 120s / 300s, not 0.
        assert_eq!(cfg.request_timeout_secs, 120);
        assert_eq!(cfg.card_cache_ttl_secs, 300);
        assert!(cfg.peers.is_empty());
    }

    #[test]
    fn a2a_client_config_round_trips_with_peers() {
        let toml_input = r#"
enabled = true
request_timeout_secs = 60
card_cache_ttl_secs = 0

[[peers]]
name = "team-deploy"
base_url = "https://team.example.com"
token = "${TEAM_DEPLOY_TOKEN}"
tags = ["production"]

[[peers]]
name = "staging"
base_url = "https://staging.example.com"
"#;
        let parsed: A2aClientConfig = toml::from_str(toml_input).unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.request_timeout_secs, 60);
        assert_eq!(parsed.card_cache_ttl_secs, 0);
        assert_eq!(parsed.peers.len(), 2);
        assert_eq!(parsed.peers[0].name, "team-deploy");
        assert_eq!(parsed.peers[0].base_url, "https://team.example.com");
        assert_eq!(parsed.peers[0].token, "${TEAM_DEPLOY_TOKEN}");
        assert_eq!(parsed.peers[0].tags, vec!["production".to_string()]);
        // Peer with no tags still parses (skip_serializing_if round-trips
        // through default, not through an absent field).
        assert_eq!(parsed.peers[1].name, "staging");
        assert!(parsed.peers[1].tags.is_empty());
    }

    #[test]
    fn a2a_section_carries_client_sibling_alongside_server() {
        // The `a2a` wrapper must host both `server` and `client` as sibling
        // sub-tables without one moving the other.
        let toml_input = r#"
[server]
enabled = true

[client]
enabled = true

[[client.peers]]
name = "peer-a"
base_url = "https://peer-a.example.com"
"#;
        let parsed: A2aServerSection = toml::from_str(toml_input).unwrap();
        assert!(parsed.server.enabled);
        assert!(parsed.client.enabled);
        assert_eq!(parsed.client.peers.len(), 1);
        assert_eq!(parsed.client.peers[0].name, "peer-a");
    }

    #[test]
    fn agent_a2a_config_default_is_unpublished_with_no_skills() {
        let cfg = AgentA2aConfig::default();
        assert!(!cfg.published);
        assert!(cfg.exposed_skills.is_empty());
    }

    #[test]
    fn agent_a2a_config_round_trips_with_exposed_skills_filter() {
        let toml_input = r#"
published = true
exposed_skills = ["research", "summarize"]
"#;
        let parsed: AgentA2aConfig = toml::from_str(toml_input).unwrap();
        assert!(parsed.published);
        assert_eq!(parsed.exposed_skills.len(), 2);
        assert_eq!(parsed.exposed_skills[0], "research");
        assert_eq!(parsed.exposed_skills[1], "summarize");
    }

    fn routed_group(
        channel: &str,
        agent: &str,
        peers: &[&str],
        routes: &[(&str, &str, bool)],
    ) -> PeerGroupConfig {
        PeerGroupConfig {
            channel: channel.into(),
            agents: vec![AgentAlias::new(agent)],
            external_peers: peers.iter().map(|p| PeerUsername::new(*p)).collect(),
            routes: routes
                .iter()
                .map(|(peer, destination, mention)| {
                    (
                        (*peer).to_string(),
                        PeerRouteConfig {
                            destination: (*destination).to_string(),
                            mention: *mention,
                        },
                    )
                })
                .collect(),
            ..PeerGroupConfig::default()
        }
    }

    const PEER: &str = "111111111111111111";
    const OTHER: &str = "222222222222222222";

    #[test]
    fn peer_routes_round_trip_and_are_omitted_when_empty() {
        let toml_input = r#"
channel = "discord.main"
agents = ["assistant"]
external_peers = ["111111111111111111"]

[routes."111111111111111111"]
destination = "333333333333333333"
mention = true
"#;
        let parsed: PeerGroupConfig = toml::from_str(toml_input).unwrap();
        assert_eq!(
            parsed.routes.get(PEER),
            Some(&PeerRouteConfig {
                destination: "333333333333333333".to_string(),
                mention: true,
            })
        );
        let back: PeerGroupConfig = toml::from_str(&toml::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(back.routes, parsed.routes);

        // A group without routes serialises exactly as before the field existed.
        let plain = routed_group("discord.main", "assistant", &[PEER], &[]);
        let serialised = toml::to_string(&plain).unwrap();
        assert!(!serialised.contains("routes"), "{serialised}");
        let mention_default: PeerRouteConfig =
            toml::from_str("destination = \"333333333333333333\"").unwrap();
        assert!(!mention_default.mention, "mention must default to off");
    }

    #[test]
    fn lookup_routes_a_listed_peer_through_a_bare_type_or_dotted_group() {
        for channel in ["discord", "discord.main"] {
            let group = routed_group(channel, "assistant", &[PEER], &[(PEER, " 333 ", true)]);
            let lookup = lookup_peer_route([("bots", &group)], "discord.main", PEER);
            assert_eq!(
                lookup,
                PeerRouteLookup::Routed(ResolvedPeerRoute {
                    peer: PEER.to_string(),
                    destination: "333".to_string(),
                    mention: true,
                }),
                "group channel {channel}"
            );
        }
    }

    #[test]
    fn lookup_ignores_groups_on_other_channels_and_unlisted_route_keys() {
        let elsewhere = routed_group(
            "discord.other",
            "assistant",
            &[PEER],
            &[(PEER, "333", false)],
        );
        assert_eq!(
            lookup_peer_route([("elsewhere", &elsewhere)], "discord.main", PEER),
            PeerRouteLookup::Unrouted
        );
        // A route never admits a peer: its key must be one of the group's
        // external_peers.
        let unlisted = routed_group(
            "discord.main",
            "assistant",
            &[OTHER],
            &[(PEER, "333", false)],
        );
        assert_eq!(
            lookup_peer_route([("unlisted", &unlisted)], "discord.main", PEER),
            PeerRouteLookup::Unrouted
        );
        // A wildcard admission entry is not an address.
        let wildcard = routed_group("discord.main", "assistant", &["*"], &[("*", "333", false)]);
        assert_eq!(
            lookup_peer_route([("wildcard", &wildcard)], "discord.main", "*"),
            PeerRouteLookup::Unrouted
        );
    }

    #[test]
    fn lookup_leaves_an_ignored_peer_unrouted_whichever_group_ignores_it() {
        let routed = routed_group(
            "discord.main",
            "assistant",
            &[PEER],
            &[(PEER, "333", false)],
        );
        let mut ignoring = routed_group("discord", "assistant", &[], &[]);
        ignoring.ignore = vec![PeerUsername::new(format!("@{PEER}"))];
        assert_eq!(
            lookup_peer_route(
                [("routed", &routed), ("ignoring", &ignoring)],
                "discord.main",
                PEER
            ),
            PeerRouteLookup::Unrouted
        );
        let mut ignore_all = routed_group("discord.main", "assistant", &[], &[]);
        ignore_all.ignore = vec![PeerUsername::new("*")];
        assert_eq!(
            lookup_peer_route(
                [("routed", &routed), ("all", &ignore_all)],
                "discord.main",
                PEER
            ),
            PeerRouteLookup::Unrouted
        );
        assert!(routed_peers_of_group(&routed, [&routed, &ignoring], "discord.main").is_empty());
    }

    #[test]
    fn lookup_fails_closed_when_bare_type_and_dotted_groups_disagree() {
        let typed = routed_group("discord", "assistant", &[PEER], &[(PEER, "333", false)]);
        let dotted = routed_group(
            "discord.main",
            "assistant",
            &[PEER],
            &[(PEER, "444", false)],
        );
        assert_eq!(
            lookup_peer_route([("zeta", &typed), ("alpha", &dotted)], "discord.main", PEER),
            PeerRouteLookup::Conflict(vec!["alpha".to_string(), "zeta".to_string()])
        );
        // The same destination with a different mention setting also disagrees.
        let mentioning = routed_group("discord.main", "assistant", &[PEER], &[(PEER, "333", true)]);
        assert!(matches!(
            lookup_peer_route(
                [("typed", &typed), ("mentioning", &mentioning)],
                "discord.main",
                PEER
            ),
            PeerRouteLookup::Conflict(_)
        ));
        // Identical routes in two groups are one route.
        let same = routed_group(
            "discord.main",
            "assistant",
            &[PEER],
            &[(PEER, "333", false)],
        );
        assert!(matches!(
            lookup_peer_route([("typed", &typed), ("same", &same)], "discord.main", PEER),
            PeerRouteLookup::Routed(_)
        ));
    }

    #[test]
    fn routed_peers_of_group_lists_only_eligible_routes() {
        let group = routed_group(
            "discord.main",
            "assistant",
            &[PEER, OTHER],
            &[(PEER, "333", false), ("999999999999999999", "444", false)],
        );
        assert_eq!(
            routed_peers_of_group(&group, [&group], "discord.main"),
            vec![PEER.to_string()]
        );

        // Another of the agent's groups ignoring the peer on the same channel
        // (by bare type here) makes the route ineligible; one on a different
        // channel does not.
        let mut deny = routed_group("discord", "assistant", &[], &[]);
        deny.ignore = vec![PeerUsername::new(PEER)];
        assert!(routed_peers_of_group(&group, [&group, &deny], "discord.main").is_empty());
        deny.channel = "discord.other".into();
        assert_eq!(
            routed_peers_of_group(&group, [&group, &deny], "discord.main"),
            vec![PEER.to_string()]
        );

        // A group's routes only apply on a channel the group covers.
        assert!(routed_peers_of_group(&group, [&group], "discord.other").is_empty());
    }
}

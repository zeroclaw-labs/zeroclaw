//! Encrypted persistence for MCP OAuth grants.
//!
//! Canonical source of truth: the shared auth-profile store
//! (`zeroclaw_providers::auth::profiles`), keyed by the canonical RFC 8707
//! resource and optional `oauth_account` slot so a server rename cannot orphan
//! a grant, a URL change cannot silently reuse one (the audience changed), and
//! different accounts on one endpoint stay independent. Tokens live there and
//! nowhere else — never in `config.toml`, never in logs.

use anyhow::{Context, Result, bail};
use reqwest::Url;
use std::path::Path;
use zeroclaw_providers::auth::profiles::{
    AuthProfile, AuthProfilesStore, REQUIRES_ENCRYPTED_STORAGE, TokenSet, profile_id,
};

use super::resource::CanonicalResource;

/// The `model_provider` namespace for MCP OAuth grants. It shares the store
/// with model-provider profiles but no name space collisions occur: MCP
/// profile names are the fixed `oauth@<hash>` form.
pub const MCP_MODEL_PROVIDER: &str = "mcp";

/// Metadata keys carried on the profile (public values; never tokens).
pub const META_CLIENT_ID: &str = "client_id";
pub const META_ACCOUNT: &str = "account";
pub const META_GRANT_ID: &str = "grant_id";
pub const META_ISSUER: &str = "issuer";
pub const META_RESOURCE: &str = "resource";

#[derive(Debug, thiserror::Error)]
#[error("legacy MCP OAuth grant changed during identity adoption")]
struct LegacyGrantNotCurrent;

/// Local identity of one OAuth grant. The canonical RFC 8707 resource is
/// deliberately kept separate from the optional account slot: the former is
/// sent to authorization servers, while the latter only isolates local tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantKey {
    pub(crate) canonical: CanonicalResource,
    pub(crate) account: Option<String>,
    profile_name: String,
    state_key: String,
}

impl GrantKey {
    pub fn new(canonical: CanonicalResource, account: Option<String>) -> Self {
        let profile_name = canonical.profile_key_for_account(account.as_deref());
        let state_key = match account.as_deref() {
            None => canonical.resource().to_string(),
            Some(account) => format!("{}\0{account}", canonical.resource()),
        };
        Self {
            canonical,
            account,
            profile_name,
            state_key,
        }
    }

    pub fn canonical(&self) -> &CanonicalResource {
        &self.canonical
    }

    pub fn account(&self) -> Option<&str> {
        self.account.as_deref()
    }

    /// Profile name in the shared encrypted auth-profile store. An absent
    /// account retains the original resource-only key byte for byte.
    pub fn profile_name(&self) -> &str {
        &self.profile_name
    }

    /// Live manager and refresh-coordinator key. Unlike the truncated storage
    /// hash, this retains the full canonical resource and account so distinct
    /// resources cannot collide in live state or refresh coordination.
    pub fn state_key(&self) -> &str {
        &self.state_key
    }
}

/// A usable stored authorization: enough to refresh and to attach bearers.
#[derive(Clone)]
pub struct McpAuthorization {
    pub client_id: String,
    pub issuer: Url,
    pub tokens: TokenSet,
    pub grant_id: Option<String>,
}

/// Token material stays out of `Debug` (module contract): identity and
/// expiry are diagnostic, the three token fields are redacted.
impl std::fmt::Debug for McpAuthorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpAuthorization")
            .field("client_id", &self.client_id)
            .field("issuer", &self.issuer)
            .field("expires_at", &self.tokens.expires_at)
            .field("access_token", &"[redacted]")
            .field(
                "refresh_token",
                &self.tokens.refresh_token.as_ref().map(|_| "[redacted]"),
            )
            .field(
                "id_token",
                &self.tokens.id_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// One stable log shape for "the stored profile exists but cannot drive a
/// refresh", so the reason is machine-readable and the human text is fixed.
fn log_profile_unusable(key: &GrantKey, reason: &str) {
    ::zeroclaw_log::record!(
        WARN,
        ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
            .with_outcome(::zeroclaw_log::EventOutcome::Failure)
            .with_attrs(::serde_json::json!({
                "mcp_oauth": "profile-load",
                "resource": key.canonical.resource(),
                "oauth_account": key.account(),
                "reason": reason,
            })),
        "MCP OAuth stored profile is unusable; re-authorizing"
    );
}

fn profile_account_matches(profile: &AuthProfile, key: &GrantKey) -> bool {
    profile.metadata.get(META_ACCOUNT).map(String::as_str) == key.account()
}

/// Profile name for a canonical resource: stable across server renames,
/// different across resource-URL changes (intentional audience separation).
/// `profile_key()` already carries the design §4 `oauth@<16-byte-hex>`
/// shape, so the name is that verbatim and profile ids land as
/// `mcp:oauth@<32hex>` — never a doubled prefix.
pub fn profile_name_for(canonical: &CanonicalResource) -> String {
    canonical.profile_key()
}

/// Reads and writes MCP OAuth grants in the encrypted auth-profile store.
///
/// Construction fails closed when encryption is disabled: `SecretStore`
/// stores plaintext verbatim when `encrypt_secrets` is false, and a
/// long-lived MCP refresh token in a plaintext state file is the exact leak
/// this feature promises not to have. (Provider OAuth profiles accept
/// plaintext by operator choice; MCP OAuth does not offer that choice.)
///
/// That refusal only binds writers this constructor sees, so the requirement
/// travels with each row as [`REQUIRES_ENCRYPTED_STORAGE`] and the shared
/// profile store writes a marked row sealed whatever its own setting is:
/// flipping `secrets.encrypt` off afterwards cannot expose a signed-in grant.
#[derive(Clone)]
pub struct McpTokenStore {
    store: AuthProfilesStore,
    writes_allowed: bool,
    // Inject a failure or concurrent change after inspection, before the locked compare.
    #[cfg(test)]
    pub(super) before_clear: Option<fn(&Path) -> Result<()>>,
}

impl std::fmt::Debug for McpTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // No Debug for the inner store's secret material by design.
        f.debug_struct("McpTokenStore").finish_non_exhaustive()
    }
}

impl McpTokenStore {
    pub fn new(state_dir: &Path, encrypt_secrets: bool) -> Result<Self> {
        if !encrypt_secrets {
            bail!(
                "MCP OAuth requires encrypted secret storage: set `secrets.encrypt = true` \
                 so OAuth tokens for MCP servers are never stored as plaintext"
            );
        }
        Ok(Self {
            store: AuthProfilesStore::new(state_dir, true),
            writes_allowed: true,
            #[cfg(test)]
            before_clear: None,
        })
    }

    /// Open the store for read-only inspection (`status`) or removal (`signout`).
    /// Reading or deleting a previously encrypted grant does not write plaintext
    /// tokens, so this remains usable even when `secrets.encrypt = false`; any
    /// attempt to persist new or rotated tokens through this handle still fails
    /// closed. The inner store always keeps encrypted values sealed while this
    /// administrative handle performs reads, and profile removal preserves all
    /// unrelated rows on disk verbatim.
    pub fn open_for_admin(state_dir: &Path, encrypt_secrets: bool) -> Self {
        Self {
            store: AuthProfilesStore::new(state_dir, true),
            writes_allowed: encrypt_secrets,
            #[cfg(test)]
            before_clear: None,
        }
    }

    pub(crate) fn ensure_writable(&self) -> Result<()> {
        if !self.writes_allowed {
            bail!(
                "MCP OAuth requires encrypted secret storage: set `secrets.encrypt = true` \
                 so OAuth tokens for MCP servers are never stored as plaintext"
            );
        }
        Ok(())
    }

    async fn load_profile(&self, key: &GrantKey) -> Result<Option<AuthProfile>> {
        let id = profile_id(MCP_MODEL_PROVIDER, key.profile_name());
        let data = self
            .store
            .load()
            .await
            .with_context(|| format!("cannot read the auth-profile store for {id}"))?;
        Ok(data.profiles.get(&id).cloned())
    }

    /// Load the stored grant, if any. A profile that is missing the
    /// non-token metadata it needs to be usable (client id, issuer) yields
    /// `Ok(None)`: the flow re-authorizes from scratch, which is the safe
    /// repair for state this version did not write.
    pub async fn load_authorization(
        &self,
        canonical: &CanonicalResource,
    ) -> Result<Option<McpAuthorization>> {
        self.load_authorization_for_key(&GrantKey::new(canonical.clone(), None))
            .await
    }

    /// Load the grant for a resource and optional account slot. The account
    /// metadata is checked as well as the profile id, so a malformed or
    /// manually edited row cannot be used by a different slot.
    pub async fn load_authorization_for_key(
        &self,
        key: &GrantKey,
    ) -> Result<Option<McpAuthorization>> {
        let Some(profile) = self.load_profile(key).await? else {
            return Ok(None);
        };
        if !profile_account_matches(&profile, key) {
            log_profile_unusable(key, "account metadata does not match the requested slot");
            return Ok(None);
        }
        let tokens = match profile.token_set {
            Some(tokens) if !tokens.access_token.is_empty() => tokens,
            _ => {
                log_profile_unusable(key, "no usable token set");
                return Ok(None);
            }
        };
        let client_id = match profile.metadata.get(META_CLIENT_ID) {
            Some(id) if !id.is_empty() => id.clone(),
            _ => {
                log_profile_unusable(key, "missing client_id metadata");
                return Ok(None);
            }
        };
        let issuer = match profile
            .metadata
            .get(META_ISSUER)
            .and_then(|issuer| Url::parse(issuer).ok())
        {
            Some(issuer) => issuer,
            None => {
                log_profile_unusable(key, "unusable issuer metadata");
                return Ok(None);
            }
        };
        let grant_id = profile
            .metadata
            .get(META_GRANT_ID)
            .filter(|id| !id.is_empty())
            .cloned();
        Ok(Some(McpAuthorization {
            client_id,
            issuer,
            tokens,
            grant_id,
        }))
    }

    /// Persist a freshly completed authorization (tokens + client identity)
    /// for this canonical resource, replacing any previous grant.
    pub async fn save_authorization(
        &self,
        canonical: &CanonicalResource,
        client_id: &str,
        issuer: &Url,
        tokens: TokenSet,
    ) -> Result<()> {
        self.save_authorization_with_id(canonical, client_id, issuer, tokens)
            .await
            .map(|_| ())
    }

    /// Persist a freshly completed authorization for one credential slot.
    pub async fn save_authorization_for_key(
        &self,
        key: &GrantKey,
        client_id: &str,
        issuer: &Url,
        tokens: TokenSet,
    ) -> Result<()> {
        self.save_authorization_for_key_with_id(key, client_id, issuer, tokens)
            .await
            .map(|_| ())
    }

    /// Persist a freshly completed authorization and return the stable id of
    /// this sign-in. Token rotation keeps that id; a replacement sign-in gets a
    /// new one, even when issuer and client id are unchanged.
    pub(crate) async fn save_authorization_with_id(
        &self,
        canonical: &CanonicalResource,
        client_id: &str,
        issuer: &Url,
        tokens: TokenSet,
    ) -> Result<String> {
        self.save_authorization_for_key_with_id(
            &GrantKey::new(canonical.clone(), None),
            client_id,
            issuer,
            tokens,
        )
        .await
    }

    /// Persist a freshly completed authorization for one credential slot and
    /// return the stable id of this sign-in.
    pub(crate) async fn save_authorization_for_key_with_id(
        &self,
        key: &GrantKey,
        client_id: &str,
        issuer: &Url,
        tokens: TokenSet,
    ) -> Result<String> {
        self.ensure_writable()?;
        let canonical = key.canonical();
        let grant_id = uuid::Uuid::new_v4().to_string();
        let mut profile = AuthProfile::new_oauth(MCP_MODEL_PROVIDER, key.profile_name(), tokens);
        profile
            .metadata
            .insert(META_CLIENT_ID.to_string(), client_id.to_string());
        profile
            .metadata
            .insert(META_GRANT_ID.to_string(), grant_id.clone());
        profile
            .metadata
            .insert(META_ISSUER.to_string(), issuer.as_str().to_string());
        profile
            .metadata
            .insert(META_RESOURCE.to_string(), canonical.resource().to_string());
        if let Some(account) = key.account() {
            profile
                .metadata
                .insert(META_ACCOUNT.to_string(), account.to_string());
        }
        // The refusal above only binds writers this constructor sees. Grants
        // live in the profile store every other credential writes to, so the
        // requirement travels with the row: a provider token pasted, or a
        // different sign-in logged out, while `secrets.encrypt = false`
        // re-saves this whole file, and a marked row is written sealed by that
        // writer too instead of being dropped into plaintext.
        profile
            .metadata
            .insert(REQUIRES_ENCRYPTED_STORAGE.to_string(), "true".to_string());
        self.store
            .upsert_profile(profile, false)
            .await
            .with_context(|| {
                format!(
                    "cannot store the MCP OAuth grant for {}",
                    canonical.resource()
                )
            })?;
        Ok(grant_id)
    }

    /// Give a pre-`grant_id` row a stable identity without changing its tokens.
    /// Both token values must still match the live legacy grant, and the issuer,
    /// client, and account must match as well. A replacement sign-in therefore
    /// cannot be adopted accidentally. If another writer already adopted an id,
    /// this returns `Ok(None)` so the caller can reload that grant rather than
    /// replacing its identity.
    ///
    /// `Ok(None)` means the stored row is no longer the expected legacy grant.
    /// I/O failures remain errors so the caller can retry before spending the
    /// refresh token.
    pub(crate) async fn adopt_legacy_grant_id_for_key(
        &self,
        key: &GrantKey,
        client_id: &str,
        issuer: &Url,
        expected_access_token: &str,
        expected_refresh_token: Option<&str>,
    ) -> Result<Option<String>> {
        self.ensure_writable()?;
        let id = profile_id(MCP_MODEL_PROVIDER, key.profile_name());
        let canonical = key.canonical();
        let issuer = issuer.as_str();
        let mut adopted = None;
        let result = self
            .store
            .update_profile(&id, |profile| {
                let same_party = profile
                    .metadata
                    .get(META_ISSUER)
                    .is_some_and(|stored| stored == issuer)
                    && profile
                        .metadata
                        .get(META_CLIENT_ID)
                        .is_some_and(|stored| stored == client_id)
                    && profile_account_matches(profile, key);
                let tokens_match = profile.token_set.as_ref().is_some_and(|stored| {
                    stored.access_token == expected_access_token
                        && stored.refresh_token.as_deref() == expected_refresh_token
                });
                if !same_party || !tokens_match {
                    return Err(LegacyGrantNotCurrent.into());
                }
                if profile
                    .metadata
                    .get(META_GRANT_ID)
                    .is_some_and(|id| !id.is_empty())
                {
                    // Another writer already gave this row an identity. Do not
                    // rewrite it or confuse a replacement with the legacy grant;
                    // the caller must reload the stored grant instead.
                    return Err(LegacyGrantNotCurrent.into());
                }
                let grant_id = uuid::Uuid::new_v4().to_string();
                profile
                    .metadata
                    .insert(META_GRANT_ID.to_string(), grant_id.clone());
                adopted = Some(grant_id);
                Ok(())
            })
            .await;
        match result {
            Ok(_) => Ok(adopted),
            Err(err) if err.downcast_ref::<LegacyGrantNotCurrent>().is_some() => Ok(adopted),
            Err(err) => Err(err).with_context(|| {
                format!(
                    "cannot adopt a stable identity for the MCP OAuth grant at {}",
                    canonical.resource()
                )
            }),
        }
    }

    /// Rotate the stored tokens of `canonical`'s grant, but only while the
    /// profile on disk still belongs to the grant this exchange refreshed.
    /// New grants carry a stable `grant_id`, which survives token rotation and
    /// distinguishes a replacement sign-in even when issuer, client id, or the
    /// access token happens to be unchanged. Legacy grants without an id use
    /// `expected_access_token` as the fallback identity. The documented operator
    /// flow allows `zeroclaw mcp signin` from ANOTHER process while this daemon
    /// runs, including with the same configured `oauth_client_id` and issuer:
    /// if that sign-in replaced the stored grant during our token round-trip,
    /// writing our rotated tokens back would overwrite the newer account with
    /// the old one. The check runs inside the store's own profile lock, and a
    /// replacement sign-in's tokens are left untouched. A vanished profile fails closed
    /// rather than leaving a half-populated write behind, and the return value
    /// says whether the write landed.
    pub async fn save_refreshed_tokens(
        &self,
        canonical: &CanonicalResource,
        tokens: TokenSet,
        minted_by_client_id: &str,
        minted_by_issuer: &Url,
        expected_grant_id: Option<&str>,
        expected_access_token: &str,
    ) -> Result<bool> {
        self.save_refreshed_tokens_for_key(
            &GrantKey::new(canonical.clone(), None),
            tokens,
            minted_by_client_id,
            minted_by_issuer,
            expected_grant_id,
            expected_access_token,
        )
        .await
    }

    /// Rotate one credential slot's stored tokens, preserving the ownership
    /// checks of the resource-only variant.
    pub async fn save_refreshed_tokens_for_key(
        &self,
        key: &GrantKey,
        tokens: TokenSet,
        minted_by_client_id: &str,
        minted_by_issuer: &Url,
        expected_grant_id: Option<&str>,
        expected_access_token: &str,
    ) -> Result<bool> {
        self.ensure_writable()?;
        let canonical = key.canonical();
        let id = profile_id(MCP_MODEL_PROVIDER, key.profile_name());
        let issuer = minted_by_issuer.as_str();
        let mut applied = false;
        self.store
            .update_profile(&id, |profile| {
                let same_party = profile
                    .metadata
                    .get(META_ISSUER)
                    .is_some_and(|stored| stored == issuer)
                    && profile
                        .metadata
                        .get(META_CLIENT_ID)
                        .is_some_and(|stored| stored == minted_by_client_id)
                    && profile_account_matches(profile, key);
                if !same_party {
                    return Ok(());
                }
                let stored_grant_id = profile
                    .metadata
                    .get(META_GRANT_ID)
                    .filter(|id| !id.is_empty())
                    .map(String::as_str);
                let same_grant = match expected_grant_id {
                    Some(expected) => stored_grant_id == Some(expected),
                    // Legacy callers and pre-id live grants have no stronger
                    // identity available than the carried access token. A row
                    // that already has an id is a different grant generation,
                    // even when its access token happens to match.
                    None => {
                        stored_grant_id.is_none()
                            && profile
                                .token_set
                                .as_ref()
                                .is_some_and(|stored| stored.access_token == expected_access_token)
                    }
                };
                if !same_grant {
                    return Ok(());
                }
                // RFC 6749 §6 (the norm: an omitted `refresh_token` on refresh means
                // the old one stands) + S2-2: an absent (or normalized-
                // empty, see tokens.rs) refresh_token in a refresh response
                // means "the old one stands". Overwriting it with `None`
                // would strand the grant at the browser flow.
                let refresh_token = tokens.refresh_token.clone().or_else(|| {
                    profile
                        .token_set
                        .as_ref()
                        .and_then(|t| t.refresh_token.clone())
                });
                profile.token_set = Some(TokenSet {
                    refresh_token,
                    ..tokens.clone()
                });
                applied = true;
                Ok(())
            })
            .await
            .with_context(|| {
                format!(
                    "cannot rotate the MCP OAuth tokens for {}",
                    canonical.resource()
                )
            })?;
        Ok(applied)
    }

    /// Remove `canonical`'s stored grant, but only while it still holds the
    /// access token the caller proved spent (`dead_access`). This is the
    /// removal half of the ownership rule `save_refreshed_tokens` applies to
    /// writes: the compare and the removal share one lock acquisition, so a
    /// sign-in another process committed between the caller's inspection and
    /// this call is never deleted, and the next verdict cannot lose a
    /// credential it never disproved. Returns whether the profile was
    /// removed; a vanished profile and a profile belonging to someone else
    /// both report `false`.
    pub async fn clear_if_access_matches(
        &self,
        canonical: &CanonicalResource,
        dead_access: &str,
    ) -> Result<bool> {
        self.clear_if_access_matches_for_key(&GrantKey::new(canonical.clone(), None), dead_access)
            .await
    }

    /// Remove one credential slot only while it still holds the spent token.
    pub async fn clear_if_access_matches_for_key(
        &self,
        key: &GrantKey,
        dead_access: &str,
    ) -> Result<bool> {
        let canonical = key.canonical();
        let id = profile_id(MCP_MODEL_PROVIDER, key.profile_name());
        #[cfg(test)]
        if let Some(before_clear) = self.before_clear {
            before_clear(self.store.path())?;
        }
        self.store
            .remove_profile_if(&id, |profile| {
                profile_account_matches(profile, key)
                    && profile
                        .token_set
                        .as_ref()
                        .is_some_and(|tokens| tokens.access_token == dead_access)
            })
            .await
            .with_context(|| {
                format!(
                    "cannot clear the MCP OAuth grant for {}",
                    canonical.resource()
                )
            })
    }
    /// Remove `canonical`'s stored grant whoever holds it. This is the
    /// operator-intent removal (`zeroclaw mcp signout`): unlike
    /// [`Self::clear_if_access_matches`] it promises nothing about which
    /// credential was disproved, it carries the request that this sign-in
    /// should stop existing, so it removes the row unconditionally and
    /// reports whether a grant was there to remove.
    pub async fn remove_authorization(&self, canonical: &CanonicalResource) -> Result<bool> {
        self.remove_authorization_for_key(&GrantKey::new(canonical.clone(), None))
            .await
    }

    /// Remove the grant belonging to one credential slot.
    pub async fn remove_authorization_for_key(&self, key: &GrantKey) -> Result<bool> {
        let canonical = key.canonical();
        let id = profile_id(MCP_MODEL_PROVIDER, key.profile_name());
        self.store.remove_profile(&id).await.with_context(|| {
            format!(
                "cannot remove the MCP OAuth grant for {}",
                canonical.resource()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn canonical(raw: &str) -> CanonicalResource {
        CanonicalResource::from_configured(&Url::parse(raw).expect("url")).expect("canonical")
    }

    fn tokens(access: &str) -> TokenSet {
        TokenSet {
            dpop_private_key_pkcs8: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            access_token: access.to_string(),
            refresh_token: Some(format!("refresh-{access}")),
            id_token: None,
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            token_type: Some("Bearer".to_string()),
            scope: None,
        }
    }

    #[test]
    fn construction_fails_closed_without_encryption() {
        let tmp = TempDir::new().expect("tmp");
        let err = McpTokenStore::new(tmp.path(), false).expect_err("must fail closed");
        assert!(err.to_string().contains("secrets.encrypt"), "got: {err}");
        // The message is actionable and mentions no token material.
    }

    #[tokio::test]
    async fn a_token_that_mimics_a_storage_instruction_is_still_sealed() {
        // The authorization server controls these strings. One that spells
        // itself `op://vault/item/field` must not be stored as a live
        // 1Password reference (its resolution would leak a local secret to
        // the AS at first use), and `enc2:not-hex` must not corrupt every
        // later read of the shared profile file.
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let tokens = TokenSet {
            dpop_private_key_pkcs8: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            access_token: "op://vault/item/field".to_string(),
            refresh_token: Some("enc2:not-hex".to_string()),
            id_token: None,
            expires_at: Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            token_type: Some("Bearer".to_string()),
            scope: None,
        };
        store
            .save_authorization(
                &canonical,
                "client-abc",
                &Url::parse("https://auth.example.com").expect("url"),
                tokens,
            )
            .await
            .expect("save");

        let raw = std::fs::read_to_string(tmp.path().join("auth-profiles.json")).expect("raw");
        assert!(
            !raw.contains("op://vault/item/field"),
            "the op:// shape must not survive as a live reference"
        );
        assert!(
            !raw.contains("enc2:not-hex"),
            "the fake enc2: payload must not survive as a live prefix"
        );
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.tokens.access_token, "op://vault/item/field");
        assert_eq!(
            loaded.tokens.refresh_token.as_deref(),
            Some("enc2:not-hex"),
            "both values must round-trip as the opaque tokens the AS issued"
        );
    }

    #[tokio::test]
    async fn rotation_keeps_stored_refresh_token_when_response_omits_it() {
        // S2-2 / RFC 8252 §4.1.3: an omitted refresh_token in a refresh
        // response means "the old one stands" — overwriting the profile
        // with None would strand the grant at the next browser flow.
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let grant_id = store
            .save_authorization_with_id(
                &canonical,
                "client-abc",
                &Url::parse("https://auth.example.com").expect("url"),
                tokens("at-1"),
            )
            .await
            .expect("seed");

        let mut rotated = tokens("at-2");
        rotated.refresh_token = None;
        store
            .save_refreshed_tokens(
                &canonical,
                rotated,
                "client-abc",
                &Url::parse("https://auth.example.com").expect("url"),
                Some(&grant_id),
                "at-1",
            )
            .await
            .expect("rotate without new refresh token");
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.tokens.access_token, "at-2");
        assert_eq!(
            loaded.tokens.refresh_token.as_deref(),
            Some("refresh-at-1"),
            "omitted refresh_token must keep the stored one"
        );

        // A rotated refresh token replaces it, of course.
        store
            .save_refreshed_tokens(
                &canonical,
                tokens("at-3"),
                "client-abc",
                &Url::parse("https://auth.example.com").expect("url"),
                Some(&grant_id),
                "at-2",
            )
            .await
            .expect("rotate with new refresh token");
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(
            loaded.tokens.refresh_token.as_deref(),
            Some("refresh-at-3"),
            "present refresh_token must replace the old one"
        );
    }

    #[tokio::test]
    async fn round_trip_keeps_tokens_encrypted_on_disk() {
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        assert!(
            store
                .load_authorization(&canonical)
                .await
                .expect("load")
                .is_none()
        );

        store
            .save_authorization(
                &canonical,
                "client-abc",
                &Url::parse("https://auth.example.com").expect("url"),
                tokens("fresh-access"),
            )
            .await
            .expect("save");

        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.client_id, "client-abc");
        assert_eq!(loaded.issuer.as_str(), "https://auth.example.com/");
        assert_eq!(loaded.tokens.access_token, "fresh-access");

        let raw = tokio::fs::read_to_string(store.store.path())
            .await
            .expect("read raw profiles");
        assert!(raw.contains("enc2:"), "tokens must be encrypted on disk");
        assert!(
            !raw.contains("fresh-access") && !raw.contains("refresh-fresh-access"),
            "plaintext token material on disk"
        );
        // Public metadata may appear unencrypted and must be harmless.
        assert!(raw.contains("client-abc"));
    }

    #[test]
    fn profile_name_is_the_frozen_oauth_hash_shape() {
        let canonical = canonical("https://mcp.example.com/mcp");
        let name = profile_name_for(&canonical);
        let (prefix, hash) = name.split_once('@').expect("oauth@ prefix");
        assert_eq!(prefix, "oauth");
        assert_eq!(hash.len(), 32, "16-byte hash as hex: {name}");
        assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!name.contains("oauth@oauth@"), "doubled prefix: {name}");
    }

    #[tokio::test]
    async fn debug_output_redacts_token_material() {
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        store
            .save_authorization(
                &canonical,
                "cid",
                &Url::parse("https://auth.example.com").expect("url"),
                tokens("topsecret-access"),
            )
            .await
            .expect("save");
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        let shown = format!("{loaded:?}");
        assert!(
            !shown.contains("topsecret-access"),
            "Debug leaked the access token: {shown}"
        );
        assert!(
            !shown.contains("refresh-topsecret-access"),
            "Debug leaked the refresh token"
        );
        assert!(shown.contains("cid"), "identity must remain diagnostic");
    }

    #[tokio::test]
    async fn identity_tracks_the_canonical_resource_not_the_url_shape() {
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let a = canonical("https://mcp.example.com/mcp");
        let same = canonical("https://mcp.example.com/mcp/"); // trailing slash folds
        let other = canonical("https://mcp.example.com/v2/mcp");

        store
            .save_authorization(
                &a,
                "cid",
                &Url::parse("https://auth.example.com").expect("url"),
                tokens("one"),
            )
            .await
            .expect("save");

        assert!(
            store
                .load_authorization(&same)
                .await
                .expect("load")
                .is_some(),
            "the canonicalized alias must find the same grant"
        );
        assert!(
            store
                .load_authorization(&other)
                .await
                .expect("load")
                .is_none(),
            "a different canonical resource must not see this grant"
        );
    }

    #[tokio::test]
    async fn refresh_rotation_keeps_identity_and_replaces_tokens() {
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let grant_id = store
            .save_authorization_with_id(
                &canonical,
                "cid",
                &Url::parse("https://auth.example.com").expect("url"),
                tokens("old"),
            )
            .await
            .expect("save");

        store
            .save_refreshed_tokens(
                &canonical,
                tokens("rotated"),
                "cid",
                &Url::parse("https://auth.example.com").expect("url"),
                Some(&grant_id),
                "old",
            )
            .await
            .expect("rotate");

        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.tokens.access_token, "rotated");
        assert_eq!(loaded.client_id, "cid");

        // The rotation edited the row it loaded, so the storage promise the
        // sign-in made travels with it.
        let rows = AuthProfilesStore::new(tmp.path(), true)
            .load()
            .await
            .expect("profiles");
        let row = rows
            .profiles
            .get(&profile_id(
                MCP_MODEL_PROVIDER,
                &profile_name_for(&canonical),
            ))
            .expect("the MCP row");
        assert_eq!(
            row.metadata
                .get(REQUIRES_ENCRYPTED_STORAGE)
                .map(String::as_str),
            Some("true"),
            "a rotation must keep the storage requirement the sign-in declared"
        );

        // Rotating onto a vanished profile fails closed.
        assert!(
            store
                .clear_if_access_matches(&canonical, "rotated")
                .await
                .expect("clear"),
            "the profile still holding the spent token must be removed"
        );
        store
            .save_refreshed_tokens(
                &canonical,
                tokens("nowhere"),
                "cid",
                &Url::parse("https://auth.example.com").expect("url"),
                Some(&grant_id),
                "rotated",
            )
            .await
            .expect_err("must fail closed");
    }

    #[tokio::test]
    async fn a_rotation_never_rewrites_another_sign_ins_profile() {
        // The daemon holds issuer A's grant and rotates it while the
        // documented operator flow replaces this resource's sign-in with one
        // from issuer B. Writing A's tokens into B's profile would pair B's
        // `issuer` and `client_id` with tokens B never minted, and the next
        // restart would redeem a foreign refresh token at B's endpoint.
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let issuer_a = Url::parse("https://auth-a.example").expect("url");
        let issuer_b = Url::parse("https://auth-b.example").expect("url");
        store
            .save_authorization(&canonical, "cid-a", &issuer_a, tokens("at-a"))
            .await
            .expect("seed A");
        store
            .save_authorization(&canonical, "cid-b", &issuer_b, tokens("at-b"))
            .await
            .expect("operator signs in at B");
        store
            .store
            .update_profile(
                &profile_id(MCP_MODEL_PROVIDER, &profile_name_for(&canonical)),
                |profile| {
                    profile.metadata.remove(META_GRANT_ID);
                    Ok(())
                },
            )
            .await
            .expect("make the replacement a legacy row");

        let applied = store
            .save_refreshed_tokens(
                &canonical,
                tokens("at-a2"),
                "cid-a",
                &issuer_a,
                None,
                "at-a",
            )
            .await
            .expect("rotate A");
        assert!(
            !applied,
            "a profile another sign-in owns must not absorb our rotation"
        );
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(
            loaded.tokens.access_token, "at-b",
            "the replacement sign-in must survive untouched"
        );

        // The replacement's own rotation still lands.
        let applied = store
            .save_refreshed_tokens(
                &canonical,
                tokens("at-b2"),
                "cid-b",
                &issuer_b,
                None,
                "at-b",
            )
            .await
            .expect("rotate B");
        assert!(applied, "our own party's profile must still rotate");
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.tokens.access_token, "at-b2");
        assert_eq!(loaded.client_id, "cid-b");
    }

    #[tokio::test]
    async fn a_rotation_never_rewrites_a_replacement_signin_with_the_same_client_and_issuer() {
        // A concurrent `zeroclaw mcp signin` can replace the account while
        // keeping the same configured oauth_client_id and issuer. The refresh
        // must still be refused when its stable grant id is no longer on disk,
        // rather than overwriting the newer sign-in.
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let issuer = Url::parse("https://auth.example").expect("url");
        let grant_a = store
            .save_authorization_with_id(&canonical, "static-cid", &issuer, tokens("at-account-a"))
            .await
            .expect("seed account A");
        let grant_b = store
            .save_authorization_with_id(&canonical, "static-cid", &issuer, tokens("at-account-b"))
            .await
            .expect("operator signs in as account B");
        assert_ne!(grant_a.as_str(), grant_b.as_str());

        let applied = store
            .save_refreshed_tokens(
                &canonical,
                tokens("at-account-a2"),
                "static-cid",
                &issuer,
                Some(&grant_a),
                "at-account-a",
            )
            .await
            .expect("rotate account A");
        assert!(
            !applied,
            "refreshing the displaced account must not overwrite the newer sign-in"
        );
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.tokens.access_token, "at-account-b");

        let applied = store
            .save_refreshed_tokens(
                &canonical,
                tokens("at-account-b2"),
                "static-cid",
                &issuer,
                Some(&grant_b),
                "at-account-b",
            )
            .await
            .expect("rotate account B");
        assert!(
            applied,
            "rotating the current stored grant must still succeed"
        );
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.tokens.access_token, "at-account-b2");
    }

    #[tokio::test]
    async fn legacy_identity_adoption_requires_both_current_tokens() {
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let issuer = Url::parse("https://auth.example").expect("url");
        store
            .save_authorization(&canonical, "cid", &issuer, tokens("at-old"))
            .await
            .expect("seed legacy grant");
        store
            .store
            .update_profile(
                &profile_id(MCP_MODEL_PROVIDER, &profile_name_for(&canonical)),
                |profile| {
                    profile.metadata.remove(META_GRANT_ID);
                    Ok(())
                },
            )
            .await
            .expect("make a pre-grant-id row");

        // A replacement with the same access token but a different refresh
        // token must not be adopted as the legacy grant.
        let mut replacement = tokens("at-old");
        replacement.refresh_token = Some("refresh-replacement".to_string());
        let replacement_id = store
            .save_authorization_with_id(&canonical, "cid", &issuer, replacement)
            .await
            .expect("seed replacement");
        let adopted = store
            .adopt_legacy_grant_id_for_key(
                &GrantKey::new(canonical.clone(), None),
                "cid",
                &issuer,
                "at-old",
                Some("refresh-at-old"),
            )
            .await
            .expect("adoption verdict");
        assert!(adopted.is_none());
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load replacement")
            .expect("replacement present");
        assert_eq!(loaded.tokens.access_token, "at-old");
        assert_eq!(
            loaded.tokens.refresh_token.as_deref(),
            Some("refresh-replacement")
        );
        assert_eq!(loaded.grant_id.as_deref(), Some(replacement_id.as_str()));
    }

    #[tokio::test]
    async fn rotation_with_the_same_grant_id_can_repair_a_stale_disk_copy() {
        // A failed disk write leaves the previous token set on disk while the
        // live grant has already rotated. The stable grant id still identifies
        // that same grant, so a later refresh can repair the stale copy instead
        // of being mistaken for a replacement sign-in.
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let issuer = Url::parse("https://auth.example").expect("url");
        let grant_id = store
            .save_authorization_with_id(&canonical, "cid", &issuer, tokens("at-old"))
            .await
            .expect("seed grant");

        let applied = store
            .save_refreshed_tokens(
                &canonical,
                tokens("at-new"),
                "cid",
                &issuer,
                Some(&grant_id),
                "at-new",
            )
            .await
            .expect("repair stale grant");
        assert!(applied, "the same grant id must authorize the repair");
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("present");
        assert_eq!(loaded.tokens.access_token, "at-new");
    }

    #[tokio::test]
    async fn a_spent_verdict_removes_only_the_profile_it_disproved() {
        // The removal half of the ownership rule. The compare and the
        // removal run under one lock acquisition, so a sign-in that landed
        // while this process was proving its own token dead is never
        // deleted, and an owned profile is deleted for real rather than
        // left as a credential-less shell.
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        store
            .save_authorization(
                &canonical,
                "cid",
                &Url::parse("https://auth.example.com").expect("url"),
                tokens("at-old"),
            )
            .await
            .expect("seed");

        let removed = store
            .clear_if_access_matches(&canonical, "at-other")
            .await
            .expect("clear attempt");
        assert!(!removed, "a profile holding another token stays");
        let loaded = store
            .load_authorization(&canonical)
            .await
            .expect("load")
            .expect("still present");
        assert_eq!(loaded.tokens.access_token, "at-old");

        let removed = store
            .clear_if_access_matches(&canonical, "at-old")
            .await
            .expect("clear");
        assert!(removed, "the disproved profile is removed");
        assert!(
            store
                .load_authorization(&canonical)
                .await
                .expect("load")
                .is_none(),
            "the row must actually go away"
        );
    }

    #[tokio::test]
    async fn unusable_profile_degrades_to_reauthorize_not_hard_failure() {
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        // Write a profile whose metadata lacks the client_id by hand.
        let mut profile = AuthProfile::new_oauth(
            MCP_MODEL_PROVIDER,
            &profile_name_for(&canonical),
            tokens("whatever"),
        );
        store
            .store
            .upsert_profile(profile.clone(), false)
            .await
            .expect("seed");
        assert!(
            store
                .load_authorization(&canonical)
                .await
                .expect("load")
                .is_none(),
            "a profile without client_id metadata must not be treated as usable"
        );
        profile
            .metadata
            .insert(META_CLIENT_ID.to_string(), "cid".to_string());
        profile
            .metadata
            .insert(META_ISSUER.to_string(), "not a url".to_string());
        store
            .store
            .upsert_profile(profile, false)
            .await
            .expect("seed 2");
        assert!(
            store
                .load_authorization(&canonical)
                .await
                .expect("load")
                .is_none(),
            "an unparseable issuer must not be treated as usable"
        );
    }

    #[tokio::test]
    async fn admin_store_reads_and_removes_when_encryption_disabled_but_refuses_writes() {
        let tmp = TempDir::new().expect("tmp");
        let encrypted_profiles = AuthProfilesStore::new(tmp.path(), true);
        encrypted_profiles
            .upsert_profile(
                AuthProfile::new_token(
                    "openai",
                    "default",
                    "sk-unrelated-provider-secret".to_string(),
                ),
                true,
            )
            .await
            .expect("seed encrypted provider profile");
        let encrypted = McpTokenStore::new(tmp.path(), true).expect("encrypted store");
        let first = canonical("https://mcp.example.com/mcp");
        let other = canonical("https://other.example.com/mcp");
        let issuer = Url::parse("https://auth.example.com").expect("issuer");
        encrypted
            .save_authorization(&first, "cid", &issuer, tokens("at-sealed"))
            .await
            .expect("seed encrypted grant");
        encrypted
            .save_authorization(&other, "cid-2", &issuer, tokens("at-other-sealed"))
            .await
            .expect("seed second encrypted grant");

        let admin = McpTokenStore::open_for_admin(tmp.path(), false);
        let loaded = admin
            .load_authorization(&first)
            .await
            .expect("admin load succeeds with secrets.encrypt = false")
            .expect("grant present");
        assert_eq!(loaded.client_id, "cid");
        assert_eq!(loaded.tokens.access_token, "at-sealed");

        let err = admin
            .save_authorization(&first, "cid", &issuer, tokens("at-plain"))
            .await
            .expect_err("admin store with encryption disabled must refuse new grants");
        assert!(err.to_string().contains("secrets.encrypt = true"));

        let rotated_err = admin
            .save_refreshed_tokens(&first, tokens("at-rot"), "cid", &issuer, None, "at-sealed")
            .await
            .expect_err("admin store with encryption disabled must refuse token rotation");
        assert!(rotated_err.to_string().contains("secrets.encrypt = true"));

        assert!(
            admin
                .remove_authorization(&first)
                .await
                .expect("admin removal succeeds with secrets.encrypt = false")
        );
        assert!(
            encrypted
                .load_authorization(&first)
                .await
                .expect("reload")
                .is_none()
        );
        let raw = tokio::fs::read_to_string(admin.store.path())
            .await
            .expect("read store file");
        assert!(
            !raw.contains("at-other-sealed"),
            "surviving grant must stay encrypted when removing another with secrets.encrypt = false"
        );
        assert!(
            !raw.contains("sk-unrelated-provider-secret"),
            "unrelated provider tokens must stay encrypted when removing an MCP grant"
        );
        let surviving = admin
            .load_authorization(&other)
            .await
            .expect("surviving grant remains readable")
            .expect("surviving grant present");
        assert_eq!(surviving.tokens.access_token, "at-other-sealed");
    }

    #[tokio::test]
    async fn account_slots_isolate_refresh_and_removal() {
        let tmp = TempDir::new().expect("tmp");
        let store = McpTokenStore::new(tmp.path(), true).expect("store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let legacy = GrantKey::new(canonical.clone(), None);
        let home = GrantKey::new(canonical.clone(), Some("home".to_string()));
        let work = GrantKey::new(canonical.clone(), Some("work".to_string()));
        let issuer = Url::parse("https://auth.example.com").expect("issuer");

        assert_eq!(legacy.profile_name(), profile_name_for(&canonical));
        assert_ne!(home.profile_name(), work.profile_name());
        assert_ne!(home.profile_name(), legacy.profile_name());
        assert_eq!(legacy.state_key(), canonical.resource());
        assert_ne!(home.state_key(), work.state_key());
        assert_ne!(home.state_key(), legacy.state_key());

        let home_grant = store
            .save_authorization_for_key_with_id(&home, "cid", &issuer, tokens("at-home"))
            .await
            .expect("save home");
        store
            .save_authorization_for_key(&work, "cid", &issuer, tokens("at-work"))
            .await
            .expect("save work");
        store
            .save_authorization_for_key(&legacy, "cid", &issuer, tokens("at-legacy"))
            .await
            .expect("save legacy");

        let loaded_home = store
            .load_authorization_for_key(&home)
            .await
            .expect("load home")
            .expect("home grant");
        assert_eq!(loaded_home.tokens.access_token, "at-home");
        let rows = store.store.load().await.expect("load profiles");
        let home_row = rows
            .profiles
            .get(&profile_id(MCP_MODEL_PROVIDER, home.profile_name()))
            .expect("home profile row");
        assert_eq!(
            home_row.metadata.get(META_ACCOUNT).map(String::as_str),
            Some("home")
        );
        assert_eq!(
            store
                .load_authorization_for_key(&work)
                .await
                .expect("load work")
                .expect("work grant")
                .tokens
                .access_token,
            "at-work"
        );

        let applied = store
            .save_refreshed_tokens_for_key(
                &home,
                tokens("at-home-2"),
                "cid",
                &issuer,
                Some(&home_grant),
                "at-home",
            )
            .await
            .expect("rotate home");
        assert!(applied);
        assert_eq!(
            store
                .load_authorization_for_key(&work)
                .await
                .expect("load work after home rotation")
                .expect("work grant")
                .tokens
                .access_token,
            "at-work"
        );

        assert!(
            store
                .clear_if_access_matches_for_key(&home, "at-home-2")
                .await
                .expect("clear home")
        );
        assert!(
            store
                .load_authorization_for_key(&home)
                .await
                .expect("load removed home")
                .is_none()
        );
        assert!(
            store
                .remove_authorization_for_key(&work)
                .await
                .expect("remove work")
        );
        assert!(
            store
                .load_authorization_for_key(&legacy)
                .await
                .expect("load legacy")
                .is_some()
        );
    }

    #[tokio::test]
    async fn admin_removes_only_the_requested_account_slot() {
        let tmp = TempDir::new().expect("tmp");
        let encrypted = McpTokenStore::new(tmp.path(), true).expect("encrypted store");
        let canonical = canonical("https://mcp.example.com/mcp");
        let home = GrantKey::new(canonical.clone(), Some("home".to_string()));
        let work = GrantKey::new(canonical, Some("work".to_string()));
        let issuer = Url::parse("https://auth.example.com").expect("issuer");
        encrypted
            .save_authorization_for_key(&home, "cid", &issuer, tokens("at-home"))
            .await
            .expect("save home");
        encrypted
            .save_authorization_for_key(&work, "cid", &issuer, tokens("at-work"))
            .await
            .expect("save work");
        encrypted
            .store
            .upsert_profile(
                AuthProfile::new_token("openai", "default", "provider-secret".to_string()),
                true,
            )
            .await
            .expect("seed provider");

        let admin = McpTokenStore::open_for_admin(tmp.path(), false);
        assert!(
            admin
                .remove_authorization_for_key(&home)
                .await
                .expect("admin removes home")
        );
        assert!(
            admin
                .load_authorization_for_key(&work)
                .await
                .expect("admin reads work")
                .is_some()
        );
        assert!(
            encrypted
                .load_authorization_for_key(&home)
                .await
                .expect("reload home")
                .is_none()
        );
        let raw = tokio::fs::read_to_string(admin.store.path())
            .await
            .expect("read store");
        assert!(!raw.contains("at-work"), "work token was plaintext");
        assert!(
            !raw.contains("provider-secret"),
            "provider token was plaintext"
        );
        assert!(raw.contains("enc2:"), "tokens must remain sealed");
    }
}

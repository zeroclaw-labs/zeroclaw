pub mod anthropic_token;
pub mod dpop;
pub mod email_oauth2;
pub mod gemini_oauth;
pub mod oauth_common;
pub mod openai_oauth;
pub mod profiles;
pub mod xai_oauth;

use crate::auth::oauth_common::{RefreshAttemptError, RefreshRetryPolicy, refresh_with_retries};
use crate::auth::openai_oauth::refresh_access_token;
use crate::auth::profiles::{
    AccessSecretPolicy, AuthProfile, AuthProfileKind, AuthProfilesData, AuthProfilesStore,
    OAuthAccessSnapshot, TokenSet, profile_id,
};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use zeroclaw_config::schema::Config;

const OPENAI_CODEX_PROVIDER: &str = "openai-codex";
const ANTHROPIC_PROVIDER: &str = "anthropic";
const GEMINI_PROVIDER: &str = "gemini";
const XAI_PROVIDER: &str = "xai";
const DEFAULT_PROFILE_NAME: &str = "default";
const OPENAI_REFRESH_SKEW_SECS: u64 = 90;
const OPENAI_REFRESH_FAILURE_BACKOFF_SECS: u64 = 10;
const OAUTH_REFRESH_MAX_ATTEMPTS: std::num::NonZeroUsize =
    std::num::NonZeroUsize::new(3).expect("OAuth refresh attempt count must be nonzero");
const OAUTH_REFRESH_RETRY_BASE_DELAY_MS: u64 = 350;
static REFRESH_BACKOFFS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

/// A stored credential cannot satisfy an exact provider-local identity.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ExactProfileRejection {
    #[error(
        "Profile name must not have leading or trailing whitespace when resolved by exact name"
    )]
    PaddedSelector,
    #[error("Profile {profile_id} belongs to model_provider {recorded}, not {requested}")]
    ProviderMismatch {
        profile_id: String,
        recorded: String,
        requested: String,
    },
    #[error(
        "Profile {profile_id} records profile name {recorded:?}, not {requested:?}; store the token again using the exact alias as the profile name"
    )]
    NameMismatch {
        profile_id: String,
        recorded: String,
        requested: String,
    },
}

/// A configured provider could not refresh its credential during construction.
///
/// This is not evidence of missing configuration. Consumers may retain
/// configured readiness, but must still propagate the failed request.
#[derive(Debug, Clone, thiserror::Error)]
#[error(transparent)]
pub struct ProviderCredentialRefreshError {
    source: Arc<dyn std::error::Error + Send + Sync>,
}

impl ProviderCredentialRefreshError {
    pub(crate) fn new(error: anyhow::Error) -> Self {
        Self {
            source: Arc::from(error.into_boxed_dyn_error()),
        }
    }
}

/// Resolved, refreshed Gemini managed OAuth credentials returned by
/// [`AuthService::get_valid_gemini_credentials`].
///
/// Single source of truth for both the access token and any RFC 9449 DPoP
/// private key / granted scope stored on the profile.
#[derive(Clone)]
pub struct GeminiManagedCredentials {
    pub access_token: String,
    pub token_type: Option<String>,
    pub scope: Option<String>,
    pub dpop_private_key_pkcs8: Option<String>,
}

impl std::fmt::Debug for GeminiManagedCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiManagedCredentials")
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .field("has_dpop_key", &self.dpop_private_key_pkcs8.is_some())
            .finish_non_exhaustive()
    }
}

impl GeminiManagedCredentials {
    fn from_token_set(tokens: &TokenSet) -> Self {
        Self {
            access_token: tokens.access_token.clone(),
            token_type: tokens.token_type.clone(),
            scope: tokens.scope.clone(),
            dpop_private_key_pkcs8: tokens.dpop_private_key_pkcs8.clone(),
        }
    }

    /// True when the stored OAuth grant carries Google's `peruserquota` scope.
    #[must_use]
    pub fn is_per_user_quota(&self) -> bool {
        gemini_oauth::is_per_user_quota_scope(self.scope.as_deref())
    }
}

#[derive(Clone)]
pub struct AuthService {
    store: AuthProfilesStore,
    client: reqwest::Client,
}

impl AuthService {
    pub fn from_config(config: &Config) -> Self {
        let state_dir = state_dir_from_config(config);
        Self::new(&state_dir, config.secrets.encrypt)
    }

    pub fn new(state_dir: &Path, encrypt_secrets: bool) -> Self {
        Self {
            store: AuthProfilesStore::new(state_dir, encrypt_secrets),
            client: reqwest::Client::new(),
        }
    }

    /// The install's secret store. Callers that derive keyed values from the
    /// install key (the Codex prompt cache key) use this one instead of
    /// opening a second store for the same directory.
    pub(crate) fn install_secrets(&self) -> &zeroclaw_config::secrets::SecretStore {
        self.store.secret_store()
    }

    pub async fn load_profiles(&self) -> Result<AuthProfilesData> {
        self.store.load().await
    }

    /// Read-only lookup of one persisted OAuth profile for `model_provider`,
    /// using the canonical selection rules ([`select_profile_id`]).
    ///
    /// Only the selected profile's access token is decrypted: no lock file,
    /// no secret-migration write, no refresh, and no other credential is
    /// decoded. An explicit override that does not exist, or that names a
    /// profile of a different provider (e.g. a full `other:name` id), yields
    /// `None`, never another profile.
    pub(crate) async fn get_oauth_profile_access_only(
        &self,
        model_provider: &str,
        profile_override: Option<&str>,
        policy: AccessSecretPolicy,
    ) -> Result<Option<OAuthAccessSnapshot>> {
        let model_provider = normalize_model_provider(model_provider)?;
        self.store
            .read_oauth_access_only(&model_provider, profile_override, policy)
            .await
    }

    /// Read-only listing of persisted profile IDs (no decrypt, no migration).
    pub async fn list_profile_ids(&self) -> Result<Vec<String>> {
        self.store.list_profile_ids().await
    }

    pub async fn store_openai_tokens(
        &self,
        profile_name: &str,
        token_set: crate::auth::profiles::TokenSet,
        account_id: Option<String>,
        set_active: bool,
    ) -> Result<AuthProfile> {
        let mut profile = AuthProfile::new_oauth(OPENAI_CODEX_PROVIDER, profile_name, token_set);
        profile.account_id = account_id;
        self.store
            .upsert_profile(profile.clone(), set_active)
            .await?;
        Ok(profile)
    }

    pub async fn store_gemini_tokens(
        &self,
        profile_name: &str,
        token_set: crate::auth::profiles::TokenSet,
        account_id: Option<String>,
        set_active: bool,
    ) -> Result<AuthProfile> {
        let mut profile = AuthProfile::new_oauth(GEMINI_PROVIDER, profile_name, token_set);
        profile.account_id = account_id;
        self.store
            .upsert_profile(profile.clone(), set_active)
            .await?;
        Ok(profile)
    }

    pub async fn store_xai_tokens(
        &self,
        profile_name: &str,
        token_set: crate::auth::profiles::TokenSet,
        account_id: Option<String>,
        set_active: bool,
    ) -> Result<AuthProfile> {
        let mut profile = AuthProfile::new_oauth(XAI_PROVIDER, profile_name, token_set);
        profile.account_id = account_id;
        self.store
            .upsert_profile(profile.clone(), set_active)
            .await?;
        Ok(profile)
    }

    pub async fn store_model_provider_token(
        &self,
        model_provider: &str,
        profile_name: &str,
        token: &str,
        metadata: HashMap<String, String>,
        set_active: bool,
    ) -> Result<AuthProfile> {
        let mut profile = AuthProfile::new_token(model_provider, profile_name, token.to_string());
        profile.metadata.extend(metadata);
        self.store
            .upsert_profile(profile.clone(), set_active)
            .await?;
        Ok(profile)
    }

    pub async fn set_active_profile(
        &self,
        model_provider: &str,
        requested_profile: &str,
    ) -> Result<String> {
        let model_provider = normalize_model_provider(model_provider)?;
        let data = self.store.load().await?;
        let profile_id = resolve_requested_profile_id(&model_provider, requested_profile);

        let profile = data.profiles.get(&profile_id).ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "profile_id": &profile_id,
                        "reason": "auth_profile_not_found",
                    })),
                "auth: profile not found"
            );
            anyhow::Error::msg(format!("Auth profile not found: {profile_id}"))
        })?;

        if profile.model_provider != model_provider {
            anyhow::bail!(
                "Profile {profile_id} belongs to model_provider {}, not {}",
                profile.model_provider,
                model_provider
            );
        }

        self.store
            .set_active_profile(&model_provider, &profile_id)
            .await?;
        Ok(profile_id)
    }

    pub async fn remove_profile(
        &self,
        model_provider: &str,
        requested_profile: &str,
    ) -> Result<bool> {
        let model_provider = normalize_model_provider(model_provider)?;
        let profile_id = resolve_requested_profile_id(&model_provider, requested_profile);
        self.store.remove_profile(&profile_id).await
    }

    pub async fn get_profile(
        &self,
        model_provider: &str,
        profile_override: Option<&str>,
    ) -> Result<Option<AuthProfile>> {
        let model_provider = normalize_model_provider(model_provider)?;
        let mut data = self.store.load().await?;
        let Some(profile_id) = select_profile_id(&data, &model_provider, profile_override) else {
            return Ok(None);
        };
        take_profile_for_provider(&mut data, &profile_id, &model_provider)
    }

    /// Return the profile with this provider-local name exactly as written.
    ///
    /// Unlike [`Self::get_profile`], this does not accept a fully-qualified
    /// profile ID. Alias-bound callers use it when the provider-local name
    /// must remain literal rather than being treated as a user-supplied
    /// fully-qualified profile override. The persisted local name must also
    /// match exactly; a trimmed map key alone does not establish identity.
    pub(crate) async fn get_profile_by_name(
        &self,
        model_provider: &str,
        profile_name: &str,
    ) -> Result<Option<AuthProfile>> {
        let model_provider = normalize_model_provider(model_provider)?;
        if profile_name != profile_name.trim() {
            return Err(ExactProfileRejection::PaddedSelector.into());
        }
        let profile_id = profile_id(&model_provider, profile_name);
        let mut data = self.store.load().await?;
        let Some(profile) = take_profile_for_provider(&mut data, &profile_id, &model_provider)?
        else {
            return Ok(None);
        };
        if profile.profile_name != profile_name {
            return Err(ExactProfileRejection::NameMismatch {
                profile_id: crate::sanitize_api_error(&profile_id),
                recorded: crate::sanitize_api_error(&profile.profile_name),
                requested: crate::sanitize_api_error(profile_name),
            }
            .into());
        }
        Ok(Some(profile))
    }

    pub async fn get_provider_bearer_token(
        &self,
        model_provider: &str,
        profile_override: Option<&str>,
    ) -> Result<Option<String>> {
        let profile = self.get_profile(model_provider, profile_override).await?;
        let Some(profile) = profile else {
            return Ok(None);
        };

        let credential = match profile.kind {
            AuthProfileKind::Token => profile.token,
            AuthProfileKind::OAuth => profile.token_set.map(|t| t.access_token),
        };

        Ok(credential.filter(|t| !t.trim().is_empty()))
    }

    pub async fn get_valid_openai_access_token(
        &self,
        profile_override: Option<&str>,
    ) -> Result<Option<String>> {
        let data = self.store.load().await?;
        let Some(profile_id) = select_profile_id(&data, OPENAI_CODEX_PROVIDER, profile_override)
        else {
            return Ok(None);
        };

        let Some(profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };

        let Some(token_set) = profile.token_set.as_ref() else {
            anyhow::bail!("OpenAI Codex auth profile is not OAuth-based: {profile_id}");
        };

        if !token_set.is_expiring_within(Duration::from_secs(OPENAI_REFRESH_SKEW_SECS)) {
            return Ok(Some(token_set.access_token.clone()));
        }

        let Some(refresh_token) = token_set.refresh_token.clone() else {
            return Ok(Some(token_set.access_token.clone()));
        };

        let refresh_lock = refresh_lock_for_profile(&profile_id);
        let _guard = refresh_lock.lock().await;

        // Re-load after waiting for lock to avoid duplicate refreshes.
        let data = self.store.load().await?;
        let Some(latest_profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };

        let Some(latest_tokens) = latest_profile.token_set.as_ref() else {
            anyhow::bail!("OpenAI Codex auth profile is missing token set: {profile_id}");
        };

        if !latest_tokens.is_expiring_within(Duration::from_secs(OPENAI_REFRESH_SKEW_SECS)) {
            return Ok(Some(latest_tokens.access_token.clone()));
        }

        let refresh_token = latest_tokens.refresh_token.clone().unwrap_or(refresh_token);

        if let Some(remaining) = refresh_backoff_remaining(&profile_id) {
            anyhow::bail!(
                "OpenAI token refresh is in backoff for {remaining}s due to previous failures"
            );
        }

        let mut refreshed =
            match refresh_openai_access_token_with_retries(&self.client, &refresh_token).await {
                Ok(tokens) => {
                    clear_refresh_backoff(&profile_id);
                    tokens
                }
                Err(err) => {
                    set_refresh_backoff(
                        &profile_id,
                        Duration::from_secs(OPENAI_REFRESH_FAILURE_BACKOFF_SECS),
                    );
                    return Err(err);
                }
            };
        if refreshed.refresh_token.is_none() {
            refreshed
                .refresh_token
                .clone_from(&latest_tokens.refresh_token);
        }

        let account_id = openai_oauth::extract_account_id_from_jwt(&refreshed.access_token)
            .or_else(|| latest_profile.account_id.clone());

        let updated = self
            .store
            .update_profile(&profile_id, |profile| {
                profile.kind = AuthProfileKind::OAuth;
                profile.token_set = Some(refreshed.clone());
                profile.account_id.clone_from(&account_id);
                Ok(())
            })
            .await?;

        Ok(updated.token_set.map(|t| t.access_token))
    }

    pub async fn get_valid_gemini_access_token(
        &self,
        profile_override: Option<&str>,
        client_id: &str,
        client_secret: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .get_valid_gemini_credentials(profile_override, client_id, client_secret)
            .await?
            .map(|creds| creds.access_token))
    }

    /// Return valid Gemini OAuth credentials (including any RFC 9449 DPoP key
    /// and granted scope), refreshing the access token with DPoP binding when
    /// close to expiry.
    pub async fn get_valid_gemini_credentials(
        &self,
        profile_override: Option<&str>,
        client_id: &str,
        client_secret: &str,
    ) -> Result<Option<GeminiManagedCredentials>> {
        let data = self.store.load().await?;
        let Some(profile_id) = select_profile_id(&data, GEMINI_PROVIDER, profile_override) else {
            return Ok(None);
        };

        let Some(profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };

        let Some(token_set) = profile.token_set.as_ref() else {
            anyhow::bail!("Gemini auth profile is not OAuth-based: {profile_id}");
        };

        if !token_set.is_expiring_within(Duration::from_secs(OPENAI_REFRESH_SKEW_SECS)) {
            return Ok(Some(GeminiManagedCredentials::from_token_set(token_set)));
        }

        let Some(refresh_token) = token_set.refresh_token.clone() else {
            return Ok(Some(GeminiManagedCredentials::from_token_set(token_set)));
        };

        let refresh_lock = refresh_lock_for_profile(&profile_id);
        let _guard = refresh_lock.lock().await;

        // Re-load after waiting for lock to avoid duplicate refreshes.
        let data = self.store.load().await?;
        let Some(latest_profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };

        let Some(latest_tokens) = latest_profile.token_set.as_ref() else {
            anyhow::bail!("Gemini auth profile is missing token set: {profile_id}");
        };

        if !latest_tokens.is_expiring_within(Duration::from_secs(OPENAI_REFRESH_SKEW_SECS)) {
            return Ok(Some(GeminiManagedCredentials::from_token_set(
                latest_tokens,
            )));
        }

        let refresh_token = latest_tokens.refresh_token.clone().unwrap_or(refresh_token);
        let dpop_key = latest_tokens
            .dpop_private_key_pkcs8
            .as_deref()
            .map(dpop::DpopKeyPair::from_pkcs8_b64)
            .transpose()?;

        // Prefer the issuing client credentials persisted with the token set
        // (for example, imported `~/.gemini/oauth_creds.json`) so refresh
        // always targets the client that issued the refresh token. If only a
        // client_id was imported (for example from an ID token `aud` claim),
        // reuse the alias `client_secret` only when the alias is configured
        // for the same `client_id`.
        let stored_client_id = latest_tokens
            .oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let stored_client_secret = latest_tokens
            .oauth_client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let caller_client_id = client_id.trim();
        let effective_client_id = stored_client_id.unwrap_or(caller_client_id);
        let effective_client_secret = stored_client_secret.unwrap_or_else(|| {
            if stored_client_id.is_none_or(|id| id == caller_client_id) {
                client_secret.trim()
            } else {
                ""
            }
        });

        if let Some(remaining) = refresh_backoff_remaining(&profile_id) {
            anyhow::bail!(
                "Gemini token refresh is in backoff for {remaining}s due to previous failures"
            );
        }

        let mut refreshed = match refresh_gemini_access_token_with_retries(
            &self.client,
            effective_client_id,
            effective_client_secret,
            &refresh_token,
            dpop_key.as_ref(),
        )
        .await
        {
            Ok(tokens) => {
                clear_refresh_backoff(&profile_id);
                tokens
            }
            Err(err) => {
                set_refresh_backoff(
                    &profile_id,
                    Duration::from_secs(OPENAI_REFRESH_FAILURE_BACKOFF_SECS),
                );
                return Err(err);
            }
        };
        if refreshed.refresh_token.is_none() {
            refreshed
                .refresh_token
                .clone_from(&latest_tokens.refresh_token);
        }
        if refreshed.scope.is_none() {
            refreshed.scope.clone_from(&latest_tokens.scope);
        }
        if refreshed.dpop_private_key_pkcs8.is_none() {
            refreshed
                .dpop_private_key_pkcs8
                .clone_from(&latest_tokens.dpop_private_key_pkcs8);
        }
        if refreshed.oauth_client_id.is_none() {
            refreshed
                .oauth_client_id
                .clone_from(&latest_tokens.oauth_client_id);
        }
        if refreshed.oauth_client_secret.is_none() {
            refreshed
                .oauth_client_secret
                .clone_from(&latest_tokens.oauth_client_secret);
        }

        let account_id = refreshed
            .id_token
            .as_deref()
            .and_then(gemini_oauth::extract_account_email_from_id_token)
            .or_else(|| latest_profile.account_id.clone());

        let updated = self
            .store
            .update_profile(&profile_id, |profile| {
                profile.kind = AuthProfileKind::OAuth;
                profile.token_set = Some(refreshed.clone());
                profile.account_id.clone_from(&account_id);
                Ok(())
            })
            .await?;

        Ok(updated
            .token_set
            .as_ref()
            .map(GeminiManagedCredentials::from_token_set))
    }

    /// Return a valid xAI OAuth access token, refreshing it when the cached
    /// token is close to expiry and a refresh token is available.
    pub async fn get_valid_xai_access_token(
        &self,
        profile_override: Option<&str>,
    ) -> Result<Option<String>> {
        let data = self.store.load().await?;
        let Some(profile_id) = select_profile_id(&data, XAI_PROVIDER, profile_override) else {
            return Ok(None);
        };

        let Some(profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };

        let Some(token_set) = profile.token_set.as_ref() else {
            anyhow::bail!("xAI auth profile is not OAuth-based: {profile_id}");
        };

        if !token_set.is_expiring_within(Duration::from_secs(OPENAI_REFRESH_SKEW_SECS)) {
            return Ok(Some(token_set.access_token.clone()));
        }

        let Some(refresh_token) = token_set.refresh_token.clone() else {
            return Ok(Some(token_set.access_token.clone()));
        };

        let refresh_lock = refresh_lock_for_profile(&profile_id);
        let _guard = refresh_lock.lock().await;

        let data = self.store.load().await?;
        let Some(latest_profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };
        let Some(latest_tokens) = latest_profile.token_set.as_ref() else {
            anyhow::bail!("xAI auth profile is missing token set: {profile_id}");
        };
        if !latest_tokens.is_expiring_within(Duration::from_secs(OPENAI_REFRESH_SKEW_SECS)) {
            return Ok(Some(latest_tokens.access_token.clone()));
        }

        let refresh_token = latest_tokens.refresh_token.clone().unwrap_or(refresh_token);
        if let Some(remaining) = refresh_backoff_remaining(&profile_id) {
            anyhow::bail!(
                "xAI token refresh is in backoff for {remaining}s due to previous failures"
            );
        }

        let mut refreshed =
            match refresh_xai_access_token_with_retries(&self.client, &refresh_token).await {
                Ok(tokens) => {
                    clear_refresh_backoff(&profile_id);
                    tokens
                }
                Err(err) => {
                    set_refresh_backoff(
                        &profile_id,
                        Duration::from_secs(OPENAI_REFRESH_FAILURE_BACKOFF_SECS),
                    );
                    return Err(err);
                }
            };
        if refreshed.refresh_token.is_none() {
            refreshed
                .refresh_token
                .clone_from(&latest_tokens.refresh_token);
        }

        let account_id = refreshed
            .id_token
            .as_deref()
            .or(Some(refreshed.access_token.as_str()))
            .and_then(xai_oauth::extract_account_id_from_jwt)
            .or_else(|| latest_profile.account_id.clone());

        let updated = self
            .store
            .update_profile(&profile_id, |profile| {
                profile.kind = AuthProfileKind::OAuth;
                profile.token_set = Some(refreshed.clone());
                profile.account_id.clone_from(&account_id);
                Ok(())
            })
            .await?;

        Ok(updated.token_set.map(|t| t.access_token))
    }

    /// Get Gemini profile info (for model_provider initialization).
    pub async fn get_gemini_profile(
        &self,
        profile_override: Option<&str>,
    ) -> Result<Option<AuthProfile>> {
        self.get_profile(GEMINI_PROVIDER, profile_override).await
    }

    // ── Generic email OAuth2 ──────────────────────────────────────────────────

    /// Store an OAuth2 token set for an email channel (keyed by channel alias,
    /// e.g. `"email.hotmail"`). The alias is used as the profile's
    /// `model_provider` field so profiles are namespaced per channel instance.
    pub async fn store_email_oauth2_tokens(
        &self,
        channel_alias: &str,
        profile_name: &str,
        token_set: TokenSet,
    ) -> Result<AuthProfile> {
        let profile = AuthProfile::new_oauth(channel_alias, profile_name, token_set);
        self.store.upsert_profile(profile.clone(), true).await?;
        Ok(profile)
    }

    pub async fn get_valid_email_oauth2_token(
        &self,
        channel_alias: &str,
        profile_override: Option<&str>,
        token_url: &str,
        client_id: &str,
        scopes: &[String],
    ) -> Result<Option<String>> {
        const SKEW_SECS: u64 = 90;

        let data = self.store.load().await?;
        let Some(profile_id) = select_profile_id(&data, channel_alias, profile_override) else {
            return Ok(None);
        };

        let Some(profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };

        let Some(token_set) = profile.token_set.as_ref() else {
            anyhow::bail!("Email OAuth2 profile is not OAuth-based: {profile_id}");
        };

        if !token_set.is_expiring_within(Duration::from_secs(SKEW_SECS)) {
            return Ok(Some(token_set.access_token.clone()));
        }

        let Some(refresh_token) = token_set.refresh_token.clone() else {
            // No refresh token; return the (possibly expired) access token and
            // let the IMAP auth failure surface as a log event.
            return Ok(Some(token_set.access_token.clone()));
        };

        let refresh_lock = refresh_lock_for_profile(&profile_id);
        let _guard = refresh_lock.lock().await;

        // Re-load after acquiring lock to avoid duplicate refreshes.
        let data = self.store.load().await?;
        let Some(latest_profile) = data.profiles.get(&profile_id) else {
            return Ok(None);
        };
        let Some(latest_tokens) = latest_profile.token_set.as_ref() else {
            anyhow::bail!("Email OAuth2 profile is missing token set: {profile_id}");
        };
        if !latest_tokens.is_expiring_within(Duration::from_secs(SKEW_SECS)) {
            return Ok(Some(latest_tokens.access_token.clone()));
        }

        let refresh_token = latest_tokens.refresh_token.clone().unwrap_or(refresh_token);

        if let Some(remaining) = refresh_backoff_remaining(&profile_id) {
            anyhow::bail!(
                "Email OAuth2 token refresh is in backoff for {remaining}s due to previous failures"
            );
        }

        let mut refreshed = match refresh_email_access_token_with_retries(
            &self.client,
            token_url,
            client_id,
            &refresh_token,
            scopes,
        )
        .await
        {
            Ok(tokens) => {
                clear_refresh_backoff(&profile_id);
                tokens
            }
            Err(err) => {
                if !is_non_retryable_oauth_refresh_error(&err) {
                    set_refresh_backoff(
                        &profile_id,
                        Duration::from_secs(OPENAI_REFRESH_FAILURE_BACKOFF_SECS),
                    );
                }
                return Err(err);
            }
        };

        if refreshed.refresh_token.is_none() {
            refreshed
                .refresh_token
                .clone_from(&latest_tokens.refresh_token);
        }

        let updated = self
            .store
            .update_profile(&profile_id, |profile| {
                profile.kind = AuthProfileKind::OAuth;
                profile.token_set = Some(refreshed.clone());
                Ok(())
            })
            .await?;

        Ok(updated.token_set.map(|t| t.access_token))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthProvider {
    #[serde(alias = "openai_codex", alias = "codex")]
    OpenaiCodex,
    #[serde(alias = "claude")]
    Anthropic,
    #[serde(alias = "google", alias = "vertex")]
    Gemini,
    #[serde(alias = "grok")]
    Xai,
}

impl std::str::FromStr for AuthProvider {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            anyhow::bail!("ModelProvider name cannot be empty");
        }
        serde_json::from_value(serde_json::Value::String(normalized.clone())).map_err(|_| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"normalized": &normalized})),
                "auth: unknown auth provider"
            );
            anyhow::Error::msg(format!(
                "Unknown auth provider `{normalized}`. Supported: openai-codex, anthropic, gemini, xai.",
            ))
        })
    }
}

impl AuthProvider {
    /// Canonical lowercase name for storage, profile lookup, and on-the-wire
    /// references. Each arm is enum-variant dispatch — adding a variant
    /// requires updating this match (compile-time enforced).
    pub fn as_canonical(&self) -> &'static str {
        match self {
            Self::OpenaiCodex => OPENAI_CODEX_PROVIDER,
            Self::Anthropic => ANTHROPIC_PROVIDER,
            Self::Gemini => GEMINI_PROVIDER,
            Self::Xai => XAI_PROVIDER,
        }
    }
}

pub fn normalize_model_provider(model_provider: &str) -> Result<String> {
    if let Ok(provider) = model_provider.parse::<AuthProvider>() {
        return Ok(provider.as_canonical().to_string());
    }
    let normalized = model_provider.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        anyhow::bail!("ModelProvider name cannot be empty");
    }
    Ok(normalized)
}

pub fn state_dir_from_config(config: &Config) -> PathBuf {
    config
        .config_path
        .parent()
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

pub fn default_profile_id(model_provider: &str) -> String {
    profile_id(model_provider, DEFAULT_PROFILE_NAME)
}

fn resolve_requested_profile_id(model_provider: &str, requested: &str) -> String {
    if requested.contains(':') {
        requested.to_string()
    } else {
        profile_id(model_provider, requested)
    }
}

fn take_profile_for_provider(
    data: &mut AuthProfilesData,
    profile_id: &str,
    model_provider: &str,
) -> Result<Option<AuthProfile>> {
    let Some(profile) = data.profiles.remove(profile_id) else {
        return Ok(None);
    };
    if profile.model_provider != model_provider {
        return Err(ExactProfileRejection::ProviderMismatch {
            profile_id: crate::sanitize_api_error(profile_id),
            recorded: crate::sanitize_api_error(&profile.model_provider),
            requested: crate::sanitize_api_error(model_provider),
        }
        .into());
    }
    Ok(Some(profile))
}

pub fn select_profile_id(
    data: &AuthProfilesData,
    model_provider: &str,
    profile_override: Option<&str>,
) -> Option<String> {
    select_profile_id_from(
        &data.active_profiles,
        &data.profiles,
        |profile| &profile.model_provider,
        model_provider,
        profile_override,
    )
}

fn select_profile_id_from<P>(
    active_profiles: &BTreeMap<String, String>,
    profiles: &BTreeMap<String, P>,
    provider_of: impl Fn(&P) -> &str,
    model_provider: &str,
    profile_override: Option<&str>,
) -> Option<String> {
    if let Some(override_profile) = profile_override {
        let requested = resolve_requested_profile_id(model_provider, override_profile);
        return profiles.contains_key(&requested).then_some(requested);
    }

    if let Some(active) = active_profiles.get(model_provider)
        && profiles.contains_key(active)
    {
        return Some(active.clone());
    }

    let default = default_profile_id(model_provider);
    if profiles.contains_key(&default) {
        return Some(default);
    }

    profiles
        .iter()
        .find_map(|(id, profile)| (provider_of(profile) == model_provider).then(|| id.clone()))
}

async fn refresh_openai_access_token_with_retries(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<TokenSet> {
    refresh_oauth_access_token_with_retries(
        || refresh_access_token(client, refresh_token),
        |failure| {
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"attempt": failure.attempt, "max_attempts": failure.max_attempts, "retry": failure.should_retry, "error": format!("{}", failure.error)})), "OpenAI token refresh failed");
        },
    )
    .await
}

async fn refresh_gemini_access_token_with_retries(
    client: &reqwest::Client,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
    dpop_key: Option<&dpop::DpopKeyPair>,
) -> Result<TokenSet> {
    let secret = (!client_secret.trim().is_empty()).then_some(client_secret);
    #[cfg(test)]
    let token_url_override = tests::TEST_GEMINI_TOKEN_URL.try_with(Clone::clone).ok();
    #[cfg(test)]
    let token_url = token_url_override
        .as_deref()
        .unwrap_or(gemini_oauth::GOOGLE_OAUTH_TOKEN_URL);
    #[cfg(not(test))]
    let token_url = gemini_oauth::GOOGLE_OAUTH_TOKEN_URL;
    refresh_oauth_access_token_with_retries(
        || {
            gemini_oauth::refresh_access_token_with_options(
                client,
                token_url,
                client_id,
                secret,
                refresh_token,
                dpop_key,
            )
        },
        |failure| {
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"attempt": failure.attempt, "max_attempts": failure.max_attempts, "retry": failure.should_retry, "error": format!("{}", failure.error)})), "Gemini token refresh failed");
        },
    )
    .await
}

async fn refresh_email_access_token_with_retries(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    refresh_token: &str,
    scopes: &[String],
) -> Result<TokenSet> {
    refresh_oauth_access_token_with_retries(
        || {
            email_oauth2::refresh_access_token(
                client,
                token_url,
                client_id,
                refresh_token,
                scopes,
            )
        },
        |failure| {
            ::zeroclaw_log::record!(WARN, ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note).with_outcome(::zeroclaw_log::EventOutcome::Unknown).with_attrs(::serde_json::json!({"attempt": failure.attempt, "max_attempts": failure.max_attempts, "retry": failure.should_retry, "non_retryable": failure.non_retryable, "error": format!("{}", failure.error)})), "Email OAuth2 token refresh failed");
        },
    )
    .await
}

fn oauth_refresh_retry_base_delay_ms() -> u64 {
    if cfg!(test) {
        0
    } else {
        OAUTH_REFRESH_RETRY_BASE_DELAY_MS
    }
}

async fn refresh_xai_access_token_with_retries(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<TokenSet> {
    refresh_oauth_access_token_with_retries(
        || crate::auth::xai_oauth::refresh_access_token(client, refresh_token),
        |_| {},
    )
    .await
}

async fn refresh_oauth_access_token_with_retries<Operation, OperationFuture, Observe>(
    mut operation: Operation,
    observe_error: Observe,
) -> Result<TokenSet>
where
    Operation: FnMut() -> OperationFuture,
    OperationFuture: Future<Output = Result<TokenSet>>,
    Observe: FnMut(RefreshAttemptError<'_>),
{
    refresh_with_retries(
        RefreshRetryPolicy {
            max_attempts: OAUTH_REFRESH_MAX_ATTEMPTS,
            base_delay_ms: oauth_refresh_retry_base_delay_ms(),
        },
        || {
            let future = operation();
            async move {
                let tokens = future.await?;
                if tokens.access_token.trim().is_empty() {
                    anyhow::bail!("Malformed OAuth token response: access_token is empty");
                }
                Ok(tokens)
            }
        },
        is_non_retryable_oauth_refresh_error,
        observe_error,
    )
    .await
}

fn is_non_retryable_oauth_refresh_error(err: &anyhow::Error) -> bool {
    let msg = err.to_string();
    let msg_lower = msg.to_lowercase();

    let textual_status = msg.split('(').skip(1).find_map(|segment| {
        let status_text = segment.split_once(')')?.0;
        let (code, _) = status_text.split_once(' ')?;
        let code = code.parse::<u16>().ok()?;
        let status = reqwest::StatusCode::from_u16(code).ok()?;
        (status.to_string() == status_text).then_some(code)
    });
    let reqwest_error = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<reqwest::Error>());
    let response_status = reqwest_error
        .and_then(reqwest::Error::status)
        .map(|status| status.as_u16())
        .or(textual_status);

    if matches!(response_status, Some(408 | 429 | 500..=599)) {
        return false;
    }

    if matches!(response_status, Some(401 | 403)) {
        return true;
    }

    if err
        .chain()
        .any(|cause| cause.downcast_ref::<serde_json::Error>().is_some())
    {
        return true;
    }

    let permanent_oauth_hints = [
        "invalid_grant",
        "invalid_client",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
        "access_denied",
    ];
    if permanent_oauth_hints
        .iter()
        .any(|hint| msg_lower.contains(hint))
    {
        return true;
    }

    if msg_lower.contains("malformed oauth token response") {
        return true;
    }

    if msg_lower.contains("temporarily_unavailable") || msg_lower.contains("server_error") {
        return false;
    }

    if let Some(reqwest_err) = reqwest_error {
        if reqwest_err.is_decode() {
            return true;
        }
        if let Some(status) = reqwest_err.status() {
            let code = status.as_u16();
            return status.is_client_error() && code != 429 && code != 408;
        }
    }

    if let Some(code) = textual_status
        && (400..500).contains(&code)
    {
        return code != 429 && code != 408;
    }

    let auth_failure_hints = [
        "authentication failed",
        "auth failed",
        "unauthorized",
        "forbidden",
        "permission denied",
        "invalid refresh token",
        "invalid token",
    ];

    auth_failure_hints
        .iter()
        .any(|hint| msg_lower.contains(hint))
}

fn refresh_lock_for_profile(profile_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();

    let table = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = table.lock().expect("refresh lock table poisoned");

    guard
        .entry(profile_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn refresh_backoff_remaining(profile_id: &str) -> Option<u64> {
    let map = REFRESH_BACKOFFS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().ok()?;
    let now = Instant::now();
    let deadline = guard.get(profile_id).copied()?;
    if deadline <= now {
        guard.remove(profile_id);
        return None;
    }
    Some((deadline - now).as_secs().max(1))
}

fn set_refresh_backoff(profile_id: &str, duration: Duration) {
    let map = REFRESH_BACKOFFS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert(profile_id.to_string(), Instant::now() + duration);
    }
}

fn clear_refresh_backoff(profile_id: &str) {
    let map = REFRESH_BACKOFFS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.remove(profile_id);
    }
}

/// Generic pending OAuth login state, shared across model providers.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingOAuthLogin {
    /// Canonical model-provider name as stored on disk. Kept as `String`
    /// for serialization compatibility with already-saved files written
    /// before the [`AuthProvider`] enum existed.
    pub model_provider: String,
    pub profile: String,
    pub code_verifier: String,
    pub state: String,
    pub created_at: String,
    /// Optional base64url ES256 PKCS#8 DER key for RFC 9449 DPoP flows
    /// (persisted encrypted on disk for `auth paste-redirect` completion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpop_private_key_pkcs8: Option<String>,
}

impl std::fmt::Debug for PendingOAuthLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingOAuthLogin")
            .field("model_provider", &self.model_provider)
            .field("profile", &self.profile)
            .field("created_at", &self.created_at)
            .field("has_dpop_key", &self.dpop_private_key_pkcs8.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PendingOAuthLoginFile {
    #[serde(default)]
    model_provider: Option<String>,
    profile: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    code_verifier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encrypted_code_verifier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_dpop_private_key_pkcs8: Option<String>,
    state: String,
    created_at: String,
}

fn pending_oauth_login_path(config: &Config, model_provider: &str) -> PathBuf {
    let filename = format!("auth-{}-pending.json", model_provider);
    state_dir_from_config(config).join(filename)
}

fn pending_oauth_secret_store(config: &Config) -> zeroclaw_config::secrets::SecretStore {
    zeroclaw_config::secrets::SecretStore::new(
        &state_dir_from_config(config),
        config.secrets.encrypt,
    )
}

#[cfg(unix)]
fn set_owner_only_permissions(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_owner_only_permissions(_path: &std::path::Path) -> Result<()> {
    Ok(())
}

pub fn save_pending_oauth_login(config: &Config, pending: &PendingOAuthLogin) -> Result<()> {
    let path = pending_oauth_login_path(config, &pending.model_provider);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let secret_store = pending_oauth_secret_store(config);
    let encrypted_code_verifier = secret_store.encrypt(&pending.code_verifier)?;
    let encrypted_dpop_private_key_pkcs8 = pending
        .dpop_private_key_pkcs8
        .as_deref()
        .map(|key| secret_store.encrypt(key))
        .transpose()?;
    let persisted = PendingOAuthLoginFile {
        model_provider: Some(pending.model_provider.clone()),
        profile: pending.profile.clone(),
        code_verifier: None,
        encrypted_code_verifier: Some(encrypted_code_verifier),
        encrypted_dpop_private_key_pkcs8,
        state: pending.state.clone(),
        created_at: pending.created_at.clone(),
    };
    let tmp = path.with_extension(format!(
        "tmp.{}.{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let json = serde_json::to_vec_pretty(&persisted)?;
    std::fs::write(&tmp, json)?;
    set_owner_only_permissions(&tmp)?;
    std::fs::rename(tmp, &path)?;
    set_owner_only_permissions(&path)?;
    Ok(())
}

pub fn load_pending_oauth_login(
    config: &Config,
    model_provider: &str,
) -> Result<Option<PendingOAuthLogin>> {
    let path = pending_oauth_login_path(config, model_provider);
    if !path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&path)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    let persisted: PendingOAuthLoginFile = serde_json::from_slice(&bytes)?;
    let secret_store = pending_oauth_secret_store(config);
    let code_verifier = if let Some(encrypted) = persisted.encrypted_code_verifier {
        secret_store.decrypt(&encrypted)?
    } else if let Some(plaintext) = persisted.code_verifier {
        plaintext
    } else {
        anyhow::bail!("Pending {} login is missing code verifier", model_provider);
    };
    let dpop_private_key_pkcs8 = persisted
        .encrypted_dpop_private_key_pkcs8
        .as_deref()
        .map(|encrypted| secret_store.decrypt(encrypted))
        .transpose()?;
    Ok(Some(PendingOAuthLogin {
        model_provider: persisted
            .model_provider
            .unwrap_or_else(|| model_provider.to_string()),
        profile: persisted.profile,
        code_verifier,
        state: persisted.state,
        created_at: persisted.created_at,
        dpop_private_key_pkcs8,
    }))
}

pub fn clear_pending_oauth_login(config: &Config, model_provider: &str) {
    let path = pending_oauth_login_path(config, model_provider);
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
        let _ = file.set_len(0);
        let _ = file.sync_all();
    }
    let _ = std::fs::remove_file(path);
}

/// Shared context for auth-flow trait methods. Carries the runtime
/// dependencies each flow needs (config for OAuth client creds, auth
/// service for token storage, http client for OAuth round-trips).
type CliFormatter = dyn Fn(&str, &[(&str, &str)], &str) -> String + Send + Sync;
pub(crate) type CliTextFormatter<'a> = &'a CliFormatter;

pub struct AuthFlowContext<'a> {
    pub config: &'a Config,
    pub auth_service: &'a AuthService,
    pub client: &'a reqwest::Client,
    pub format_cli: &'a CliFormatter,
    pub assume_yes: bool,
}

impl AuthFlowContext<'_> {
    fn cli_text(&self, key: &str, args: &[(&str, &str)], fallback: &str) -> String {
        (self.format_cli)(key, args, fallback)
    }
}

/// Result of [`AuthProviderFlow::refresh_status`] — caller renders the
/// outcome (CLI message, gateway JSON, etc.) without doing its own
/// provider-aware formatting.
pub enum RefreshStatus {
    /// Token was valid or successfully refreshed; `profile` is the active
    /// profile name (caller-friendly for printing).
    Refreshed { profile: String },
    /// No auth profile exists for this provider; caller decides whether
    /// to surface a hint to run `auth login`.
    NoProfile,
}

#[async_trait::async_trait]
pub trait AuthProviderFlow: Send + Sync {
    /// Run the OAuth login flow. The default impl bails — only providers
    /// with an OAuth login flow override. `import` is a path to an
    /// existing token-set JSON file for providers that support importing
    /// already-issued credentials (OpenAI Codex `~/.codex/auth.json`).
    async fn login(
        &self,
        _ctx: &AuthFlowContext<'_>,
        _profile: &str,
        _device_code: bool,
        _import: Option<&std::path::Path>,
    ) -> Result<()> {
        anyhow::bail!(
            "`auth login` is not supported for this provider. Use `auth paste-token` or \
             `auth setup-token` for bearer-token providers.",
        )
    }

    /// Resume an OAuth login from a paste-redirect URL/code. The default
    /// impl bails for providers that don't expose a browser flow.
    async fn paste_redirect(
        &self,
        _ctx: &AuthFlowContext<'_>,
        _profile: &str,
        _input: Option<&str>,
    ) -> Result<()> {
        anyhow::bail!(
            "`auth paste-redirect` is not supported for this provider. Only OpenAI Codex and \
             Gemini expose a browser-based OAuth flow.",
        )
    }

    /// Refresh the access token for `profile_override` (or active
    /// profile) and report status. Default impl bails for providers
    /// without a refresh flow.
    async fn refresh_status(
        &self,
        _ctx: &AuthFlowContext<'_>,
        _profile_override: Option<&str>,
    ) -> Result<RefreshStatus> {
        anyhow::bail!(
            "`auth refresh` is not supported for this provider. Only OpenAI Codex and Gemini \
             have an in-process token-refresh flow.",
        )
    }
}

impl AuthProvider {
    /// Resolve the per-variant `AuthProviderFlow` impl for trait dispatch.
    /// The `match self` here is on enum variants — the only place an
    /// auth-flow dispatch exists, every other call site routes through
    /// the returned trait object.
    pub fn flow(&self) -> Box<dyn AuthProviderFlow> {
        match self {
            Self::OpenaiCodex => Box::new(OpenaiCodexFlow),
            Self::Gemini => Box::new(GeminiFlow),
            Self::Anthropic => Box::new(AnthropicFlow),
            Self::Xai => Box::new(XaiFlow),
        }
    }
}

// ── OpenAI Codex impl ──────────────────────────────────────────────────

pub struct OpenaiCodexFlow;

#[async_trait::async_trait]
impl AuthProviderFlow for OpenaiCodexFlow {
    async fn login(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile: &str,
        device_code: bool,
        import: Option<&std::path::Path>,
    ) -> Result<()> {
        if let Some(import_path) = import {
            crate::auth::openai_oauth::import_codex_auth_profile(
                ctx.auth_service,
                profile,
                import_path,
            )
            .await?;
            println!("Imported auth profile from {}", import_path.display());
            println!("Active profile for openai-codex: {profile}");
            return Ok(());
        }

        if device_code {
            match crate::auth::openai_oauth::start_device_code_flow(ctx.client).await {
                Ok(device) => {
                    println!("OpenAI device-code login started.");
                    println!("Visit: {}", device.verification_uri);
                    println!("Code:  {}", device.user_code);
                    if let Some(uri_complete) = &device.verification_uri_complete {
                        println!("Fast link: {uri_complete}");
                    }
                    if let Some(message) = &device.message {
                        println!("{message}");
                    }
                    let token_set =
                        crate::auth::openai_oauth::poll_device_code_tokens(ctx.client, &device)
                            .await?;
                    let account_id = crate::auth::openai_oauth::extract_account_id_from_jwt(
                        &token_set.access_token,
                    )
                    .or_else(|| {
                        token_set
                            .id_token
                            .as_deref()
                            .and_then(crate::auth::openai_oauth::extract_account_id_from_jwt)
                    });
                    ctx.auth_service
                        .store_openai_tokens(profile, token_set, account_id, true)
                        .await?;
                    println!("Saved profile {profile}");
                    println!("Active profile for openai-codex: {profile}");
                    return Ok(());
                }
                Err(e) => {
                    println!("Device-code flow unavailable: {e}. Falling back to browser flow.");
                }
            }
        }

        let pkce = crate::auth::openai_oauth::generate_pkce_state();
        let authorize_url = crate::auth::openai_oauth::build_authorize_url(&pkce);

        let pending = PendingOAuthLogin {
            model_provider: "openai".into(),
            profile: profile.to_string(),
            code_verifier: pkce.code_verifier.clone(),
            state: pkce.state.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
            dpop_private_key_pkcs8: None,
        };
        save_pending_oauth_login(ctx.config, &pending)?;

        println!("Open this URL in your browser and authorize access:");
        println!("{authorize_url}");
        println!();

        let code = match crate::auth::openai_oauth::receive_loopback_code(
            &pkce.state,
            std::time::Duration::from_secs(180),
        )
        .await
        {
            Ok(code) => {
                clear_pending_oauth_login(ctx.config, "openai");
                code
            }
            Err(e) => {
                println!("Callback capture failed: {e}");
                println!(
                    "Run `zeroclaw auth paste-redirect --model-provider openai-codex --profile {profile}`"
                );
                return Ok(());
            }
        };

        let token_set =
            crate::auth::openai_oauth::exchange_code_for_tokens(ctx.client, &code, &pkce).await?;
        let account_id =
            crate::auth::openai_oauth::extract_account_id_from_jwt(&token_set.access_token)
                .or_else(|| {
                    token_set
                        .id_token
                        .as_deref()
                        .and_then(crate::auth::openai_oauth::extract_account_id_from_jwt)
                });
        ctx.auth_service
            .store_openai_tokens(profile, token_set, account_id, true)
            .await?;
        println!("Saved profile {profile}");
        println!("Active profile for openai-codex: {profile}");
        Ok(())
    }

    async fn paste_redirect(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile: &str,
        input: Option<&str>,
    ) -> Result<()> {
        let pending = load_pending_oauth_login(ctx.config, "openai")?.ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "oauth_provider": "openai",
                        "profile": profile,
                    })),
                "auth: no pending OpenAI login"
            );
            anyhow::Error::msg(
                "No pending OpenAI login found. Run `zeroclaw auth login --model-provider openai-codex` first.",
            )
        })?;
        if pending.profile != profile {
            anyhow::bail!(
                "Pending login profile mismatch: pending={}, requested={}",
                pending.profile,
                profile,
            );
        }
        let redirect_input = input.ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"oauth_provider": "openai"})),
                "auth: paste-redirect requires URL or code"
            );
            anyhow::Error::msg("paste-redirect requires the redirect URL or OAuth code")
        })?;
        let code =
            crate::auth::openai_oauth::parse_manual_code_input(redirect_input, &pending.state)?;
        let pkce = crate::auth::openai_oauth::PkceState {
            code_verifier: pending.code_verifier.clone(),
            code_challenge: String::new(),
            state: pending.state.clone(),
        };
        let token_set =
            crate::auth::openai_oauth::exchange_code_for_tokens(ctx.client, &code, &pkce).await?;
        let account_id =
            crate::auth::openai_oauth::extract_account_id_from_jwt(&token_set.access_token)
                .or_else(|| {
                    token_set
                        .id_token
                        .as_deref()
                        .and_then(crate::auth::openai_oauth::extract_account_id_from_jwt)
                });
        ctx.auth_service
            .store_openai_tokens(profile, token_set, account_id, true)
            .await?;
        clear_pending_oauth_login(ctx.config, "openai");
        println!("Saved profile {profile}");
        println!("Active profile for openai-codex: {profile}");
        Ok(())
    }

    async fn refresh_status(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile_override: Option<&str>,
    ) -> Result<RefreshStatus> {
        match ctx
            .auth_service
            .get_valid_openai_access_token(profile_override)
            .await
            .map_err(|error| codex_refresh_cli_error(error, ctx.format_cli))?
        {
            Some(_) => Ok(RefreshStatus::Refreshed {
                profile: profile_override.unwrap_or("default").to_string(),
            }),
            None => Ok(RefreshStatus::NoProfile),
        }
    }
}

fn codex_refresh_cli_error(error: anyhow::Error, format_cli: &CliFormatter) -> anyhow::Error {
    if error
        .downcast_ref::<openai_oauth::TokenRequestError>()
        .is_some_and(openai_oauth::TokenRequestError::refresh_token_reused)
    {
        let command =
            "zeroclaw auth login --model-provider openai-codex --import ~/.codex/auth.json";
        return anyhow::Error::msg(format_cli(
            "cli-auth-codex-refresh-reused",
            &[("command", command)],
            "This OpenAI Codex refresh token was already used. If you imported your Codex CLI login, run `{$command}` again. For a named profile, add `--profile <name>`. Otherwise, sign in again.",
        ));
    }
    error
}

// ── Gemini impl ────────────────────────────────────────────────────────

/// English fallback for `cli-auth-gemini-personal-account-warning`, printed
/// before every Gemini OAuth login. Consumer Code Assist is retired and a
/// personal Google login from a third-party tool risks account suspension.
const GEMINI_PERSONAL_ACCOUNT_WARNING: &str = concat!(
    "================================================================================\n",
    "WARNING: PERSONAL GOOGLE ACCOUNTS DO NOT WORK WITH THIS LOGIN\n",
    "================================================================================\n",
    "Google stopped serving Gemini Code Assist to Google AI free, Pro, and Ultra\n",
    "accounts on June 18, 2026, and suspends accounts that use a consumer Google\n",
    "login from third-party tools such as ZeroClaw. Do not sign in with a personal\n",
    "Google account here.\n",
    "\n",
    "Continue only with your own Google Cloud OAuth client and an account licensed\n",
    "for Gemini Code Assist Standard or Enterprise.\n",
    "\n",
    "For everything else, use one of:\n",
    "  - providers.models.gemini.<alias> with an API key\n",
    "  - providers.models.antigravity_cli.<alias> with a Gemini API key, Agent\n",
    "    Platform, or Gemini Enterprise\n",
    "================================================================================",
);

/// English fallback for `cli-auth-gemini-per-user-quota-notice`, printed
/// before a personal Google AI Ultra (`per_user_quota`) OAuth login.
const GEMINI_PER_USER_QUOTA_NOTICE: &str = concat!(
    "================================================================================\n",
    "GEMINI PERSONAL OAUTH (GOOGLE AI ULTRA 30-DAY PILOT — PER-USER QUOTA)\n",
    "================================================================================\n",
    "This login requests the `generative-language.peruserquota` scope using PKCE\n",
    "and RFC 9449 DPoP device-bound tokens, routing requests through\n",
    "`POST /v1beta/interactions:createPerUserQuota`.\n",
    "\n",
    "Requirements & Terms (https://aistudio.google.com/docs/google-ai-plan-in-other-apps):\n",
    "  - Google restricts this pilot to listed eligible apps, eligible personal\n",
    "    Google AI Ultra accounts, and Google-allowlisted Desktop OAuth clients.\n",
    "    ZeroClaw is not currently on Google's listed eligible-apps roster.\n",
    "  - Proceeding does not confer Google approval or make an unlisted app eligible.\n",
    "  - Pilot requests draw from a separate monthly third-party allowance and are\n",
    "    governed by Google's Unpaid Services data terms (prompts/code may be used\n",
    "    to improve models; do not route confidential enterprise code here).\n",
    "================================================================================",
);

pub struct GeminiFlow;

impl GeminiFlow {
    /// Locate the Gemini alias configuration for `profile`, falling back to
    /// the sole configured Gemini alias with `oauth_client_id` when the user
    /// runs `zeroclaw auth login --model-provider gemini` with the default
    /// profile name and only one Gemini OAuth alias exists.
    fn resolve_alias_entry<'a>(
        config: &'a Config,
        profile: &str,
    ) -> Option<&'a zeroclaw_config::schema::GeminiModelProviderConfig> {
        if let Some(exact) = config.providers.models.gemini.get(profile) {
            return Some(exact);
        }
        if profile == DEFAULT_PROFILE_NAME {
            let mut candidates = config.providers.models.gemini.values().filter(|cfg| {
                cfg.oauth_client_id
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|id| !id.is_empty())
            });
            if let Some(first) = candidates.next()
                && candidates.next().is_none()
            {
                return Some(first);
            }
        }
        None
    }

    /// Resolve OAuth mode and client credentials for `[providers.models.gemini.<profile>]`.
    ///
    /// - If `oauth_mode` is explicitly set, uses it.
    /// - If `oauth_mode` is unset and `oauth_client_secret` is unset, defaults
    ///   to `PerUserQuota` (public PKCE + RFC 9449 DPoP Desktop client).
    /// - If `oauth_mode` is unset and `oauth_client_secret` is set, preserves
    ///   backward-compatible `CodeAssist`.
    /// - `CodeAssist` requires both `oauth_client_id` and `oauth_client_secret`.
    /// - `PerUserQuota` requires `oauth_client_id`; `oauth_client_secret` is
    ///   optional because PKCE + DPoP Desktop clients may be public clients.
    fn alias_oauth_config<'a>(
        config: &'a Config,
        profile: &str,
        format_cli: Option<CliTextFormatter<'_>>,
    ) -> Result<(
        zeroclaw_config::schema::GeminiOAuthMode,
        &'a str,
        Option<&'a str>,
    )> {
        let cli_msg = |key: &str, args: &[(&str, &str)], fallback: String| -> String {
            match format_cli {
                Some(fmt) => fmt(key, args, &fallback),
                None => fallback,
            }
        };

        let alias_cfg = Self::resolve_alias_entry(config, profile).ok_or_else(|| {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "oauth_provider": "gemini",
                        "profile": profile,
                        "missing": "alias_cfg",
                    })),
                "auth: gemini OAuth missing alias config"
            );
            anyhow::Error::msg(cli_msg(
                "cli-auth-gemini-missing-alias-config",
                &[("profile", profile)],
                format!(
                    "Gemini OAuth requires `oauth_client_id` on `[providers.models.gemini.{profile}]`.\n\
                     Configure a Google-allowlisted Desktop OAuth client for the personal Ultra pilot:\n\
                       zeroclaw config set providers.models.gemini.{profile}.auth_mode o_auth\n\
                       zeroclaw config set providers.models.gemini.{profile}.oauth_mode per_user_quota\n\
                       zeroclaw config set providers.models.gemini.{profile}.oauth_client_id <client-id>\n\
                     Or import an existing credentials file:\n\
                       zeroclaw auth login --model-provider gemini --profile {profile} --import ~/.gemini/oauth_creds.json"
                ),
            ))
        })?;
        let client_id = alias_cfg
            .oauth_client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ::zeroclaw_log::record!(
                    ERROR,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(::serde_json::json!({
                            "oauth_provider": "gemini",
                            "profile": profile,
                            "missing": "oauth_client_id",
                        })),
                    "auth: gemini OAuth missing oauth_client_id"
                );
                anyhow::Error::msg(cli_msg(
                    "cli-auth-gemini-missing-client-id",
                    &[("profile", profile)],
                    format!(
                        "Gemini OAuth requires `oauth_client_id` on `[providers.models.gemini.{profile}]`. \
                         Set it with `zeroclaw config set providers.models.gemini.{profile}.oauth_client_id <client-id>`, \
                         or import existing credentials with `--import <path>`."
                    ),
                ))
            })?;
        let client_secret = alias_cfg
            .oauth_client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let oauth_mode = alias_cfg.oauth_mode.unwrap_or_else(|| {
            if client_secret.is_some() {
                zeroclaw_config::schema::GeminiOAuthMode::CodeAssist
            } else {
                zeroclaw_config::schema::GeminiOAuthMode::PerUserQuota
            }
        });
        if oauth_mode == zeroclaw_config::schema::GeminiOAuthMode::CodeAssist
            && client_secret.is_none()
        {
            ::zeroclaw_log::record!(
                ERROR,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "oauth_provider": "gemini",
                        "profile": profile,
                        "missing": "oauth_client_secret",
                    })),
                "auth: gemini OAuth missing oauth_client_secret"
            );
            anyhow::bail!(
                "{}",
                cli_msg(
                    "cli-auth-gemini-code-assist-missing-secret",
                    &[("profile", profile)],
                    format!(
                        "Gemini Code Assist OAuth requires `oauth_client_secret` on `[providers.models.gemini.{profile}]`. \
                         For personal Google AI Ultra OAuth (public PKCE+DPoP client), set `oauth_mode = \"per_user_quota\"`."
                    ),
                )
            );
        }
        Ok((oauth_mode, client_id, client_secret))
    }
}

#[async_trait::async_trait]
impl AuthProviderFlow for GeminiFlow {
    async fn login(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile: &str,
        device_code: bool,
        import: Option<&std::path::Path>,
    ) -> Result<()> {
        if let Some(import_path) = import {
            let alias_cfg = Self::resolve_alias_entry(ctx.config, profile);
            let fallback_client_id = alias_cfg.and_then(|cfg| cfg.oauth_client_id.as_deref());
            let alias_is_per_user_quota = alias_cfg.is_some_and(|cfg| {
                cfg.oauth_mode == Some(zeroclaw_config::schema::GeminiOAuthMode::PerUserQuota)
            });
            let parsed = crate::auth::gemini_oauth::parse_gemini_import_file(
                import_path,
                profile,
                fallback_client_id,
                Some(ctx.format_cli),
            )?;
            crate::auth::gemini_oauth::confirm_gemini_pilot_import_stdio(
                &parsed,
                import_path,
                profile,
                alias_is_per_user_quota,
                ctx.assume_yes,
                Some(ctx.format_cli),
            )
            .await?;
            crate::auth::gemini_oauth::store_parsed_gemini_import(
                ctx.auth_service,
                profile,
                parsed,
            )
            .await?;
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-gemini-imported",
                    &[("path", &import_path.display().to_string())],
                    "Imported Gemini auth profile"
                )
            );
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-active-for",
                    &[("provider", "gemini"), ("profile", profile)],
                    "Active profile"
                )
            );
            return Ok(());
        }
        let (oauth_mode, client_id, client_secret) =
            Self::alias_oauth_config(ctx.config, profile, Some(ctx.format_cli))?;
        let scopes = crate::auth::gemini_oauth::scopes_for_oauth_mode(oauth_mode);
        let is_per_user_quota =
            oauth_mode == zeroclaw_config::schema::GeminiOAuthMode::PerUserQuota;

        if is_per_user_quota {
            eprintln!(
                "{}",
                ctx.cli_text(
                    "cli-auth-gemini-per-user-quota-notice",
                    &[],
                    GEMINI_PER_USER_QUOTA_NOTICE
                )
            );
        } else {
            eprintln!(
                "{}",
                ctx.cli_text(
                    "cli-auth-gemini-personal-account-warning",
                    &[],
                    GEMINI_PERSONAL_ACCOUNT_WARNING
                )
            );
        }

        if device_code && is_per_user_quota {
            anyhow::bail!(
                "{}",
                ctx.cli_text(
                    "cli-auth-gemini-per-user-quota-no-device-code",
                    &[("profile", profile)],
                    "Gemini `per_user_quota` OAuth requires the browser PKCE + RFC 9449 DPoP flow \
                     (Google's device-code grant does not support DPoP key binding). \
                     Run `zeroclaw auth login --model-provider gemini` without `--device-code`, \
                     or use `zeroclaw auth paste-redirect --model-provider gemini` on headless hosts."
                )
            );
        }

        if device_code {
            match crate::auth::gemini_oauth::start_device_code_flow_with_scopes(
                ctx.client, client_id, scopes,
            )
            .await
            {
                Ok(device) => {
                    println!(
                        "{}",
                        ctx.cli_text(
                            "cli-auth-gemini-device-code-started",
                            &[],
                            "Google/Gemini device-code login started."
                        )
                    );
                    println!(
                        "{}",
                        ctx.cli_text(
                            "cli-auth-oauth-visit",
                            &[("uri", &device.verification_uri)],
                            "Visit"
                        )
                    );
                    println!(
                        "{}",
                        ctx.cli_text(
                            "cli-auth-oauth-code",
                            &[("code", &device.user_code)],
                            "Code"
                        )
                    );
                    if let Some(uri_complete) = &device.verification_uri_complete {
                        println!(
                            "{}",
                            ctx.cli_text(
                                "cli-auth-oauth-fast-link",
                                &[("uri", uri_complete)],
                                "Fast link"
                            )
                        );
                    }
                    let token_set = crate::auth::gemini_oauth::poll_device_code_tokens(
                        ctx.client,
                        client_id,
                        client_secret.unwrap_or(""),
                        &device,
                    )
                    .await?;
                    let account_id = token_set
                        .id_token
                        .as_deref()
                        .and_then(crate::auth::gemini_oauth::extract_account_email_from_id_token);
                    ctx.auth_service
                        .store_gemini_tokens(profile, token_set, account_id, true)
                        .await?;
                    println!(
                        "{}",
                        ctx.cli_text("cli-auth-saved", &[("profile", profile)], "Saved profile")
                    );
                    println!(
                        "{}",
                        ctx.cli_text(
                            "cli-auth-active-for",
                            &[("provider", "gemini"), ("profile", profile)],
                            "Active profile"
                        )
                    );
                    return Ok(());
                }
                Err(e) => {
                    println!("Device-code flow unavailable: {e}. Falling back to browser flow.");
                }
            }
        }

        let pkce = crate::auth::gemini_oauth::generate_pkce_state();
        let dpop_key = if is_per_user_quota {
            Some(crate::auth::dpop::DpopKeyPair::generate()?)
        } else {
            None
        };
        let authorize_url = crate::auth::gemini_oauth::build_authorize_url_with_options(
            client_id,
            &pkce,
            scopes,
            dpop_key.as_ref().map(crate::auth::dpop::DpopKeyPair::jkt),
        )?;

        let pending = PendingOAuthLogin {
            model_provider: "gemini".into(),
            profile: profile.to_string(),
            code_verifier: pkce.code_verifier.clone(),
            state: pkce.state.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
            dpop_private_key_pkcs8: dpop_key
                .as_ref()
                .map(crate::auth::dpop::DpopKeyPair::to_pkcs8_b64),
        };
        save_pending_oauth_login(ctx.config, &pending)?;

        println!(
            "{}",
            ctx.cli_text(
                "cli-auth-gemini-open-oauth-url",
                &[],
                "Open this Google/Gemini OAuth URL in your browser and authorize access:"
            )
        );
        println!("{authorize_url}");
        println!();

        let code = match crate::auth::gemini_oauth::receive_loopback_code(
            &pkce.state,
            std::time::Duration::from_secs(180),
        )
        .await
        {
            Ok(code) => {
                clear_pending_oauth_login(ctx.config, "gemini");
                code
            }
            Err(e) => {
                let err_str = e.to_string();
                println!(
                    "{}",
                    ctx.cli_text(
                        "cli-auth-callback-capture-failed",
                        &[("error", &err_str)],
                        "Callback capture failed"
                    )
                );
                println!(
                    "{}",
                    ctx.cli_text(
                        "cli-auth-run-paste-redirect",
                        &[("provider", "gemini"), ("profile", profile)],
                        "Run `zeroclaw auth paste-redirect`"
                    )
                );
                return Ok(());
            }
        };

        let token_set = crate::auth::gemini_oauth::exchange_code_for_tokens_with_options(
            ctx.client,
            crate::auth::gemini_oauth::GOOGLE_OAUTH_TOKEN_URL,
            client_id,
            client_secret,
            &code,
            &pkce,
            dpop_key.as_ref(),
        )
        .await?;
        let account_id = token_set
            .id_token
            .as_deref()
            .and_then(crate::auth::gemini_oauth::extract_account_email_from_id_token);
        ctx.auth_service
            .store_gemini_tokens(profile, token_set, account_id, true)
            .await?;
        clear_pending_oauth_login(ctx.config, "gemini");
        println!(
            "{}",
            ctx.cli_text("cli-auth-saved", &[("profile", profile)], "Saved profile")
        );
        println!(
            "{}",
            ctx.cli_text(
                "cli-auth-active-for",
                &[("provider", "gemini"), ("profile", profile)],
                "Active profile"
            )
        );
        Ok(())
    }

    async fn paste_redirect(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile: &str,
        input: Option<&str>,
    ) -> Result<()> {
        let (_oauth_mode, client_id, client_secret) =
            Self::alias_oauth_config(ctx.config, profile, Some(ctx.format_cli))?;
        let pending = load_pending_oauth_login(ctx.config, "gemini")?.ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({
                        "oauth_provider": "gemini",
                        "profile": profile,
                    })),
                "auth: no pending Gemini login"
            );
            anyhow::Error::msg(ctx.cli_text(
                "cli-auth-gemini-no-pending-login",
                &[],
                "No pending Gemini login found. Run `zeroclaw auth login --model-provider gemini` first.",
            ))
        })?;
        if pending.profile != profile {
            anyhow::bail!(
                "Pending login profile mismatch: pending={}, requested={}",
                pending.profile,
                profile,
            );
        }
        let redirect_input = input.ok_or_else(|| {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                    .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                    .with_attrs(::serde_json::json!({"oauth_provider": "gemini"})),
                "auth: paste-redirect requires URL or code"
            );
            anyhow::Error::msg(ctx.cli_text(
                "cli-auth-paste-redirect-requires-input",
                &[],
                "paste-redirect requires the redirect URL or OAuth code",
            ))
        })?;
        let code =
            crate::auth::gemini_oauth::parse_manual_code_input(redirect_input, &pending.state)?;
        let pkce = crate::auth::gemini_oauth::PkceState {
            code_verifier: pending.code_verifier.clone(),
            code_challenge: String::new(),
            state: pending.state.clone(),
        };
        let dpop_key = pending
            .dpop_private_key_pkcs8
            .as_deref()
            .map(crate::auth::dpop::DpopKeyPair::from_pkcs8_b64)
            .transpose()?;
        let token_set = crate::auth::gemini_oauth::exchange_code_for_tokens_with_options(
            ctx.client,
            crate::auth::gemini_oauth::GOOGLE_OAUTH_TOKEN_URL,
            client_id,
            client_secret,
            &code,
            &pkce,
            dpop_key.as_ref(),
        )
        .await?;
        let account_id = token_set
            .id_token
            .as_deref()
            .and_then(crate::auth::gemini_oauth::extract_account_email_from_id_token);
        ctx.auth_service
            .store_gemini_tokens(profile, token_set, account_id, true)
            .await?;
        clear_pending_oauth_login(ctx.config, "gemini");
        println!(
            "{}",
            ctx.cli_text("cli-auth-saved", &[("profile", profile)], "Saved profile")
        );
        println!(
            "{}",
            ctx.cli_text(
                "cli-auth-active-for",
                &[("provider", "gemini"), ("profile", profile)],
                "Active profile"
            )
        );
        Ok(())
    }

    async fn refresh_status(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile_override: Option<&str>,
    ) -> Result<RefreshStatus> {
        let alias_name = profile_override.unwrap_or(DEFAULT_PROFILE_NAME);
        let alias_cfg = Self::resolve_alias_entry(ctx.config, alias_name);
        let client_id = alias_cfg
            .and_then(|c| c.oauth_client_id.as_deref())
            .unwrap_or("");
        let client_secret = alias_cfg
            .and_then(|c| c.oauth_client_secret.as_deref())
            .unwrap_or("");
        match ctx
            .auth_service
            .get_valid_gemini_credentials(profile_override, client_id, client_secret)
            .await?
        {
            Some(_) => Ok(RefreshStatus::Refreshed {
                profile: alias_name.to_string(),
            }),
            None => Ok(RefreshStatus::NoProfile),
        }
    }
}

pub struct AnthropicFlow;

impl AuthProviderFlow for AnthropicFlow {}

// ── xAI impl ───────────────────────────────────────────────────────────

pub struct XaiFlow;

#[async_trait::async_trait]
impl AuthProviderFlow for XaiFlow {
    async fn login(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile: &str,
        device_code: bool,
        import: Option<&std::path::Path>,
    ) -> Result<()> {
        if let Some(import_path) = import {
            crate::auth::xai_oauth::import_grok_auth_profile(
                ctx.auth_service,
                profile,
                import_path,
            )
            .await?;
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-xai-imported",
                    &[("path", &import_path.display().to_string())],
                    "Imported xAI auth profile"
                )
            );
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-active-for",
                    &[("provider", "xai"), ("profile", profile)],
                    "Active profile"
                )
            );
            return Ok(());
        }

        if device_code {
            let discovery = crate::auth::xai_oauth::fetch_device_code_discovery(ctx.client).await?;
            let device = crate::auth::xai_oauth::start_device_code_flow(
                ctx.client,
                &discovery.device_authorization_endpoint,
            )
            .await?;
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-xai-device-code-started",
                    &[],
                    "xAI device-code login started."
                )
            );
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-oauth-visit",
                    &[("uri", &device.verification_uri)],
                    "Visit"
                )
            );
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-oauth-code",
                    &[("code", &device.user_code)],
                    "Code"
                )
            );
            if let Some(uri_complete) = &device.verification_uri_complete {
                println!(
                    "{}",
                    ctx.cli_text(
                        "cli-auth-oauth-fast-link",
                        &[("uri", uri_complete)],
                        "Fast link"
                    )
                );
            }
            let token_set = crate::auth::xai_oauth::poll_device_code_tokens(
                ctx.client,
                &discovery.token_endpoint,
                &device,
            )
            .await?;
            let account_id = token_set
                .id_token
                .as_deref()
                .or(Some(token_set.access_token.as_str()))
                .and_then(crate::auth::xai_oauth::extract_account_id_from_jwt);
            ctx.auth_service
                .store_xai_tokens(profile, token_set, account_id, true)
                .await?;
            println!(
                "{}",
                ctx.cli_text("cli-auth-saved", &[("profile", profile)], "Saved profile")
            );
            println!(
                "{}",
                ctx.cli_text(
                    "cli-auth-active-for",
                    &[("provider", "xai"), ("profile", profile)],
                    "Active profile"
                )
            );
            return Ok(());
        }

        let discovery = crate::auth::xai_oauth::fetch_oauth_discovery(ctx.client).await?;
        let pkce = crate::auth::xai_oauth::generate_pkce_state();
        let authorize_url =
            crate::auth::xai_oauth::build_authorize_url(&discovery.authorization_endpoint, &pkce);

        let pending = PendingOAuthLogin {
            model_provider: "xai".into(),
            profile: profile.to_string(),
            code_verifier: pkce.code_verifier.clone(),
            state: pkce.state.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
            dpop_private_key_pkcs8: None,
        };
        save_pending_oauth_login(ctx.config, &pending)?;

        println!(
            "{}",
            ctx.cli_text(
                "cli-auth-xai-open-oauth-url",
                &[],
                "Open this xAI OAuth URL in your browser and authorize access:"
            )
        );
        println!("{authorize_url}");
        println!();

        let code = match crate::auth::xai_oauth::receive_loopback_code(
            &pkce.state,
            std::time::Duration::from_secs(300),
        )
        .await
        {
            Ok(code) => {
                clear_pending_oauth_login(ctx.config, "xai");
                code
            }
            Err(e) => {
                println!(
                    "{}",
                    ctx.cli_text(
                        "cli-auth-callback-capture-failed",
                        &[("error", &e.to_string())],
                        "Callback capture failed"
                    )
                );
                println!(
                    "{}",
                    ctx.cli_text(
                        "cli-auth-run-paste-redirect",
                        &[("provider", "xai"), ("profile", profile)],
                        "Run paste-redirect"
                    )
                );
                return Ok(());
            }
        };

        let token_set = crate::auth::xai_oauth::exchange_code_for_tokens(
            ctx.client,
            &discovery.token_endpoint,
            &code,
            &pkce,
        )
        .await?;
        let account_id = token_set
            .id_token
            .as_deref()
            .or(Some(token_set.access_token.as_str()))
            .and_then(crate::auth::xai_oauth::extract_account_id_from_jwt);
        ctx.auth_service
            .store_xai_tokens(profile, token_set, account_id, true)
            .await?;
        println!(
            "{}",
            ctx.cli_text("cli-auth-saved", &[("profile", profile)], "Saved profile")
        );
        println!(
            "{}",
            ctx.cli_text(
                "cli-auth-active-for",
                &[("provider", "xai"), ("profile", profile)],
                "Active profile"
            )
        );
        Ok(())
    }

    async fn paste_redirect(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile: &str,
        input: Option<&str>,
    ) -> Result<()> {
        let pending = load_pending_oauth_login(ctx.config, "xai")?.ok_or_else(|| {
            anyhow::Error::msg(ctx.cli_text(
                "cli-auth-xai-no-pending-login",
                &[],
                "No pending xAI login found. Run `zeroclaw auth login --model-provider xai` first.",
            ))
        })?;
        if pending.profile != profile {
            anyhow::bail!(
                "Pending login profile mismatch: pending={}, requested={}",
                pending.profile,
                profile,
            );
        }
        let redirect_input = input.ok_or_else(|| {
            anyhow::Error::msg(ctx.cli_text(
                "cli-auth-paste-redirect-requires-input",
                &[],
                "paste-redirect requires the redirect URL or OAuth code",
            ))
        })?;
        let discovery = crate::auth::xai_oauth::fetch_oauth_discovery(ctx.client).await?;
        let code =
            crate::auth::xai_oauth::parse_code_from_redirect(redirect_input, Some(&pending.state))?;
        let pkce = crate::auth::xai_oauth::restore_pkce_state(
            pending.code_verifier.clone(),
            pending.state.clone(),
        );
        let token_set = crate::auth::xai_oauth::exchange_code_for_tokens(
            ctx.client,
            &discovery.token_endpoint,
            &code,
            &pkce,
        )
        .await?;
        let account_id = token_set
            .id_token
            .as_deref()
            .or(Some(token_set.access_token.as_str()))
            .and_then(crate::auth::xai_oauth::extract_account_id_from_jwt);
        ctx.auth_service
            .store_xai_tokens(profile, token_set, account_id, true)
            .await?;
        clear_pending_oauth_login(ctx.config, "xai");
        println!(
            "{}",
            ctx.cli_text("cli-auth-saved", &[("profile", profile)], "Saved profile")
        );
        println!(
            "{}",
            ctx.cli_text(
                "cli-auth-active-for",
                &[("provider", "xai"), ("profile", profile)],
                "Active profile"
            )
        );
        Ok(())
    }

    async fn refresh_status(
        &self,
        ctx: &AuthFlowContext<'_>,
        profile_override: Option<&str>,
    ) -> Result<RefreshStatus> {
        match ctx
            .auth_service
            .get_valid_xai_access_token(profile_override)
            .await?
        {
            Some(_) => Ok(RefreshStatus::Refreshed {
                profile: profile_override.unwrap_or("default").to_string(),
            }),
            None => Ok(RefreshStatus::NoProfile),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::profiles::{AuthProfile, AuthProfileKind};
    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn credential_refresh_error_preserves_chain_without_duplicate_message() {
        let source = anyhow::Error::msg("token endpoint unavailable")
            .context("OAuth refresh failed (HTTP 503)");
        let expected = format!("{source:#}");
        let error = anyhow::Error::new(ProviderCredentialRefreshError::new(source));
        let marker = error
            .downcast_ref::<ProviderCredentialRefreshError>()
            .expect("refresh failure must remain typed");

        assert_eq!(format!("{error:#}"), expected);
        assert_eq!(
            format!("{:#}", anyhow::Error::new(marker.clone())),
            expected
        );
    }

    #[test]
    fn normalize_provider_aliases() {
        assert_eq!(normalize_model_provider("codex").unwrap(), "openai-codex");
        assert_eq!(normalize_model_provider("claude").unwrap(), "anthropic");
        assert_eq!(normalize_model_provider("openai").unwrap(), "openai");
    }

    #[test]
    fn select_profile_prefers_override_then_active_then_default() {
        let mut data = AuthProfilesData::default();
        let id_active = profile_id("openai-codex", "work");
        let id_default = profile_id("openai-codex", "default");

        data.profiles.insert(
            id_default.clone(),
            AuthProfile {
                id: id_default.clone(),
                model_provider: "openai-codex".into(),
                profile_name: "default".into(),
                kind: AuthProfileKind::Token,
                account_id: None,
                workspace_id: None,
                token_set: None,
                token: Some("x".into()),
                metadata: std::collections::BTreeMap::default(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        );
        data.profiles.insert(
            id_active.clone(),
            AuthProfile {
                id: id_active.clone(),
                model_provider: "openai-codex".into(),
                profile_name: "work".into(),
                kind: AuthProfileKind::Token,
                account_id: None,
                workspace_id: None,
                token_set: None,
                token: Some("y".into()),
                metadata: std::collections::BTreeMap::default(),
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
            },
        );

        data.active_profiles
            .insert("openai-codex".into(), id_active.clone());

        assert_eq!(
            select_profile_id(&data, "openai-codex", Some("default")),
            Some(id_default)
        );
        assert_eq!(
            select_profile_id(&data, "openai-codex", None),
            Some(id_active)
        );
    }

    #[tokio::test]
    async fn get_profile_rejects_an_explicit_profile_owned_by_another_provider() {
        let temp = tempfile::tempdir().expect("temp auth dir");
        let auth = AuthService::new(temp.path(), false);
        auth.store_model_provider_token(
            "openai-codex",
            "default",
            "token",
            std::collections::HashMap::new(),
            true,
        )
        .await
        .expect("store profile");

        let error = auth
            .get_profile("anthropic", Some("openai-codex:default"))
            .await
            .expect_err("cross-provider profile lookup must fail closed");
        assert!(error.to_string().contains("belongs to model_provider"));
    }

    #[tokio::test]
    async fn get_profile_readers_preserve_owner_error_before_name_check() {
        let temp = tempfile::tempdir().unwrap();
        let raw = serde_json::json!({"profiles":{"anthropic:subscription":{
            "model_provider":"openai-codex", "profile_name":"other", "kind":"token", "token":"synthetic-private-token"
        }}});
        std::fs::write(
            temp.path().join("auth-profiles.json"),
            serde_json::to_vec(&raw).unwrap(),
        )
        .unwrap();
        let auth = AuthService::new(temp.path(), false);
        let general = auth
            .get_profile("anthropic", Some("subscription"))
            .await
            .unwrap_err();
        let exact = auth
            .get_profile_by_name("anthropic", "subscription")
            .await
            .unwrap_err();
        let expected =
            "Profile anthropic:subscription belongs to model_provider openai-codex, not anthropic";
        assert_eq!(general.to_string(), expected);
        assert_eq!(exact.to_string(), expected);
        assert!(
            auth.get_profile("anthropic", Some("absent"))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            auth.get_profile_by_name("anthropic", "absent")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn get_profile_by_name_rejects_whitespace_that_would_change_the_profile_id() {
        let temp = tempfile::tempdir().expect("temp auth dir");
        let auth = AuthService::new(temp.path(), false);
        auth.store_model_provider_token(
            "anthropic",
            "work",
            "token",
            std::collections::HashMap::new(),
            true,
        )
        .await
        .expect("store profile");

        let error = auth
            .get_profile_by_name("anthropic", " work")
            .await
            .expect_err("exact-name lookup must reject a selector that trims to another profile");
        assert!(
            error.to_string().contains("leading or trailing whitespace"),
            "the failed lookup must describe the exact-name boundary: {error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn get_profile_by_name_refuses_unsafe_state_dir_before_lock() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o1777)).unwrap();
        let auth = AuthService::new(temp.path(), true);
        let error = auth
            .get_profile_by_name("anthropic", "work")
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("sticky"));
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn get_profile_by_name_rejects_a_stored_name_padded_by_the_setup_writer() {
        let temp = tempfile::tempdir().unwrap();
        let auth = AuthService::new(temp.path(), false);
        auth.store_model_provider_token(
            "anthropic",
            " subscription ",
            "synthetic-private-token",
            HashMap::new(),
            true,
        )
        .await
        .unwrap();
        let error = auth
            .get_profile_by_name("anthropic", "subscription")
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("\" subscription \""), "{message}");
        assert!(message.contains("not \"subscription\""), "{message}");
        assert!(!message.contains("synthetic-private-token"));
    }

    #[tokio::test]
    async fn get_profile_by_name_rejects_a_contradictory_persisted_name() {
        let temp = tempfile::tempdir().unwrap();
        let raw = serde_json::json!({"profiles":{"anthropic:subscription":{
            "model_provider":"anthropic", "profile_name":"other", "kind":"token", "token":"synthetic-private-token"
        }}});
        std::fs::write(
            temp.path().join("auth-profiles.json"),
            serde_json::to_vec(&raw).unwrap(),
        )
        .unwrap();
        let auth = AuthService::new(temp.path(), false);
        let message = auth
            .get_profile_by_name("anthropic", "subscription")
            .await
            .unwrap_err()
            .to_string();
        assert!(message.contains("\"other\""), "{message}");
        assert!(message.contains("not \"subscription\""), "{message}");
        assert!(!message.contains("synthetic-private-token"));
    }

    #[tokio::test]
    async fn get_profile_by_name_returns_an_exactly_named_profile() {
        let temp = tempfile::tempdir().unwrap();
        let auth = AuthService::new(temp.path(), true);
        auth.store_model_provider_token(
            "anthropic",
            "subscription",
            "synthetic-token",
            HashMap::new(),
            false,
        )
        .await
        .unwrap();
        let profile = auth
            .get_profile_by_name("anthropic", "subscription")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(profile.profile_name, "subscription");
        assert_eq!(profile.token.as_deref(), Some("synthetic-token"));
        assert!(
            auth.load_profiles()
                .await
                .unwrap()
                .active_profiles
                .is_empty()
        );
    }

    #[tokio::test]
    async fn get_profile_keeps_general_selection_for_padded_names() {
        let temp = tempfile::tempdir().unwrap();
        let auth = AuthService::new(temp.path(), false);
        auth.store_model_provider_token(
            "anthropic",
            " subscription ",
            "synthetic-token",
            HashMap::new(),
            true,
        )
        .await
        .unwrap();
        let profile = auth
            .get_profile("anthropic", Some("subscription"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(profile.profile_name, " subscription ");
        assert_eq!(profile.token.as_deref(), Some("synthetic-token"));
    }

    #[tokio::test]
    async fn email_oauth_refresh_retries_transient_failure() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/token",
            post({
                let attempts = Arc::clone(&attempts);
                move || {
                    let attempts = Arc::clone(&attempts);
                    async move {
                        let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                        if attempt == 0 {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "temporary provider failure",
                            )
                                .into_response();
                        }

                        Json(serde_json::json!({
                            "access_token": "fresh-email-token",
                            "expires_in": 3600,
                            "token_type": "Bearer"
                        }))
                        .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind token server");
        let addr = listener.local_addr().expect("token server addr");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve token server");
        });

        let temp = tempfile::tempdir().expect("temp auth dir");
        let auth = AuthService::new(temp.path(), false);
        auth.store_email_oauth2_tokens(
            "email.test",
            DEFAULT_PROFILE_NAME,
            expired_email_tokens("stale-email-token", "refresh-email-token"),
        )
        .await
        .expect("store email tokens");

        let token = auth
            .get_valid_email_oauth2_token(
                "email.test",
                None,
                &format!("http://{addr}/token"),
                "email-client",
                &["offline_access".to_string()],
            )
            .await
            .expect("refresh should recover after retry");

        assert_eq!(token.as_deref(), Some("fresh-email-token"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        server.abort();
    }

    #[tokio::test]
    async fn email_oauth_refresh_does_not_retry_permanent_failure() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/token",
            post(email_oauth_permanent_failure_handler).with_state(Arc::clone(&attempts)),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind token server");
        let addr = listener.local_addr().expect("token server addr");
        let server = zeroclaw_spawn::spawn!(async move {
            axum::serve(listener, app)
                .await
                .expect("serve token server");
        });

        let temp = tempfile::tempdir().expect("temp auth dir");
        let auth = AuthService::new(temp.path(), false);
        auth.store_email_oauth2_tokens(
            "email.test",
            DEFAULT_PROFILE_NAME,
            expired_email_tokens("stale-email-token", "invalid-refresh-token"),
        )
        .await
        .expect("store email tokens");

        let err = auth
            .get_valid_email_oauth2_token(
                "email.test",
                None,
                &format!("http://{addr}/token"),
                "email-client",
                &["offline_access".to_string()],
            )
            .await
            .expect_err("invalid refresh token should fail explicitly");

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        let message = err.to_string();
        assert!(
            message.contains("400 Bad Request") || message.contains("invalid_grant"),
            "unexpected error: {message}"
        );

        server.abort();
    }

    #[test]
    fn oauth_refresh_classifier_keeps_permanent_and_transient_errors_separate() {
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            r#"Email OAuth2 token request failed (400 Bad Request): {"error":"invalid_grant"}"#
        )));
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "Email OAuth2 token request failed (401 Unauthorized): invalid client"
        )));
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "Google OAuth refresh error (400 Bad Request): invalid_request"
        )));
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "Google OAuth refresh error (401 Unauthorized): invalid_client - server_error in description"
        )));
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "OAuth refresh failed (401 Unauthorized): server_error"
        )));
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "OAuth refresh failed (403 Forbidden): temporarily_unavailable"
        )));
        assert!(!is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "OAuth refresh failed (408 Request Timeout): retry later"
        )));
        assert!(!is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "Email OAuth2 token request failed (429 Too Many Requests): retry later"
        )));
        assert!(!is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "OAuth refresh failed (500 Internal Server Error): retry later"
        )));
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "OAuth refresh failed (499 <unknown status code>): retry later"
        )));
        assert!(!is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            r#"Email OAuth2 token request failed (400 Bad Request): {"error":"temporarily_unavailable"}"#
        )));
        assert!(is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "OAuth refresh failed after 500 ms: invalid_grant"
        )));
        assert!(!is_non_retryable_oauth_refresh_error(&anyhow::Error::msg(
            "Failed to refresh email OAuth2 token: connection reset"
        )));

        let malformed =
            serde_json::from_str::<serde_json::Value>("{").expect_err("fixture must be malformed");
        assert!(is_non_retryable_oauth_refresh_error(
            &anyhow::Error::new(malformed).context("Failed to parse Gemini refresh response")
        ));
    }

    #[tokio::test]
    async fn shared_oauth_refresh_policy_stops_after_permanent_failure() {
        let attempts = AtomicUsize::new(0);

        let error = refresh_oauth_access_token_with_retries(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async { anyhow::bail!("invalid_grant") }
            },
            |_| {},
        )
        .await
        .expect_err("permanent OAuth failure must be returned");

        assert_eq!(error.to_string(), "invalid_grant");
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shared_oauth_refresh_policy_retries_mixed_signal_retryable_statuses() {
        for message in [
            r#"OAuth refresh failed (408 Request Timeout): {"error":"invalid_grant"}"#,
            r#"OAuth refresh failed (429 Too Many Requests): {"error":"invalid_grant"}"#,
            r#"OAuth refresh failed (500 Internal Server Error): {"error":"invalid_grant","error_description":"authentication failed"}"#,
            r#"OAuth refresh failed (520 <unknown status code>): {"error":"invalid_grant"}"#,
        ] {
            let attempts = AtomicUsize::new(0);

            let error = refresh_oauth_access_token_with_retries(
                || {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    let message = message.to_string();
                    async move { anyhow::bail!(message) }
                },
                |_| {},
            )
            .await
            .expect_err("mixed-signal retryable errors must exhaust the retry budget");

            assert_eq!(error.to_string(), message);
            assert_eq!(attempts.load(Ordering::SeqCst), 3, "message: {message}");
        }
    }

    #[tokio::test]
    async fn shared_oauth_refresh_policy_rejects_empty_access_token_without_retry() {
        let attempts = AtomicUsize::new(0);

        let error = refresh_oauth_access_token_with_retries(
            || {
                attempts.fetch_add(1, Ordering::SeqCst);
                async {
                    Ok(TokenSet {
                        access_token: "   ".to_string(),
                        refresh_token: None,
                        id_token: None,
                        expires_at: None,
                        token_type: None,
                        scope: None,
                        dpop_private_key_pkcs8: None,
                        oauth_client_id: None,
                        oauth_client_secret: None,
                    })
                }
            },
            |_| {},
        )
        .await
        .expect_err("empty access token must fail permanently");

        assert!(error.to_string().contains("access_token is empty"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    async fn email_oauth_permanent_failure_handler(
        State(attempts): State<Arc<AtomicUsize>>,
    ) -> impl IntoResponse {
        attempts.fetch_add(1, Ordering::SeqCst);
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "refresh token is invalid"
            })),
        )
    }

    fn expired_email_tokens(access_token: &str, refresh_token: &str) -> TokenSet {
        TokenSet {
            access_token: access_token.to_string(),
            refresh_token: Some(refresh_token.to_string()),
            id_token: None,
            expires_at: Some(chrono::Utc::now() - chrono::Duration::minutes(5)),
            token_type: Some("Bearer".to_string()),
            scope: Some("offline_access".to_string()),
            dpop_private_key_pkcs8: None,
            oauth_client_id: None,
            oauth_client_secret: None,
        }
    }

    #[test]
    fn gemini_flow_alias_config_infers_per_user_quota_and_resolves_single_alias() {
        let mut config = Config::default();
        config.providers.models.gemini.insert(
            "ultra".to_string(),
            zeroclaw_config::schema::GeminiModelProviderConfig {
                oauth_client_id: Some("desktop-client.apps.googleusercontent.com".into()),
                ..Default::default()
            },
        );

        // `zeroclaw auth login --model-provider gemini` (default profile) falls
        // back to the sole configured Gemini OAuth alias and infers public
        // PKCE+DPoP `PerUserQuota` when `oauth_client_secret` is unset.
        let (mode, client_id, secret) = GeminiFlow::alias_oauth_config(&config, "default", None)
            .expect("single alias fallback");
        assert_eq!(mode, zeroclaw_config::schema::GeminiOAuthMode::PerUserQuota);
        assert_eq!(client_id, "desktop-client.apps.googleusercontent.com");
        assert_eq!(secret, None);

        // Explicit secret without explicit oauth_mode preserves CodeAssist.
        config.providers.models.gemini.insert(
            "enterprise".to_string(),
            zeroclaw_config::schema::GeminiModelProviderConfig {
                oauth_client_id: Some("corp-client".into()),
                oauth_client_secret: Some("corp-secret".into()),
                ..Default::default()
            },
        );
        let (corp_mode, corp_id, corp_secret) =
            GeminiFlow::alias_oauth_config(&config, "enterprise", None).expect("enterprise alias");
        assert_eq!(
            corp_mode,
            zeroclaw_config::schema::GeminiOAuthMode::CodeAssist
        );
        assert_eq!(corp_id, "corp-client");
        assert_eq!(corp_secret, Some("corp-secret"));

        // Fluent formatter is invoked for missing-secret error in CodeAssist mode.
        config.providers.models.gemini.insert(
            "codeassist-no-secret".to_string(),
            zeroclaw_config::schema::GeminiModelProviderConfig {
                oauth_mode: Some(zeroclaw_config::schema::GeminiOAuthMode::CodeAssist),
                oauth_client_id: Some("corp-client".into()),
                ..Default::default()
            },
        );
        let err = GeminiFlow::alias_oauth_config(
            &config,
            "codeassist-no-secret",
            Some(&|key, _args, _fallback| format!("KEY:{key}")),
        )
        .expect_err("code_assist without secret must fail");
        assert_eq!(
            err.to_string(),
            "KEY:cli-auth-gemini-code-assist-missing-secret"
        );
    }

    #[test]
    fn pending_oauth_login_encrypts_dpop_private_key_and_redacts_debug() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            config_path: dir.path().join("config.toml"),
            ..Default::default()
        };
        let pending = PendingOAuthLogin {
            model_provider: "gemini".into(),
            profile: "ultra".into(),
            code_verifier: "verifier-secret-value".into(),
            state: "state-token-value".into(),
            created_at: chrono::Utc::now().to_rfc3339(),
            dpop_private_key_pkcs8: Some("dpop-pkcs8-secret-material".into()),
        };

        let dbg = format!("{pending:?}");
        assert!(!dbg.contains("verifier-secret-value"));
        assert!(!dbg.contains("dpop-pkcs8-secret-material"));

        save_pending_oauth_login(&config, &pending).expect("save pending login");
        let raw = std::fs::read_to_string(pending_oauth_login_path(&config, "gemini"))
            .expect("read pending file");
        assert!(!raw.contains("verifier-secret-value"));
        assert!(!raw.contains("dpop-pkcs8-secret-material"));

        let loaded = load_pending_oauth_login(&config, "gemini")
            .expect("load pending login")
            .expect("pending login should exist");
        assert_eq!(loaded.code_verifier, "verifier-secret-value");
        assert_eq!(
            loaded.dpop_private_key_pkcs8.as_deref(),
            Some("dpop-pkcs8-secret-material")
        );
    }

    tokio::task_local! {
        pub(super) static TEST_GEMINI_TOKEN_URL: String;
    }

    #[tokio::test]
    async fn imported_gemini_unknown_expiry_refreshes_with_stored_client_credentials_and_dpop() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        let server = MockServer::start().await;

        struct ImportedRefreshResponder;
        impl Respond for ImportedRefreshResponder {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let body = String::from_utf8_lossy(&request.body);
                assert!(body.contains("grant_type=refresh_token"));
                assert!(body.contains("refresh_token=test-imported-refresh"));
                assert!(body.contains("client_id=imported-client-id"));
                assert!(body.contains("client_secret=imported-client-secret"));
                assert!(
                    request.headers.get("dpop").is_some(),
                    "DPoP proof header required when refreshing DPoP-bound imported credentials"
                );
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": "test-refreshed-token",
                    "token_type": "DPoP",
                    "expires_in": 3600,
                }))
            }
        }

        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ImportedRefreshResponder)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let auth_service = AuthService::new(dir.path(), true);
        let dpop = dpop::DpopKeyPair::generate().unwrap();
        let import_file = dir.path().join("oauth_creds.json");
        std::fs::write(
            &import_file,
            serde_json::json!({
                "access_token": "test-stale-access",
                "refresh_token": "test-imported-refresh",
                "client_id": "imported-client-id",
                "client_secret": "imported-client-secret",
                "scope": gemini_oauth::GEMINI_PER_USER_QUOTA_SCOPES,
                "dpop_private_key_pkcs8": dpop.to_pkcs8_b64()
            })
            .to_string(),
        )
        .unwrap();

        gemini_oauth::import_gemini_auth_profile(&auth_service, "imported", &import_file)
            .await
            .expect("import should succeed");

        // Even with empty alias client credentials, refresh uses the imported
        // client_id/client_secret because expiry was omitted on import.
        let creds = TEST_GEMINI_TOKEN_URL
            .scope(
                format!("{}/token", server.uri()),
                auth_service.get_valid_gemini_credentials(Some("imported"), "", ""),
            )
            .await
            .expect("refresh should succeed")
            .expect("credentials should exist");
        assert_eq!(creds.access_token, "test-refreshed-token");
        assert!(creds.is_per_user_quota());
        assert_eq!(
            creds.dpop_private_key_pkcs8.as_deref(),
            Some(dpop.to_pkcs8_b64().as_str())
        );

        let profile = auth_service
            .get_gemini_profile(Some("imported"))
            .await
            .unwrap()
            .expect("profile persisted");
        let persisted = profile.token_set.expect("token set persisted");
        assert_eq!(
            persisted.oauth_client_id.as_deref(),
            Some("imported-client-id")
        );
        assert_eq!(
            persisted.oauth_client_secret.as_deref(),
            Some("imported-client-secret")
        );
    }

    #[tokio::test]
    async fn gemini_flow_login_import_requires_confirmation_unless_assume_yes() {
        let dir = tempfile::tempdir().unwrap();
        let auth_service = AuthService::new(dir.path(), true);
        let config = Config::default();
        let client = reqwest::Client::new();
        let formatter = |key: &str, _args: &[(&str, &str)], _fallback: &str| format!("KEY:{key}");

        let dpop = crate::auth::dpop::DpopKeyPair::generate().unwrap();
        let import_file = dir.path().join("pilot_dpop.json");
        std::fs::write(
            &import_file,
            serde_json::json!({
                "access_token": "test-pilot-access",
                "token_type": "DPoP",
                "scope": gemini_oauth::GEMINI_PER_USER_QUOTA_SCOPES,
                "dpop_private_key_pkcs8": dpop.to_pkcs8_b64(),
                "expiry_date": (chrono::Utc::now() + chrono::Duration::hours(1)).timestamp_millis(),
            })
            .to_string(),
        )
        .unwrap();

        // Without assume_yes in non-interactive test runner, login --import fails closed
        // and does not persist the profile.
        let ctx_no_yes = AuthFlowContext {
            config: &config,
            auth_service: &auth_service,
            client: &client,
            format_cli: &formatter,
            assume_yes: false,
        };
        let err = gemini_oauth::TEST_INTERACTIVE_TTY
            .scope(
                false,
                GeminiFlow.login(&ctx_no_yes, "ultra", false, Some(&import_file)),
            )
            .await
            .expect_err("non-interactive pilot import without --yes must fail closed");
        assert_eq!(
            err.to_string(),
            "KEY:cli-auth-gemini-import-confirmation-required"
        );
        assert!(
            auth_service
                .get_gemini_profile(Some("ultra"))
                .await
                .unwrap()
                .is_none(),
            "aborted/unconfirmed import must not persist credentials"
        );

        // With assume_yes (--yes), login --import persists the DPoP profile.
        let ctx_yes = AuthFlowContext {
            config: &config,
            auth_service: &auth_service,
            client: &client,
            format_cli: &formatter,
            assume_yes: true,
        };
        GeminiFlow
            .login(&ctx_yes, "ultra", false, Some(&import_file))
            .await
            .expect("pilot import with --yes should succeed");
        let stored = auth_service
            .get_valid_gemini_credentials(Some("ultra"), "", "")
            .await
            .unwrap()
            .expect("stored pilot credentials expected");
        assert_eq!(stored.access_token, "test-pilot-access");
        assert!(stored.is_per_user_quota());
    }
}

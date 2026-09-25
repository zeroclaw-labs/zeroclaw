//! Built-in MCP catalog — source of truth for out-of-the-box servers.
//!
//! A catalog entry is a definition (transport, default command/url, required
//! secrets, auth kind). It is **not** a grant: agents still need
//! `mcp_bundles`. Operator overlays live in `[[mcp.servers]]` (secret values
//! and optional launch overrides). Command/url are not copied into TOML.

use std::collections::HashMap;

/// How a builtin MCP authenticates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinMcpAuth {
    /// No operator secret (unauthenticated local process).
    None,
    /// OAuth 2.1; tokens live in `mcp-oauth.json`, not in `mcp.servers`.
    Oauth,
    /// Env/header secret written as an overlay on `mcp.servers.<name>`.
    Env,
}

/// Transport stored independently of [`crate::schema::McpTransport`] so this
/// module does not import `schema` (avoids a module cycle).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinMcpTransport {
    Stdio,
    Http,
    Sse,
}

/// One built-in MCP server. Names are stable IDs used in `mcp_bundles`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinMcp {
    /// Canonical `mcp.servers` / bundle ID (`aiworkers`).
    pub name: &'static str,
    /// Case-insensitive aliases resolved to [`Self::name`].
    pub aliases: &'static [&'static str],
    pub transport: BuiltinMcpTransport,
    /// HTTP/SSE URL. Empty for stdio.
    pub url: Option<&'static str>,
    /// Preferred stdio executable (PATH). Empty for HTTP/SSE.
    pub command: &'static str,
    pub args: &'static [&'static str],
    pub auth: BuiltinMcpAuth,
    /// Env keys that must be non-empty on the effective config before spawn.
    pub required_env: &'static [&'static str],
    /// Header names (any casing) required for HTTP bearer builtins.
    pub required_headers: &'static [&'static str],
    /// Operator-facing URL that mints the secret (not a token itself).
    pub login_hint_url: Option<&'static str>,
    /// Model-provider family whose `api_key` may stand in for
    /// [`Self::required_env`] when the operator leaves the Mini App field
    /// empty. This is a *reference* to the provider config, not a copy of the
    /// key: the value is resolved from `providers.models.<family>` at
    /// use-time, so the provider entry stays the single source of truth.
    pub env_fallback_from_provider: Option<&'static str>,
    pub display: &'static str,
}

/// Telegram Mini App that shows an `awp_` token once. No token in this URL.
pub const AIWORKERS_LOGIN_HINT_URL: &str = "https://t.me/aiworkersbot?start=mcp";

/// Preferred PATH name for the AIWorkers stdio MCP. Spawn fallback (uvx) is
/// in `neuro-tools`; this crate only stores the definition.
pub const AIWORKERS_MCP_COMMAND: &str = "aiworkers-mcp";

/// Built-in catalog. Order is the order the MCP menu lists them.
pub const BUILTIN_MCP: &[BuiltinMcp] = &[BuiltinMcp {
    name: "aiworkers",
    aliases: &["нейросотрудники", "knopka-mcp"],
    transport: BuiltinMcpTransport::Stdio,
    url: None,
    command: AIWORKERS_MCP_COMMAND,
    args: &[],
    auth: BuiltinMcpAuth::Env,
    required_env: &["AIWORKERS_API_KEY"],
    required_headers: &[],
    login_hint_url: Some(AIWORKERS_LOGIN_HINT_URL),
    env_fallback_from_provider: Some("aiworkers"),
    display: "AIWorkers",
}];

/// Resolve a catalog entry by canonical name or alias (case-insensitive).
///
/// Case folding is Unicode-aware (`to_lowercase`), not ASCII-only: the
/// `aiworkers` aliases include Cyrillic (`нейросотрудники`), and
/// `eq_ignore_ascii_case` would leave `Нейросотрудники` unmatched.
#[must_use]
pub fn builtin_by_name(name: &str) -> Option<&'static BuiltinMcp> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    let folded = trimmed.to_lowercase();
    BUILTIN_MCP.iter().find(|b| {
        b.name.to_lowercase() == folded || b.aliases.iter().any(|a| a.to_lowercase() == folded)
    })
}

/// Canonical catalog ID, or the trimmed input when the name is not a builtin.
#[must_use]
pub fn canonical_mcp_name(name: &str) -> String {
    builtin_by_name(name)
        .map(|b| b.name.to_string())
        .unwrap_or_else(|| name.trim().to_string())
}

/// Whether `name` is a catalog ID or alias.
#[must_use]
pub fn is_builtin_mcp_name(name: &str) -> bool {
    builtin_by_name(name).is_some()
}

impl BuiltinMcp {
    /// True when every required env/header key is present and non-empty.
    #[must_use]
    pub fn secrets_filled(
        &self,
        env: &HashMap<String, String>,
        headers: &HashMap<String, String>,
    ) -> bool {
        match self.auth {
            BuiltinMcpAuth::None | BuiltinMcpAuth::Oauth => true,
            BuiltinMcpAuth::Env => {
                self.required_env
                    .iter()
                    .all(|key| env.get(*key).map(|v| !v.trim().is_empty()).unwrap_or(false))
                    && self.required_headers.iter().all(|key| {
                        headers
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(key))
                            .map(|(_, v)| !v.trim().is_empty())
                            .unwrap_or(false)
                    })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aiworkers_aliases_resolve() {
        let spec = builtin_by_name("aiworkers").expect("aiworkers");
        assert_eq!(spec.name, "aiworkers");
        assert_eq!(spec.command, AIWORKERS_MCP_COMMAND);
        assert_eq!(
            builtin_by_name("Нейросотрудники").unwrap().name,
            "aiworkers"
        );
        assert_eq!(
            builtin_by_name("нейросотрудники").unwrap().name,
            "aiworkers"
        );
        assert_eq!(builtin_by_name("Knopka-MCP").unwrap().name, "aiworkers");
        assert!(builtin_by_name("nope").is_none());
        assert!(
            builtin_by_name("elevenlabs").is_none(),
            "ElevenLabs hosted MCP is not a Neuro builtin"
        );
    }

    #[test]
    fn aiworkers_is_stdio_env() {
        let spec = builtin_by_name("aiworkers").expect("aiworkers");
        assert_eq!(spec.command, AIWORKERS_MCP_COMMAND);
        assert_eq!(spec.auth, BuiltinMcpAuth::Env);
        assert_eq!(spec.required_env, &["AIWORKERS_API_KEY"]);
        assert_eq!(spec.env_fallback_from_provider, Some("aiworkers"));
        assert!(builtin_by_name("нейросотрудники").is_some());
    }

    #[test]
    fn canonical_name_passthrough_for_custom() {
        assert_eq!(canonical_mcp_name("  filesystem  "), "filesystem");
        assert_eq!(canonical_mcp_name("knopka-mcp"), "aiworkers");
    }

    #[test]
    fn env_secret_requires_key() {
        let spec = builtin_by_name("aiworkers").unwrap();
        let mut env = HashMap::new();
        assert!(!spec.secrets_filled(&env, &HashMap::new()));
        env.insert("AIWORKERS_API_KEY".into(), "awp_test".into());
        assert!(spec.secrets_filled(&env, &HashMap::new()));
    }
}

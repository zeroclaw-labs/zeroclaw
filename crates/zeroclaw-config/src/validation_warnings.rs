//! Non-fatal validation warnings for config that loads and validates
//! successfully (i.e. `Config::validate()` returns `Ok(())`) but needs user
//! attention. Warnings may identify a runtime inconsistency, an inert setting,
//! a risky trust-boundary choice, or a supported configuration that is being
//! deprecated.

use serde::{Deserialize, Serialize};

/// Stable code for the withheld `vi_verify` capability notice.
///
/// Named here because two channels report this one fact and an operator has to
/// be able to tell that they are the same fact: `Config::collect_warnings()`
/// raises the structured warning, and the runtime traces it at each config
/// application (`warn_verifiable_intent_withheld` in `src/main.rs`).
///
/// The prose deliberately differs per surface — the [`ValidationWarning`]
/// message is the stable English contract for API consumers, `zeroclaw doctor`
/// renders a localized line through Fluent, and the trace carries an operator
/// log sentence. The code is what ties them together, which is why it is shared
/// and the wording is not.
pub const VERIFIABLE_INTENT_TOOL_WITHHELD: &str = "verifiable_intent_tool_withheld";

/// Stable code for `memory.backend = "mysql.<alias>"` resolving to the legacy
/// `[storage.mariadb.<alias>]` entry because `[storage.mysql.<alias>]` is
/// absent.
pub const MEMORY_MYSQL_LEGACY_STORAGE_FALLBACK: &str = "memory_mysql_legacy_storage_fallback";

/// Stable code for the empty `server_fallback_models` entry notice.
pub const EMPTY_SERVER_FALLBACK_MODEL: &str = "empty_server_fallback_model";

/// Stable code for `server_fallback_models` entry duplicating primary model notice.
pub const SERVER_FALLBACK_MODEL_DUPLICATES_PRIMARY: &str =
    "server_fallback_model_duplicates_primary";

/// Stable code for a disabled audit section, which drops the certificate
/// issuance and renewal trail without adding any command record.
pub const SECURITY_AUDIT_DISABLED_DROPS_CERTIFICATE_RECORD: &str =
    "security_audit_disabled_drops_certificate_record";

/// Stable code for a section that enables an opt-in tool this build was
/// compiled without. The section has no effect, and the tool's own settings
/// are not checked; see [`crate::opt_in_tools`].
pub const TOOL_COMPILED_OUT: &str = "tool_compiled_out";

/// Stable code for an invalid configuration diagnostic that predates and is
/// demonstrably unrelated to the current editor mutation.
pub const PRE_EXISTING_VALIDATION_ERROR: &str = "pre_existing_validation_error";

/// Stable code for warnings whose details are withheld from a write-only client.
pub const CONFIG_WARNING_DETAILS_HIDDEN: &str = "config_warning_details_hidden";

/// Stable code for an enabled section of a tool that has been removed from
/// ZeroClaw. `Config::validate()` refuses the same condition as an error; this
/// is the non-fatal copy for surfaces that read only the warning list, such as
/// `zeroclaw doctor` and the dashboard, so they can say why the tool is gone.
pub const TOOL_REMOVED: &str = "tool_removed";

/// Stable code for delegate grants the agent's risk profile can never fire:
/// its delegation_policy forbids delegation or its tool policy blocks `delegate`.
pub const DEAD_DELEGATE_GRANTS: &str = "dead_delegate_grants";

/// Stable code for a half-configured email outbound pair: the channel loads and
/// stays inbound-only even though the operator configured sending.
pub const EMAIL_SMTP_PARTIALLY_CONFIGURED: &str = "email_smtp_partially_configured";

/// Stable code for an OpenAI TTS provider entry with no model configured. The
/// entry is skipped at startup because no fallback model is chosen.
pub const OPENAI_TTS_MODEL_MISSING: &str = "openai_tts_model_missing";

/// Stable code for configured knowledge bundles with no runtime consumer.
pub const KNOWLEDGE_BUNDLES_UNSUPPORTED: &str = "knowledge_bundles_unsupported";

/// One non-fatal validation issue surfaced after a successful save.
///
/// Stable codes (extend as new warnings are added):
/// - `empty_server_fallback_model`: `server_fallback_models` contains an empty
///   string entry, which cannot match any model name and is dropped before the
///   request is sent.
/// - `server_fallback_model_duplicates_primary`: `server_fallback_models` contains
///   the primary model name, which duplicates the requested model and is dropped
///   before the request is sent.
/// - `codex_cli_extra_args_security_boundary`: `codex_cli.extra_args` contains
///   a known Codex CLI argument that can change sandbox, approval, policy,
///   workspace, feature, trust, or executable-integration boundaries. The
///   argument remains allowed.
/// - `memory_semantic_search_without_embedder`: `memory.search_mode` requests
///   vector search on sqlite memory, but no effective embedder is configured.
/// - `cron_job_contested_claim`: a cron job id is listed in the `cron_jobs` of
///   more than one enabled agent; without a stored owner the job is refused
///   rather than run under an arbitrary claimant.
/// - `cron_delivery_unfurl_ignored`: a declared cron job sets
///   `delivery.unfurl_links` or `delivery.unfurl_media` for a channel other
///   than Slack. Only Slack reads them, so they have no effect there.
/// - `whatsapp_chat_policy_inert`: a WhatsApp Web `self_chat_mode` is set but
///   the transport only consults it under `mode = "personal"`, so it currently
///   has no effect. `dm_policy` and `group_policy` apply under both modes and
///   are never reported under this code.
/// - `whatsapp_empty_group_list_serves_no_group`: `allowed_groups` is empty and
///   `group_policy` is `"allowlist"`, so the channel answers no group where an
///   empty list used to admit every group at the identity gate. A migration
///   notice about lost capability, not a fail-open alarm. `"all"` admits every
///   group before and after, and `"ignore"` rejects every group before and
///   after under BOTH modes, so neither is reported.
/// - `memory_mysql_legacy_storage_fallback`: `memory.backend` names
///   `mysql.<alias>` and only `[storage.mariadb.<alias>]` exists, so the
///   canonical `[storage.mysql.<alias>]` entry is missing. The config still
///   resolves for backward compatibility, but the path is deprecated.
/// - `email_smtp_partially_configured`: exactly one of `smtp_host` and
///   `from_address` is set on an enabled email channel. SMTP needs both, so
///   the channel loads and reads mail but refuses every outbound send until
///   the missing half is set, or both are cleared for an inbound-only mailbox.
/// - `openai_tts_model_missing`: an OpenAI TTS provider entry has no `model`.
///   OpenAI's legacy speech models retire on 2027-01-06, so the provider no
///   longer chooses a fallback and skips the entry until `model` is set.
/// - `memory_config_knob_inert`: a `[memory]` knob is set to a non-default
///   value but has no runtime consumer yet, so it currently has no effect
///   (see `validate_memory_semantics` in `schema.rs` for the current list).
/// - `security_audit_disabled_drops_certificate_record`:
///   `security.audit.enabled` is `false`, so certificate issuance and renewal
///   have no audit-log record. Command execution is not audited under either
///   value, because no production path records tool commands.
/// - `peer_group_channel_dangling`: a `peer_groups.<name>.channel` dotted
///   alias (`<type>.<alias>`) does not resolve to any configured
///   `[channels.<type>.<alias>]` block — typically a typo that silently
///   authorizes nobody. `Config::validate()` already hard-errors this exact
///   condition (see `classify_peer_group_channel_ref` in `schema.rs`); this
///   warning is the non-fatal surface for callers (channel doctor,
///   config-load tracing) that need the diagnostic even when a config that
///   failed `validate()` is still allowed to boot.
/// - `context_compression_unsupported`: a `runtime_profiles.<alias>.context_compression`
///   knob that summary compaction does not read (`protect_first_n`,
///   `protect_last_n`, `max_passes`, `summary_provider`, `identifier_policy`,
///   `tool_result_trim_exempt`) is set to a non-default value, so it has no
///   effect. One warning per non-default field (see
///   `collect_context_compression_ignored_warnings` in `schema.rs`).
/// - `context_compression_invalid_threshold`: `context_compression.enabled`
///   is set but `threshold_ratio` is outside `(0, 1]`, so summary compaction
///   never runs.
/// - `knowledge_bundles_unsupported`: one warning per named knowledge bundle
///   and per agent with a non-empty `knowledge_bundles` list. The runtime
///   ignores knowledge bundles, so their configured sources have no effect.
/// - `proxy_conflicts_with_dns_pinned_tools`: the configured proxy scope
///   selects `http_request` and/or `web_fetch`, whose validated DNS answers
///   require direct transport and therefore make the selected tool fail.
/// - `verifiable_intent_tool_withheld`: `verifiable_intent.enabled` is set, but
///   the `vi_verify` tool is withheld from the model-visible registry until a
///   credential chain verifier exists, so enabling the section does not enable
///   credential verification. The runtime also traces this at config load, and
///   that trace has no sink under `observability.log_persistence = "none"`;
///   this warning is the channel that survives, since `zeroclaw doctor` and the
///   config API read the structured list rather than the log.
/// - `matrix_auth_missing`: `channels.matrix.<alias>.enabled` is set without
///   `access_token` or `user_id` + `password`. A saved Matrix session can
///   still restore the login, so this is a warning rather than a validation
///   error; Quickstart refuses to stage an alias with no auth mode at all.
/// - `tool_compiled_out`: a `[<tool>]` section is enabled, but this build was
///   compiled without the tool's `tool-*` feature, so the section has no
///   effect and its settings are not validated.
/// - `pre_existing_validation_error`: the editor retained a structured
///   validation error that existed before the edit, is outside the mutation
///   set, and can be skipped without bypassing a related check.
/// - `config_warning_details_hidden`: warnings exist, but their details are
///   withheld because the editor lacks configuration read access.
/// - `tool_removed`: a `[<tool>]` section is enabled for a tool ZeroClaw no
///   longer ships (currently `[gemini_cli]`). `Config::validate()` refuses
///   this condition; the warning carries the same removal notice and
///   migration path to surfaces that do not run validation, such as
///   `zeroclaw doctor`.
/// - `speech_to_speech_provider_retention`: a `[channels.speech_to_speech.<alias>]`
///   is `enabled = true`. A live session sends caller audio, and the
///   transcripts/prompts derived from it, to the configured speech backend
///   provider (e.g. Google Gemini Live), which may retain that data; session
///   resumption can extend retention (on the order of ~24h beyond a single
///   session). The notice also states that enabled input/output transcription
///   is billed as text tokens on top of the audio usage. Raised once per
///   enabled alias (see `Config::collect_speech_to_speech_warnings` in
///   `schema.rs`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema-export", derive(schemars::JsonSchema))]
pub struct ValidationWarning {
    /// Stable machine-readable identifier for the warning class.
    pub code: String,
    /// Stable English fallback for logs and consumers without a localization catalog.
    /// User-facing surfaces should localize from `code` and use this only for unknown codes.
    pub message: String,
    /// Dotted property path the warning concerns
    /// (e.g. `"agents.researcher.model_provider"`).
    pub path: String,
}

impl ValidationWarning {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            path: path.into(),
        }
    }
}

/// Levenshtein edit distance between `a` and `b`, operating on `char`s
/// (Unicode scalar values) rather than bytes. Used to suggest a likely
/// intended configured alias when a reference doesn't resolve — e.g. a
/// `peer_groups.*.channel` dotted alias that doesn't match any configured
/// `[channels.<type>.<alias>]` block.
pub(crate) fn levenshtein_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let (m, n) = (a.len(), b.len());
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    // Two-row rolling DP: `prev` holds row i-1, `curr` holds row i.
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr: Vec<usize> = vec![0; n + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1) // deletion
                .min(curr[j] + 1) // insertion
                .min(prev[j] + cost); // substitution
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[n]
}

/// Suggest the closest of `candidates` to `target` by Levenshtein distance,
/// but only when the match is close enough to plausibly be a typo of
/// `target` rather than an unrelated alias: distance <= 2, or <= one third
/// of `target`'s length (in `char`s), whichever is larger. Ties resolve to
/// whichever candidate is encountered first, so callers that want
/// deterministic output should pass `candidates` in a stable (e.g. sorted)
/// order.
///
/// Returns `None` when `target` is empty (an empty ref — e.g. a trailing-dot
/// alias like `"telegram."` — is not a typo of anything, and the distance-2
/// floor would otherwise "suggest" any alias of up to two characters), when
/// `candidates` is empty, or when nothing clears the threshold — the caller
/// should omit the suggestion in those cases rather than propose an
/// unrelated alias.
pub(crate) fn closest_match<'a>(target: &str, candidates: &'a [String]) -> Option<&'a str> {
    if target.is_empty() {
        return None;
    }
    let threshold = (target.chars().count() / 3).max(2);
    candidates
        .iter()
        .map(|candidate| (candidate.as_str(), levenshtein_distance(target, candidate)))
        .filter(|(_, distance)| *distance <= threshold)
        .min_by_key(|(_, distance)| *distance)
        .map(|(candidate, _)| candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levenshtein_distance_identical_strings_is_zero() {
        assert_eq!(levenshtein_distance("alerts", "alerts"), 0);
    }

    #[test]
    fn levenshtein_distance_against_empty_string_is_length() {
        assert_eq!(levenshtein_distance("", "alerts"), 6);
        assert_eq!(levenshtein_distance("alerts", ""), 6);
    }

    #[test]
    fn levenshtein_distance_single_insertion() {
        // "alert" -> "alerts": one trailing insertion.
        assert_eq!(levenshtein_distance("alert", "alerts"), 1);
    }

    #[test]
    fn levenshtein_distance_single_substitution() {
        assert_eq!(levenshtein_distance("alerts", "alerta"), 1);
    }

    #[test]
    fn levenshtein_distance_is_symmetric() {
        assert_eq!(
            levenshtein_distance("kitten", "sitting"),
            levenshtein_distance("sitting", "kitten")
        );
        assert_eq!(levenshtein_distance("kitten", "sitting"), 3);
    }

    #[test]
    fn levenshtein_distance_counts_unicode_scalars_not_bytes() {
        // Each of these accented characters is >1 byte in UTF-8; a
        // byte-oriented distance would over-count.
        assert_eq!(levenshtein_distance("café", "cafe"), 1);
    }

    #[test]
    fn closest_match_picks_nearest_within_threshold() {
        let candidates = vec!["alerts".to_string(), "ops".to_string()];
        assert_eq!(closest_match("alert", &candidates), Some("alerts"));
    }

    #[test]
    fn closest_match_none_when_candidates_empty() {
        let candidates: Vec<String> = Vec::new();
        assert_eq!(closest_match("alert", &candidates), None);
    }

    #[test]
    fn closest_match_none_for_empty_target() {
        // An empty target (e.g. the alias half of a trailing-dot ref like
        // "telegram.") must never suggest anything, even though short
        // candidates would clear the distance-2 floor.
        let candidates = vec!["ab".to_string(), "x".to_string()];
        assert_eq!(closest_match("", &candidates), None);
    }

    #[test]
    fn closest_match_none_when_nothing_is_a_plausible_typo() {
        // "alert" (len 5) has threshold max(5/3, 2) = 2; "ops" is distance
        // 5 away (full replace), well outside a plausible typo.
        let candidates = vec!["ops".to_string(), "workspace".to_string()];
        assert_eq!(closest_match("alert", &candidates), None);
    }

    #[test]
    fn closest_match_threshold_boundary_short_target_uses_floor_of_two() {
        // "abc" (len 3): threshold = max(3/3, 2) = max(1, 2) = 2.
        // Distance-2 candidate ("abcde", +2 insertions) must match...
        let within = vec!["abcde".to_string()];
        assert_eq!(closest_match("abc", &within), Some("abcde"));
        // ...but distance-3 must not.
        let beyond = vec!["abcdef".to_string()];
        assert_eq!(closest_match("abc", &beyond), None);
    }

    #[test]
    fn closest_match_threshold_boundary_long_target_scales_with_length() {
        // "alertchannel" (len 12): threshold = max(12/3, 2) = 4.
        // Distance-4 candidate must match...
        let within = vec!["alertchannelXXXX".to_string()];
        assert_eq!(levenshtein_distance("alertchannel", "alertchannelXXXX"), 4);
        assert_eq!(
            closest_match("alertchannel", &within),
            Some("alertchannelXXXX")
        );
        // ...but distance-5 must not.
        let beyond = vec!["alertchannelXXXXX".to_string()];
        assert_eq!(levenshtein_distance("alertchannel", "alertchannelXXXXX"), 5);
        assert_eq!(closest_match("alertchannel", &beyond), None);
    }
}

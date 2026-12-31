//! Normalization for memory lookup keys and legacy session import.
//!
//! Native history uses opaque session identities. Memory backends retain
//! their existing normalized lookup keys, and migration uses this helper
//! to recognize filenames written by the previous storage implementation.

/// Maximum number of Unicode scalar values in a session display name.
pub const MAX_SESSION_NAME_CHARS: usize = 200;

/// Preserve Unicode alphanumeric characters, `_`, and `-`. Replace every other
/// character with `_`. Applying the sanitizer twice gives the same result.
///
/// Memory callers use this to keep lookup filters consistent with existing
/// memory records. This does not normalize a native history session identity.
pub fn sanitize_session_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether a caller supplied an id that is safe to use as a native session
/// identity without lossy normalization. Native history keeps the id itself;
/// memory-only callers may still use [`sanitize_session_key`].
pub fn is_canonical_session_key(key: &str) -> bool {
    !key.is_empty() && sanitize_session_key(key) == key
}

/// Canonical memory-session identifier for a client session ID.
///
/// Every entry point must pass this same identifier to
/// `Agent::set_memory_session_id` so the memory backend sees a single
/// scope for one session regardless of which path reached it. This is the
/// sanitized form of the client-supplied session ID, matching the on-disk
/// JSONL filename and the `session_id` column in SQLite backends.
pub fn canonical_memory_id(session_id: &str) -> String {
    sanitize_session_key(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_special_characters_with_underscore() {
        assert_eq!(
            sanitize_session_key("slack_C123_1.2_user one"),
            "slack_C123_1_2_user_one"
        );
    }

    #[test]
    fn preserves_alphanumeric_underscore_and_hyphen() {
        let key = "abc-DEF_123";
        assert_eq!(sanitize_session_key(key), key);
    }

    #[test]
    fn is_idempotent() {
        let once = sanitize_session_key("whatsapp_123@g.us_alice");
        let twice = sanitize_session_key(&once);
        assert_eq!(once, twice);
    }

    #[test]
    fn handles_empty_string() {
        assert_eq!(sanitize_session_key(""), "");
    }

    #[test]
    fn preserves_unicode_alphanumeric() {
        // is_alphanumeric() treats unicode letters/digits as alphanumeric.
        assert_eq!(sanitize_session_key("user_Алиса"), "user_Алиса");
    }

    #[test]
    fn replaces_path_separator_characters() {
        // `sanitize_session_key` still builds JSONL filenames, so a raw key
        // containing path separators must never escape the sessions directory.
        assert_eq!(
            sanitize_session_key("../tenant\\user/channel"),
            "___tenant_user_channel"
        );
    }

    #[test]
    fn canonical_memory_id_preserves_punctuation_key() {
        // Every entry point must produce identical memory-scope identifiers
        // for the same client session ID, including keys with punctuation.
        assert_eq!(canonical_memory_id("alpha.beta"), "alpha_beta");
        assert_eq!(canonical_memory_id("test.alpha"), "test_alpha");
        // UUID-based IDs are unaffected.
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(canonical_memory_id(uuid), uuid);
    }
}

//! Normalization for memory lookup keys and legacy session import.
//!
//! Native history uses opaque session identities. Memory backends retain
//! their existing normalized lookup keys, and migration uses this helper
//! to recognize filenames written by the previous storage implementation.

/// Maximum number of Unicode scalar values in a session display name.
pub const MAX_SESSION_NAME_CHARS: usize = 200;

/// Replace every character outside `[A-Za-z0-9_-]` with `_`. Idempotent.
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
        assert_eq!(
            sanitize_session_key("../tenant\\user/channel"),
            "___tenant_user_channel"
        );
    }
}

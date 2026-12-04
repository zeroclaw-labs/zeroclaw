//! Agent alias syntax shared by configuration and plugin request validation.

use regex::Regex;
use std::sync::LazyLock;

pub const MAX_AGENT_ALIAS_BYTES: usize = 63;
pub const ARCHIVED_AGENTS: &str = "_deleted";

static LETTERS_AND_DIGITS: LazyLock<Regex> = LazyLock::new(|| {
    // These are static regex literals.
    Regex::new(r"\A[\pL\p{Nd}](?:[\pL\pM\p{Nd}_-]*[\pL\pM\p{Nd}])?\z")
        .expect("valid agent alias expression")
});
static IGNORABLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\p{Default_Ignorable_Code_Point}|\p{Cf}").expect("valid Unicode properties")
});

/// The portable syntax for new aliases. The config map still stores the exact spelling.
pub fn validate_agent_alias(alias: &str) -> Result<(), String> {
    if alias.len() > MAX_AGENT_ALIAS_BYTES {
        return Err(format!(
            "agent alias must fit in {MAX_AGENT_ALIAS_BYTES} UTF-8 bytes"
        ));
    }
    if alias.eq_ignore_ascii_case(ARCHIVED_AGENTS) || is_windows_agent_device_name(alias) {
        return Err(format!("agent alias {alias:?} is reserved"));
    }
    if !LETTERS_AND_DIGITS.is_match(alias) || IGNORABLE.is_match(alias) {
        return Err("agent alias must begin with a letter or digit and use letters, decimal digits, combining marks, hyphens or underscores; use a letter, digit or mark at the end and omit invisible formatting characters".into());
    }
    Ok(())
}

pub fn is_windows_agent_device_name(alias: &str) -> bool {
    let uppercase = alias.to_ascii_uppercase();
    is_windows_device_name(alias)
        || matches!(uppercase.as_str(), "CONIN$" | "CONOUT$")
        || uppercase
            .strip_prefix("COM")
            .or_else(|| uppercase.strip_prefix("LPT"))
            .is_some_and(|port| matches!(port, "¹" | "²" | "³"))
}

/// Windows device stems also apply to filenames with extensions.
pub fn is_windows_device_name(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    // `COM1`-`COM9` and `LPT1`-`LPT9`. `COM0` and `LPT0` are refused with
    // them rather than left to differ between Windows versions.
    let Some(port) = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
    else {
        return false;
    };
    port.len() == 1 && port.starts_with(|c: char| c.is_ascii_digit())
}

/// Reject formatting marks and other default-ignorable characters.
pub fn has_ignorable_characters(alias: &str) -> bool {
    IGNORABLE.is_match(alias)
}

/// Agent references accept the portable grammar and the original plugin
/// reference token format. The exact configured target is checked separately.
pub fn is_agent_reference_token(alias: &str) -> bool {
    (1..=64).contains(&alias.len())
        && (alias
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            || validate_agent_alias(alias).is_ok())
}

/// Preserve case-insensitive matching for the legacy ASCII selector while
/// requiring the configured spelling for native-language aliases.
pub fn matches_agent_reference(alias: &str, reference: &str) -> bool {
    if alias.is_ascii() && reference.is_ascii() {
        alias.eq_ignore_ascii_case(reference)
    } else {
        alias == reference
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_keep_legacy_ascii_matching_and_require_exact_native_names() {
        assert!(is_agent_reference_token("Review助手"));
        assert!(matches_agent_reference("Review助手", "Review助手"));
        assert!(!matches_agent_reference("Review助手", "review助手"));
        assert!(matches_agent_reference("Review", "review"));
    }
}

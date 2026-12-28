//! Property tests for credential scrubbing in `zeroclaw-infra`.
//!
//! Each property states an invariant that a past defect broke, and checks it
//! over generated input instead of one hand-picked example.

use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestCaseError};
use zeroclaw_infra::redact::{
    KEY_PREFIX_MODEL_PROVIDERS, is_credential_key, scrub_credentials, scrub_credentials_value,
    scrub_for_export, scrub_secret_patterns,
};

/// The bytes of `zeroclaw`.
const SEED: u64 = 0x7A65_726F_636C_6177;

/// Every run checks the same cases unless `PROPTEST_RNG_SEED` names another
/// seed, and a failing case is reported, not written into the source tree.
fn config() -> ProptestConfig {
    let defaults = ProptestConfig::default();
    let rng_seed = match defaults.rng_seed {
        RngSeed::Random => RngSeed::Fixed(SEED),
        chosen => chosen,
    };
    ProptestConfig {
        failure_persistence: None,
        rng_seed,
        ..defaults
    }
}

/// Text in which byte offsets and character offsets disagree: ASCII mixed
/// with whitespace, combining marks, CJK and astral-plane characters.
fn mixed_text(max_chars: usize) -> impl Strategy<Value = String> {
    let character = prop_oneof![
        4 => prop::char::range('a', 'z'),
        2 => prop::sample::select(vec![' ', '\t', '\n']),
        2 => prop::sample::select(vec!['é', 'ß', 'ж', '世', '界', '\u{0301}', '\u{200d}']),
        1 => prop::sample::select(vec!['🙂', '🦀', '👩', '𝄞']),
        1 => any::<char>(),
    ];
    prop::collection::vec(character, 0..=max_chars)
        .prop_map(|characters| characters.into_iter().collect())
}

fn leading_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

fn secret_prefix() -> impl Strategy<Value = &'static str> {
    let mut prefixes: Vec<&'static str> = KEY_PREFIX_MODEL_PROVIDERS
        .iter()
        .map(|(prefix, _)| *prefix)
        .collect();
    prefixes.extend([
        "xoxb-",
        "xoxp-",
        "ghp_",
        "gho_",
        "ghu_",
        "github_pat_",
        "AIza",
    ]);
    prop::sample::select(prefixes)
}

/// Text that may precede a token, sometimes ending in a bare prefix that has
/// no token after it.
fn text_before_token() -> impl Strategy<Value = String> {
    (mixed_text(24), prop::option::of(secret_prefix())).prop_map(|(text, bare_prefix)| {
        match bare_prefix {
            Some(prefix) => format!("{text} {prefix} "),
            None => text,
        }
    })
}

/// Text that may follow a token: empty, or starting with a character that
/// cannot be part of one.
fn text_after_token() -> impl Strategy<Value = String> {
    prop_oneof![
        Just(String::new()),
        (
            prop::sample::select(vec![' ', '\n', ',', '"', '\'', ')', ';']),
            mixed_text(24)
        )
            .prop_map(|(boundary, rest)| format!("{boundary}{rest}")),
    ]
}

fn json_with_credentials() -> impl Strategy<Value = serde_json::Value> {
    let key = prop_oneof![
        3 => "[a-z]{1,8}",
        1 => prop::sample::select(vec![
            "api_key", "apiKey", "access_token", "Authorization", "password", "client_secret",
            "set-cookie", "private_key", "credential",
        ])
        .prop_map(str::to_string),
    ];
    let leaf = prop_oneof![
        Just(serde_json::Value::Null),
        any::<bool>().prop_map(serde_json::Value::from),
        any::<i32>().prop_map(serde_json::Value::from),
        "[a-z0-9 ]{0,16}".prop_map(serde_json::Value::from),
    ];
    leaf.prop_recursive(3, 24, 4, move |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(serde_json::Value::Array),
            prop::collection::vec((key.clone(), inner), 0..4)
                .prop_map(|entries| serde_json::Value::Object(entries.into_iter().collect())),
        ]
    })
}

/// Walk the scrubbed value alongside the original: the shape and every key
/// must survive, and each credential-keyed value must be the marker alone.
fn assert_credentials_replaced(
    original: &serde_json::Value,
    scrubbed: &serde_json::Value,
) -> Result<(), TestCaseError> {
    match (original, scrubbed) {
        (serde_json::Value::Object(original), serde_json::Value::Object(scrubbed)) => {
            prop_assert_eq!(
                original.keys().collect::<Vec<_>>(),
                scrubbed.keys().collect::<Vec<_>>()
            );
            for (key, value) in original {
                if is_credential_key(key) {
                    prop_assert_eq!(&scrubbed[key], "[REDACTED]", "key {}", key);
                } else {
                    assert_credentials_replaced(value, &scrubbed[key])?;
                }
            }
        }
        (serde_json::Value::Array(original), serde_json::Value::Array(scrubbed)) => {
            prop_assert_eq!(original.len(), scrubbed.len());
            for (original, scrubbed) in original.iter().zip(scrubbed) {
                assert_credentials_replaced(original, scrubbed)?;
            }
        }
        (serde_json::Value::String(_), serde_json::Value::String(_)) => {}
        (original, scrubbed) => prop_assert_eq!(original, scrubbed),
    }
    Ok(())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn prefixed_token_never_survives_scrubbing(
        before in text_before_token(),
        prefix in secret_prefix(),
        body in "[A-Za-z0-9]{8,32}",
        after in text_after_token(),
    ) {
        prop_assume!(!before.contains(&body) && !after.contains(&body));
        let scrubbed = scrub_secret_patterns(&format!("{before}{prefix}{body}{after}"));
        prop_assert!(!scrubbed.contains(&body), "token survived: {scrubbed:?}");
    }

    #[test]
    fn url_userinfo_query_and_fragment_never_survive_scrubbing(
        before in "[a-z ]{0,16}",
        scheme in prop::sample::select(vec!["http", "https", "HTTPS"]),
        password in prop::option::of("[A-Z0-9]{8,16}"),
        host in "[a-z]{3,10}\\.example",
        path in "(/[a-z]{1,8}){0,3}",
        query in prop::option::of("[a-z]{2,6}=[A-Z0-9,'()]{8,16}"),
        fragment in prop::option::of("[A-Z0-9]{8,16}"),
        after in "( [a-z ]{0,16})?",
    ) {
        let mut url = format!("{scheme}://");
        if let Some(password) = &password {
            url.push_str(&format!("user:{password}@"));
        }
        url.push_str(&format!("{host}{path}"));
        if let Some(query) = &query {
            url.push_str(&format!("?{query}"));
        }
        if let Some(fragment) = &fragment {
            url.push_str(&format!("#{fragment}"));
        }

        let scrubbed = scrub_secret_patterns(&format!("{before}{url}{after}"));
        prop_assert!(scrubbed.contains(&format!("{host}{path}")), "endpoint lost: {scrubbed:?}");
        for secret in [&password, &fragment].into_iter().flatten() {
            prop_assert!(!scrubbed.contains(secret.as_str()), "survived: {scrubbed:?}");
        }
        if let Some((_, value)) = query.as_deref().and_then(|query| query.split_once('=')) {
            prop_assert!(!scrubbed.contains(value), "query survived: {scrubbed:?}");
        }
    }

    #[test]
    fn quoted_credential_value_is_cut_between_characters(
        key in prop::sample::select(vec![
            "token", "api_key", "api-key", "password", "secret", "Authorization", "cookie",
        ]),
        separator in prop::sample::select(vec![":", "=", ": ", " = "]),
        quote in prop::sample::select(vec!['"', '\'']),
        value in prop::collection::vec(
            prop::sample::select(vec!['a', 'k', '7', 'é', '世', '界', '🙂', '𝄞']),
            8..24,
        )
        .prop_map(|characters| characters.into_iter().collect::<String>()),
        before in mixed_text(16),
        after in mixed_text(16),
    ) {
        let text = format!("{before}\n{key}{separator}{quote}{value}{quote}\n{after}");
        let kept = format!("{}*[REDACTED]", leading_chars(&value, 4));
        for scrubbed in [scrub_credentials(&text), scrub_for_export(&text)] {
            prop_assert!(scrubbed.contains(&kept), "got {scrubbed:?}");
            prop_assert!(!scrubbed.contains(&value), "value survived: {scrubbed:?}");
        }
    }

    #[test]
    fn unquoted_base64_credential_value_never_survives(
        key in prop::sample::select(vec!["token", "api_key", "password", "secret", "Authorization"]),
        separator in prop::sample::select(vec![":", "=", ": "]),
        head in "[A-Za-z0-9+/]{4}",
        // A digit past the kept prefix: the scrubbed text has none of its own.
        tail in "[A-Za-z+/]{0,12}[0-9][A-Za-z0-9+/]{3,12}={0,2}",
        after in "( [a-z]{1,8}=[a-z]{1,6})?",
    ) {
        let value = format!("{head}{tail}");
        let scrubbed = scrub_credentials(&format!("{key}{separator}{value}{after}"));
        prop_assert!(scrubbed.contains(&format!("{head}*[REDACTED]")), "got {scrubbed:?}");
        prop_assert!(!scrubbed.contains(&tail), "value survived: {scrubbed:?}");
        prop_assert!(scrubbed.ends_with(&after), "following text lost: {scrubbed:?}");
    }

    #[test]
    fn credential_keyed_json_values_are_replaced_whole(value in json_with_credentials()) {
        let scrubbed = scrub_credentials_value(value.clone());
        assert_credentials_replaced(&value, &scrubbed)?;
    }
}

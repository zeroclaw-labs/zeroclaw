//! Credential redaction for rendering boundaries (logs, observer events,
//! provider error messages, and UI-facing turn events).
//!
//! Keeping the canonical redaction rules in `zeroclaw-infra` lets
//! `zeroclaw-providers`, `zeroclaw-observability`, `zeroclaw-runtime`,
//! hooks, and SOP share one implementation without depending on the agent
//! loop or provider clients.

use regex::Regex;
use std::sync::LazyLock;

/// Single source of truth for `(key_prefix, canonical_model_provider_family)`
/// pairs used by secret scrubbing and provider key-prefix validation. Order
/// matters: longer prefixes must come before shorter ones that share a head
/// (`sk-ant-` and `sk-or-` must precede `sk-`).
pub const KEY_PREFIX_MODEL_PROVIDERS: &[(&str, &str)] = &[
    ("sk-ant-", "anthropic"),
    ("sk-or-", "openrouter"),
    ("sk-", "openai"),
    ("gsk_", "groq"),
    ("pplx-", "perplexity"),
    ("xai-", "xai"),
    ("nvapi-", "nvidia"),
    ("KEY-", "telnyx"),
    ("zcr_", "zerorouter"),
];

/// A credential-named key and its value. An HTTP auth scheme word (`Bearer`,
/// `Basic`) between the separator and the value is kept and the token after it
/// redacted. Values under 8 characters are left alone so that short ordinary
/// values (`token: none`) stay readable.
pub static SENSITIVE_KV_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(authorization|token|api[_-]?key|password|secret|user[_-]?key|bearer|credential|set[_-]?cookie|cookie)["']?\s*[:=]\s*(?P<scheme>(?:bearer|basic)\s+)?(?:"([^"]{8,})"|'([^']{8,})'|([a-zA-Z0-9_\-\./+=~]{8,}))"#)
        .expect("static sensitive key-value regex must compile")
});

/// The password in a URL's userinfo, `scheme://user:password@host`. Its place
/// alone marks it as a credential, so it is redacted whatever its length; the
/// user and host stay. Userinfo ends before any `/`, `?` or `#`, so an `@`
/// in a path, query or fragment is not taken for the end of a password.
pub static URL_USERINFO_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\b([a-z][a-z0-9+.\-]*://[^\s:/?#@"'<>]*:)[^\s/?#@"'<>]+@"#)
        .expect("static URL userinfo regex must compile")
});

/// Query parameters that carry a credential under a name the key regex above
/// does not catch: API keys passed as `key=`, and URL signatures. Matched only
/// right after `?` or `&`, so free text such as `monkey: bananas123` is left
/// alone, and only these names, so `?page=2` stays readable. Values under 8
/// characters are left alone, as for the key regex.
pub static CREDENTIAL_QUERY_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)([?&](?:key|sig|signature|x-amz-signature|x-goog-signature)=)[^&#\s"'<>()\[\]{}]{8,}"#)
        .expect("static credential query regex must compile")
});

pub static SENSITIVE_KEY_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(authorization|token|api[_-]?key|password|secret|user[_-]?key|bearer|credential|set[_-]?cookie|cookie)"#)
        .expect("static sensitive-key regex must compile")
});

pub static IMAGE_DATA_URI_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[IMAGE:data:[^\]]*\]").expect("static image data URI regex must compile")
});

const REDACTED_CREDENTIAL_VALUE: &str = "[REDACTED]";

/// Heuristic for argument keys that should have their value redacted in
/// human-readable summaries. Matches anywhere in the (lowercased) key:
/// covers `api_key`, `api-key`, `apiKey`, `oauth_token`, `secret`,
/// `password`, `auth_token`, `bearer`, `client_secret`, `private_key`, etc.
/// Shared conservative heuristic for summary surfaces. A caller must still
/// avoid rendering untrusted composite values by default.
pub fn looks_like_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    [
        "secret",
        "password",
        "passwd",
        "token",
        "api_key",
        "api-key",
        "apikey",
        "auth",
        "bearer",
        "private_key",
        "private-key",
        "privatekey",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn is_secret_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')
}

/// Byte length of the run of secret characters that starts `text`.
fn secret_token_len(text: &str) -> usize {
    text.find(|c: char| !is_secret_char(c))
        .unwrap_or(text.len())
}

/// Remove credentials from HTTP(S) URLs embedded in error text.
///
/// Query and fragment punctuation cannot safely identify where a credential
/// ends: commas, apostrophes, and parentheses are all legal data. Treat the
/// URL's entire non-whitespace query or fragment tail as sensitive instead.
/// This also covers credential parameter names that the sanitizer does not know
/// about. URL userinfo is likewise always sensitive and is replaced as one unit
/// while retaining the host and path needed for an actionable endpoint
/// diagnostic.
fn scrub_url_credentials(input: &str) -> String {
    let lowercase = input.to_ascii_lowercase();
    let mut scrubbed = String::with_capacity(input.len());
    let mut cursor = 0;

    // Every split below is at an offset found in `input` or in its
    // ASCII-lowercased copy, which has the same char boundaries, so none can
    // fail. A failed split would stop without copying the rest of the text.
    while cursor < input.len() {
        let (Some((_, remaining)), Some((_, remaining_lowercase))) = (
            input.split_at_checked(cursor),
            lowercase.split_at_checked(cursor),
        ) else {
            break;
        };
        let next_http = remaining_lowercase.find("http://");
        let next_https = remaining_lowercase.find("https://");
        let Some(relative_url_start) = (match (next_http, next_https) {
            (Some(http), Some(https)) => Some(http.min(https)),
            (Some(http), None) => Some(http),
            (None, Some(https)) => Some(https),
            (None, None) => None,
        }) else {
            scrubbed.push_str(remaining);
            break;
        };
        let Some((before_url, url_tail)) = remaining.split_at_checked(relative_url_start) else {
            break;
        };
        scrubbed.push_str(before_url);

        let url_token = url_tail
            .split_once(char::is_whitespace)
            .map_or(url_tail, |(token, _)| token);
        let without_query_or_fragment = url_token
            .split_once(['?', '#'])
            .map_or(url_token, |(head, _)| head);
        let (scheme, after_scheme) = match without_query_or_fragment.split_once("://") {
            Some((scheme, after_scheme)) => (Some(scheme), after_scheme),
            None => (None, without_query_or_fragment),
        };
        let (authority, path) = match after_scheme.split_once('/') {
            Some((authority, path)) => (authority, Some(path)),
            None => (after_scheme, None),
        };
        if let Some((_, host)) = authority.rsplit_once('@') {
            if let Some(scheme) = scheme {
                scrubbed.push_str(scheme);
                scrubbed.push_str("://");
            }
            scrubbed.push_str("[REDACTED]@");
            scrubbed.push_str(host);
            if let Some(path) = path {
                scrubbed.push('/');
                scrubbed.push_str(path);
            }
        } else {
            scrubbed.push_str(without_query_or_fragment);
        }
        cursor += relative_url_start + url_token.len();
    }

    scrubbed
}

/// Scrub known secret-like token prefixes from error and export strings.
/// Provider API-key prefixes come from [`KEY_PREFIX_MODEL_PROVIDERS`];
/// non-provider prefixes cover Slack, GitHub, and Google/Gemini credentials.
/// Complete query strings and fragments are removed from embedded HTTP(S) URLs
/// because either suffix may carry credentials under provider-specific names.
pub fn scrub_secret_patterns(input: &str) -> String {
    const NON_PROVIDER_SECRET_PREFIXES: &[&str] = &[
        "xoxb-",
        "xoxp-",
        "ghp_",
        "gho_",
        "ghu_",
        "github_pat_",
        "AIza",
    ];

    let mut scrubbed = scrub_url_credentials(input);

    for prefix in KEY_PREFIX_MODEL_PROVIDERS
        .iter()
        .map(|(prefix, _)| *prefix)
        .chain(NON_PROVIDER_SECRET_PREFIXES.iter().copied())
    {
        let mut search_from = 0;
        // `search_from` is always the end of a matched prefix or of an inserted
        // `[REDACTED]`, so `get` never misses.
        while let Some((before, after_prefix)) = scrubbed
            .get(search_from..)
            .and_then(|rest| rest.split_once(prefix))
        {
            let start = search_from + before.len();
            let content_start = start + prefix.len();
            let end = content_start + secret_token_len(after_prefix);

            // Bare prefixes like "sk-" should not stop future scans.
            if end == content_start {
                search_from = content_start;
                continue;
            }

            scrubbed.replace_range(start..end, "[REDACTED]");
            search_from = start + "[REDACTED]".len();
        }
    }

    scrubbed
}

pub fn scrub_credentials(input: &str) -> String {
    let scrubbed = SENSITIVE_KV_REGEX
        .replace_all(input, |caps: &regex::Captures| {
            let full_match = &caps[0];
            let key = &caps[1];
            let scheme = caps.name("scheme").map_or("", |m| m.as_str());
            let val = caps
                .get(3)
                .or(caps.get(4))
                .or(caps.get(5))
                .map_or("", |m| m.as_str());

            // Preserve first 4 chars for context, then redact. Taking whole
            // chars never splits a multi-byte UTF-8 sequence.
            let prefix: String = if val.len() > 4 {
                val.chars().take(4).collect()
            } else {
                String::new()
            };
            let prefix = format!("{scheme}{prefix}");

            if full_match.contains(':') {
                if full_match.contains('"') {
                    format!("\"{key}\": \"{prefix}*[REDACTED]\"")
                } else {
                    format!("{key}: {prefix}*[REDACTED]")
                }
            } else if full_match.contains('=') {
                if full_match.contains('"') {
                    format!("{key}=\"{prefix}*[REDACTED]\"")
                } else {
                    format!("{key}={prefix}*[REDACTED]")
                }
            } else {
                format!("{key}: {prefix}*[REDACTED]")
            }
        })
        .to_string();
    let scrubbed = URL_USERINFO_REGEX.replace_all(&scrubbed, "${1}[REDACTED]@");
    CREDENTIAL_QUERY_REGEX
        .replace_all(&scrubbed, "${1}[REDACTED]")
        .into_owned()
}

/// Whether a JSON key denotes a credential value on a human-facing surface.
///
/// Keep every rendering boundary on this classifier so a top-level scalar does
/// not lose the credential context before structured redaction can inspect it.
pub fn is_credential_key(key: &str) -> bool {
    looks_like_secret_key(key) || SENSITIVE_KEY_REGEX.is_match(key)
}

/// Structured-aware credential scrub for a JSON value bound for a human-facing
/// surface. Object entries whose key names a credential have their entire value
/// replaced with a marker, preserving the key. Every other string leaf still
/// runs through the text [`scrub_credentials`] so inline `token=...` patterns
/// inside unrelated fields are caught too. Serialize-then-scrub would corrupt
/// key names that merely contain a sensitive word (e.g. `access_token`), so this
/// walks the value instead. Same rendering-boundary contract as
/// [`scrub_credentials`].
pub fn scrub_credentials_value(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let scrubbed = map
                .into_iter()
                .map(|(key, val)| {
                    if is_credential_key(&key) {
                        (
                            key,
                            serde_json::Value::String(REDACTED_CREDENTIAL_VALUE.to_string()),
                        )
                    } else {
                        (key, scrub_credentials_value(val))
                    }
                })
                .collect();
            serde_json::Value::Object(scrubbed)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(scrub_credentials_value).collect())
        }
        serde_json::Value::String(s) => serde_json::Value::String(scrub_credentials(&s)),
        other => other,
    }
}

fn elide_image_data(content: &str) -> String {
    IMAGE_DATA_URI_REGEX
        .replace_all(content, "[IMAGE:<image data elided>]")
        .into_owned()
}

/// Scrub inline image data URIs, known secret prefixes, URL credentials, and
/// key-value secrets before exporting text to telemetry or audit sinks.
pub fn scrub_for_export(content: &str) -> String {
    scrub_credentials(&scrub_secret_patterns(&elide_image_data(content)))
}

#[cfg(test)]
mod tests {
    use super::{is_credential_key, scrub_credentials, scrub_credentials_value, scrub_for_export};

    #[test]
    fn credential_key_classification_combines_shared_secret_policies() {
        for key in ["private_key", "api_key", "cookie", "set-cookie", "user-key"] {
            assert!(is_credential_key(key), "expected credential key: {key}");
        }
        assert!(!is_credential_key("status"));
    }

    #[test]
    fn a_credential_key_redacts_its_value_whatever_the_shape() {
        let value = serde_json::json!({
            "api_key": {"value": "NESTEDSECRET"},
            "token": ["ARRAYSECRET"],
            "password": 12345678,
            "secret": true,
            "credential": null,
        });

        let scrubbed = scrub_credentials_value(value);
        let wire = serde_json::to_string(&scrubbed).expect("serializable");

        for secret in ["NESTEDSECRET", "ARRAYSECRET", "12345678"] {
            assert!(
                !wire.contains(secret),
                "{secret} must not survive scrubbing"
            );
        }
        for key in ["api_key", "token", "password", "secret"] {
            assert_eq!(scrubbed[key], "[REDACTED]", "{key} must be replaced whole");
        }
        assert_eq!(scrubbed["credential"], "[REDACTED]");
    }

    #[test]
    fn scrub_credentials_value_redacts_nested_secret_and_keeps_key() {
        let input = serde_json::json!({
            "body": {"access_token": "sk-live-abcdef0123456789", "status": "ok"},
            "count": 3
        });
        let out = scrub_credentials_value(input);
        let token = out["body"]["access_token"].as_str().unwrap();
        assert!(token.contains("[REDACTED]"));
        assert!(!token.contains("abcdef0123456789"));
        assert_eq!(out["body"]["status"], "ok");
        assert_eq!(out["count"], 3);
    }

    #[test]
    fn scrub_credentials_value_redacts_authorization_and_cookie_keys() {
        let input = serde_json::json!({
            "body": {
                "authorization": "Bearer sk-live-abcdef0123456789",
                "cookie": "session=deadbeefcafebabe0123",
                "set-cookie": "sid=9f8e7d6c5b4a3210feed",
                "status": "ok"
            }
        });
        let out = scrub_credentials_value(input);
        let authorization = out["body"]["authorization"].as_str().unwrap();
        assert!(authorization.contains("[REDACTED]"));
        assert!(!authorization.contains("sk-live-abcdef0123456789"));
        let cookie = out["body"]["cookie"].as_str().unwrap();
        assert!(cookie.contains("[REDACTED]"));
        assert!(!cookie.contains("deadbeefcafebabe0123"));
        let set_cookie = out["body"]["set-cookie"].as_str().unwrap();
        assert!(set_cookie.contains("[REDACTED]"));
        assert!(!set_cookie.contains("9f8e7d6c5b4a3210feed"));
        assert_eq!(out["body"]["status"], "ok");
    }

    #[test]
    fn scrub_credentials_value_matches_summary_secret_key_policy() {
        let input = serde_json::json!({"body": {"private_key": "tiny"}});
        let out = scrub_credentials_value(input);

        assert_eq!(out["body"]["private_key"], "[REDACTED]");
        assert_ne!(out["body"]["private_key"], "tiny");
    }

    #[test]
    fn scrub_credentials_value_replaces_every_credential_value_shape() {
        let input = serde_json::json!({
            "body": {
                "numeric_token": 1234,
                "credentials": {"value": "tiny"},
                "auth_enabled": true,
                "status": "ok"
            }
        });
        let out = scrub_credentials_value(input);

        for key in ["numeric_token", "credentials", "auth_enabled"] {
            assert_eq!(out["body"][key], "[REDACTED]");
        }
        assert_eq!(out["body"]["status"], "ok");
    }

    #[test]
    fn scrub_credentials_redacts_unquoted_base64_credential_values() {
        let input = "token=QWxh+GRpbjpvcGVu/IHNlc2FtZQ== next=public";
        let scrubbed = scrub_credentials(input);

        assert_eq!(scrubbed, "token=QWxh*[REDACTED] next=public");
        assert!(!scrubbed.contains("IHNlc2FtZQ"));
        assert!(!scrubbed.contains("=="));
    }

    #[test]
    fn scrub_credentials_redacts_quoted_base64_credential_values() {
        let input = r#"secret="QWxhZGRpbjpvcGVu/IHNlc2FtZQ==""#;
        let scrubbed = scrub_credentials(input);

        assert_eq!(scrubbed, r#"secret="QWxh*[REDACTED]""#);
        assert!(!scrubbed.contains("IHNlc2FtZQ"));
        assert!(!scrubbed.contains("=="));
    }

    #[test]
    fn scrub_for_export_elides_image_data_and_scrubs_prefixes_and_kv() {
        let raw = "see [IMAGE:data:image/png;base64,AAAA] token=secretvalue123 ghp_abcdef12345";
        let out = scrub_for_export(raw);
        assert!(out.contains("[IMAGE:<image data elided>]"));
        assert!(!out.contains("AAAA"));
        assert!(!out.contains("secretvalue123"));
        assert!(!out.contains("ghp_abcdef12345"));
    }

    #[test]
    fn scrub_credentials_redacts_token_after_auth_scheme() {
        let bearer = "curl -H 'Authorization: Bearer abcdefghijklmnop1234' https://x";
        assert_eq!(
            scrub_credentials(bearer),
            "curl -H 'Authorization: Bearer abcd*[REDACTED]' https://x"
        );
        let basic = "Authorization: Basic dXNlcjpzM2NyZXQ=";
        assert_eq!(
            scrub_credentials(basic),
            "Authorization: Basic dXNl*[REDACTED]"
        );
    }

    #[test]
    fn scrub_credentials_redacts_tokens_containing_tilde() {
        assert_eq!(
            scrub_credentials("Authorization: Bearer ab~cdefghijklmnop"),
            "Authorization: Bearer ab~c*[REDACTED]"
        );
        assert_eq!(
            scrub_credentials("Authorization: Bearer abcdefgh~ijklmnop"),
            "Authorization: Bearer abcd*[REDACTED]"
        );
    }

    #[test]
    fn scrub_credentials_redacts_url_password_and_keeps_user_and_host() {
        let input = "git clone https://alice:hunter2@example.com/repo.git";
        assert_eq!(
            scrub_credentials(input),
            "git clone https://alice:[REDACTED]@example.com/repo.git"
        );
        let dsn = "redis://:s3cret@h:6379";
        assert_eq!(scrub_credentials(dsn), dsn.replace("s3cret", "[REDACTED]"));
        let full = "https://alice:hunter2@example.com/p?x=y#z";
        assert_eq!(
            scrub_credentials(full),
            full.replace("hunter2", "[REDACTED]")
        );
        for untouched in [
            "ssh://git@example.com:22/repo",
            "http://example.com:8080/a@b",
            "http://example.com:8080?email=user@example.org",
            "http://example.com:8080#user@example.org",
            "http://user?x=1:2@example.org",
            "http://[::1]:8080/",
            "mail user@host or mailto:ops@example.com",
            r#"{"url":"http://api.example.com:8443","contact":"ops@example.com"}"#,
        ] {
            assert_eq!(scrub_credentials(untouched), untouched);
        }
    }

    #[test]
    fn scrub_credentials_redacts_credential_query_keys_only() {
        let input = "https://x.test/v1?key=AIzaSyA1b2c3d4e5&page=2&sig=0a1b2c3d4e5f6789";
        assert_eq!(
            scrub_credentials(input),
            "https://x.test/v1?key=[REDACTED]&page=2&sig=[REDACTED]"
        );
        let signed = "https://b.test/o?X-Amz-Signature=deadbeefcafe0123&signature=f00dfeed99";
        assert_eq!(
            scrub_credentials(signed),
            "https://b.test/o?X-Amz-Signature=[REDACTED]&signature=[REDACTED]"
        );
        let j = r#"{"url":"https://h/?key=12345678","next":2}"#;
        assert_eq!(scrub_credentials(j), j.replace("12345678", "[REDACTED]"));
    }

    #[test]
    fn scrub_credentials_leaves_ordinary_and_short_values_alone() {
        for input in [
            "https://x.test/list?page=2&per_page=50",
            "monkey: bananas123",
            "https://x.test/?monkey=bananas12345",
            "https://x.test/?keyboard=qwertyuiop",
            "https://x.test/?key=short&sig=abc",
            "Authorization: Bearer short",
            "token: none",
        ] {
            assert_eq!(scrub_credentials(input), input);
        }
    }

    #[test]
    fn scrub_credentials_value_redacts_new_forms_inside_unrelated_keys() {
        let input = serde_json::json!({
            "cmd": "curl -H 'Authorization: Bearer abcdefghijklmnop1234' https://u:p4ss@h.test/?sig=0a1b2c3d4e5f6789&page=2",
            "url": "https://h.test/?key=AIzaSyA1b2c3d4e5"
        });
        let out = scrub_credentials_value(input);
        assert_eq!(
            out["cmd"],
            "curl -H 'Authorization: Bearer abcd*[REDACTED]' https://u:[REDACTED]@h.test/?sig=[REDACTED]&page=2"
        );
        assert_eq!(out["url"], "https://h.test/?key=[REDACTED]");
    }
}

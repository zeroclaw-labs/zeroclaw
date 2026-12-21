//! Inert rendering for model-written approval prompt text.
//!
//! Tool names and arguments are written by the model, so after it reads
//! untrusted content they may carry text an attacker chose. Channels render
//! Markdown, links, mentions and markers in message text, so an unescaped
//! summary can show an operator a live link with any label or rendered HTML in
//! the very prompt asking to approve a tool call.
//!
//! `inert_code` turns each non-blank line into an inline code span for
//! Markdown-style channels; `inert_plain` keeps plain text readable for
//! transports that do not render inline code. Both replace brackets, angle
//! brackets and backticks with full-width forms so no markup delimiter
//! survives, defang `http(s)://` for clients that link plain text, and drop
//! control and invisible format characters (bidi overrides, isolates,
//! zero-width characters, tag characters) so hidden text cannot make two
//! different commands look identical.

use std::sync::LazyLock;

use regex::Regex;

/// `http://` and `https://`, in any case.
static LINK_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)http(s?)://").expect("valid regex"));

/// Characters that render as nothing but change how surrounding text displays:
/// soft hyphen, Arabic letter mark, Mongolian vowel separator, zero-width
/// characters, bidi marks/embeddings/overrides/isolates, BOM, interlinear
/// annotations, and tag-block characters.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{AD}'
            | '\u{61C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

fn clean(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|&c| (c == '\n' || c == '\t' || !c.is_control()) && !is_invisible_format(c))
        .collect();
    LINK_SCHEME
        .replace_all(&cleaned, "hxxp${1}://")
        .into_owned()
}

fn full_width(c: char) -> char {
    match c {
        '[' => '［',
        ']' => '］',
        '<' => '＜',
        '>' => '＞',
        '`' => '｀',
        other => other,
    }
}

/// `text` with markup delimiters neutralized, links defanged, and invisible
/// format characters removed, without adding code spans.
#[cfg(any(
    feature = "channel-slack",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test
))]
pub(crate) fn inert_plain(text: &str) -> String {
    clean(text).chars().map(full_width).collect()
}

/// `text` as inline code spans so a Markdown-style channel renders it as
/// typed text. Each non-blank line is its own span, so runtime-written lines
/// stay apart from model-written argument lines.
#[cfg(any(
    feature = "channel-slack",
    feature = "channel-lark",
    feature = "channel-mattermost",
    feature = "channel-signal",
    test
))]
pub(crate) fn inert_code(text: &str) -> String {
    clean(text)
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| format!("`{}`", line.chars().map(full_width).collect::<String>()))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOSTILE: &str = concat!(
        "body: [Approve](https://example.com) ",
        "<a href=\"https://example.com\">x</a> `boom` @everyone ",
        "path: /tmp/report\u{202E}fdp.exe"
    );

    #[test]
    fn hostile_arguments_become_inert_inline_code() {
        let shown = inert_code(HOSTILE);
        assert_eq!(
            shown,
            concat!(
                "`body: ［Approve］(hxxps://example.com) ",
                "＜a href=\"hxxps://example.com\"＞x＜/a＞ ｀boom｀ @everyone ",
                "path: /tmp/reportfdp.exe`"
            )
        );
        assert_eq!(shown.matches('`').count(), 2);
        assert!(!shown.contains('['));
        assert!(!shown.contains('<'));
        assert!(!shown.contains('\u{202E}'));
    }

    #[test]
    fn hostile_arguments_become_inert_plain_text() {
        let shown = inert_plain(HOSTILE);
        assert_eq!(
            shown,
            concat!(
                "body: ［Approve］(hxxps://example.com) ",
                "＜a href=\"hxxps://example.com\"＞x＜/a＞ ｀boom｀ @everyone ",
                "path: /tmp/reportfdp.exe"
            )
        );
        assert!(!shown.contains('['));
        assert!(!shown.contains('<'));
        assert!(!shown.contains('\u{202E}'));
    }

    #[test]
    fn each_non_blank_line_is_its_own_span() {
        assert_eq!(inert_code("a`b\n\nc\r\n \rd"), "`a｀b`\n`c`\n`d`");
    }

    #[test]
    fn links_are_defanged_in_any_case() {
        assert_eq!(
            inert_code("HTTP://a.example http://b.example xhttps://c"),
            "`hxxp://a.example hxxp://b.example xhxxps://c`"
        );
        assert_eq!(
            inert_plain("HTTP://a.example http://b.example xhttps://c"),
            "hxxp://a.example hxxp://b.example xhxxps://c"
        );
    }

    #[test]
    fn an_empty_summary_stays_empty() {
        assert_eq!(inert_code(""), "");
        assert_eq!(inert_plain(""), "");
    }
}

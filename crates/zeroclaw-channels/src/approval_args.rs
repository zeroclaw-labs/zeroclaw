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

/// WhatsApp uses `*`, `_` and `~` as inline formatting markers, so plain-text
/// approval arguments must not leave them active.
#[cfg(any(
    feature = "channel-slack",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test
))]
fn full_width_plain(c: char) -> char {
    match c {
        '*' => '＊',
        '_' => '＿',
        '~' => '～',
        other => full_width(other),
    }
}

/// Raw characters per inline-code span. Bounded so channels with per-block
/// limits (Slack's 3,000-character section, Discord's 2,000-character message,
/// even after entity escaping) always split before wrapping and never inside a
/// span.
#[cfg(any(
    feature = "channel-slack",
    feature = "channel-lark",
    feature = "channel-mattermost",
    feature = "channel-signal",
    test
))]
const INERT_CODE_LINE_MAX_CHARS: usize = 400;

/// `text` with markup delimiters neutralized, links defanged, and invisible
/// format characters removed, without adding code spans.
#[cfg(any(
    feature = "channel-slack",
    feature = "channel-whatsapp-cloud",
    feature = "whatsapp-web",
    test
))]
pub(crate) fn inert_plain(text: &str) -> String {
    clean(text).chars().map(full_width_plain).collect()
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
    let mut lines = Vec::new();
    for line in clean(text).split('\n').map(str::trim) {
        if line.is_empty() {
            continue;
        }
        let mut span = String::new();
        let mut span_len = 0;
        for c in line.chars() {
            if span_len == INERT_CODE_LINE_MAX_CHARS {
                lines.push(format!("`{span}`"));
                span.clear();
                span_len = 0;
            }
            span.push(full_width(c));
            span_len += 1;
        }
        if !span.is_empty() {
            lines.push(format!("`{span}`"));
        }
    }
    lines.join("\n")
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
    fn long_lines_split_before_wrapping() {
        let line = "&".repeat(INERT_CODE_LINE_MAX_CHARS + 1);
        let shown = inert_code(&line);
        let spans: Vec<&str> = shown.lines().collect();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].chars().count(), INERT_CODE_LINE_MAX_CHARS + 2);
        assert_eq!(spans[1], "`&`");
        assert!(
            spans
                .iter()
                .all(|span| span.starts_with('`') && span.ends_with('`'))
        );
        assert_eq!(shown.matches('`').count(), 4);
    }

    #[test]
    fn plain_text_neutralizes_whatsapp_formatting_markers() {
        assert_eq!(
            inert_plain("a *bold* _italic_ ~strike~ `mono`"),
            "a ＊bold＊ ＿italic＿ ～strike～ ｀mono｀"
        );
    }

    #[test]
    fn an_empty_summary_stays_empty() {
        assert_eq!(inert_code(""), "");
        assert_eq!(inert_plain(""), "");
    }
}

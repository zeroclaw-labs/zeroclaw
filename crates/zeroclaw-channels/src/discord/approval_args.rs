//! Tool name and arguments for Discord approval prompts, shown as inert text.
//!
//! A tool's arguments are written by the model, so after it reads untrusted
//! content they may carry text an attacker chose. Discord renders Markdown,
//! mentions, and custom emoji in message text, so an unescaped summary can
//! display a live link with any label or a spoofed mention in front of the
//! operator deciding whether to approve. Each non-blank line becomes an inline
//! code span; brackets, angle brackets, and backticks become full-width so they
//! cannot close the span, and links are defanged for clients that link plain
//! text. Invisible format characters are dropped so hidden text cannot make two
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

pub(super) fn inert(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|&c| (c == '\n' || c == '\t' || !c.is_control()) && !is_invisible_format(c))
        .collect();
    LINK_SCHEME
        .replace_all(&cleaned, "hxxp${1}://")
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| format!("`{}`", line.chars().map(full_width).collect::<String>()))
        .collect::<Vec<_>>()
        .join("\n")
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
        let shown = inert(HOSTILE);
        assert_eq!(
            shown,
            concat!(
                "`body: ［Approve］(hxxps://example.com) ",
                "＜a href=\"hxxps://example.com\"＞x＜/a＞ ｀boom｀ @everyone ",
                "path: /tmp/reportfdp.exe`"
            )
        );
        // No raw markup delimiters survive outside the one code span.
        assert_eq!(shown.matches('`').count(), 2);
        assert!(!shown.contains('['));
        assert!(!shown.contains('<'));
        assert!(!shown.contains('\u{202E}'));
    }

    #[test]
    fn each_non_blank_line_is_its_own_span() {
        assert_eq!(inert("a`b\n\nc\r\n \rd"), "`a｀b`\n`c`\n`d`");
    }

    #[test]
    fn links_are_defanged_in_any_case() {
        assert_eq!(
            inert("HTTP://a.example http://b.example xhttps://c"),
            "`hxxp://a.example hxxp://b.example xhxxps://c`"
        );
    }

    #[test]
    fn an_empty_summary_stays_empty() {
        assert_eq!(inert(""), "");
    }
}

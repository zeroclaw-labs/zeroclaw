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

/// Keep every raw line short enough that Discord's 2,000-character message
/// chunker breaks at a newline rather than inside a code span.
const INERT_LINE_MAX_CHARS: usize = 900;

pub(super) fn inert(text: &str) -> String {
    let cleaned: String = text
        .chars()
        .filter(|&c| (c == '\n' || c == '\t' || !c.is_control()) && !is_invisible_format(c))
        .collect();
    let cleaned = LINK_SCHEME.replace_all(&cleaned, "hxxp${1}://");
    let mut lines = Vec::new();
    for line in cleaned.split('\n').map(str::trim) {
        if line.is_empty() {
            continue;
        }
        let mut span = String::new();
        let mut span_len = 0;
        for c in line.chars() {
            if span_len == INERT_LINE_MAX_CHARS {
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
    fn long_lines_split_before_wrapping() {
        let line = "&".repeat(INERT_LINE_MAX_CHARS + 1);
        let shown = inert(&line);
        let spans: Vec<&str> = shown.lines().collect();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].chars().count(), INERT_LINE_MAX_CHARS + 2);
        assert_eq!(spans[1], "`&`");
        assert!(
            spans
                .iter()
                .all(|span| span.starts_with('`') && span.ends_with('`'))
        );
        assert_eq!(shown.matches('`').count(), 4);
    }

    #[test]
    fn an_empty_summary_stays_empty() {
        assert_eq!(inert(""), "");
    }
}

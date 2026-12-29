//! The tool name and arguments of a Matrix approval prompt, shown as inert text.
//!
//! A tool's arguments are written by the model, so after it has read untrusted content they
//! may carry text an attacker chose. The prompt goes out through the channel's `send`, which
//! acts on `[image:…]`, `[file:…]` and similar markers and renders the rest as Markdown.
//! Unescaped, `[Approve](https://…)` would be a live link with any label, `<a href=…>`
//! rendered HTML, `[file:notes.txt]` an upload from the workspace, and `[image:https://…]`
//! an image the bot fetches from a URL the attacker chose and posts above the prompt, all in
//! front of an operator deciding whether to approve. Telegram escapes the same summary, and the
//! tool name, as HTML for the same reason.

use std::sync::LazyLock;

use regex::Regex;

/// `http://` and `https://`, in any case.
static LINK_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)http(s?)://").expect("valid regex"));

/// `text` as Markdown code spans that Matrix shows as typed: no Markdown, HTML or link inside
/// them is rendered. Each non-blank line becomes its own span, one per line, so a line the
/// runtime wrote (such as a delegate's attribution) stays apart from the model's arguments; a
/// single line break does not start a new paragraph. Brackets, angle brackets and backticks
/// become their full-width forms, so no marker is parsed and nothing renders even if a span is
/// cut short; and links are defanged to `hxxp(s)://`, for clients that link plain text.
pub(super) fn inert(text: &str) -> String {
    LINK_SCHEME
        .replace_all(text, "hxxp${1}://")
        .split(['\n', '\r'])
        .filter(|line| !line.trim().is_empty())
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
    use matrix_sdk::ruma::events::room::message::RoomMessageEventContent;

    use super::*;

    const HOSTILE: &str = concat!(
        "body: [Approve](https://example.com) ",
        "<a href=\"https://example.com\">x</a> [image:https://example.com/x.png] [file:notes.txt]"
    );

    fn formatted_body(text: &str) -> Option<String> {
        let content = serde_json::to_value(RoomMessageEventContent::text_markdown(text))
            .expect("content serializes");
        content
            .get("formatted_body")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    #[test]
    fn hostile_arguments_render_as_one_code_span() {
        let shown = inert(HOSTILE);
        assert_eq!(
            shown,
            concat!(
                "`body: ［Approve］(hxxps://example.com) ",
                "＜a href=\"hxxps://example.com\"＞x＜/a＞ ［image:hxxps://example.com/x.png］ ［file:notes.txt］`"
            )
        );
        let html = formatted_body(&shown).expect("a code span is formatted");
        assert!(
            html.starts_with("<code>") && html.ends_with("</code>"),
            "{html}"
        );
        assert!(!html.contains("<a"), "{html}");
    }

    #[test]
    fn no_marker_survives() {
        let (text, markers) = super::super::markers::parse(&inert(HOSTILE));
        assert!(markers.is_empty(), "{markers:?}");
        assert_eq!(text, inert(HOSTILE));
    }

    #[test]
    fn a_cut_span_still_renders_nothing() {
        let shown = inert(HOSTILE);
        let cut: String = shown.chars().take(shown.chars().count() - 1).collect();
        let html = formatted_body(&cut).unwrap_or_default();
        assert!(!html.contains("<a") && !html.contains("<code>"), "{html}");
    }

    #[test]
    fn backticks_cannot_close_a_span_and_each_line_gets_its_own() {
        assert_eq!(inert("a`b\n\nc\r\n \rd"), "`a｀b`\n`c`\n`d`");
    }

    #[test]
    fn an_attribution_line_stays_apart_from_the_arguments() {
        let shown =
            inert("Independent delegate \"worker\" from \"main\"\ncommand: [file:notes.txt]");
        assert_eq!(
            shown,
            "`Independent delegate \"worker\" from \"main\"`\n`command: ［file:notes.txt］`"
        );
        let html = formatted_body(&shown).expect("code spans are formatted");
        assert_eq!(html.matches("<code>").count(), 2, "{html}");
        assert!(html.contains("</code><br />"), "{html}");
        assert!(!html.contains("<p>"), "{html}");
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

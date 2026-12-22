//! Make untrusted text safe to print on the operator's terminal.
//!
//! Text from a plugin registry, a manifest or a memory entry can come from
//! someone other than the operator. Printed raw, an escape sequence in it
//! could recolor text, move the cursor, rewrite earlier lines or set the
//! window title, and a bidirectional override could make one name read as
//! another. The functions here remove escape sequences whole (not just the
//! escape byte, which would leave `[31m` behind), including their 8-bit
//! forms and intermediate bytes, and drop the remaining control characters
//! and invisible formatting characters ([`exact_line`] shows them escaped
//! instead, so identifiers stay distinct).

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Clean text for one line of output: escape sequences, control characters
/// and invisible formatting characters are removed, each run of whitespace
/// (line breaks included) collapses to one space, and both ends are trimmed.
#[must_use]
pub fn single_line(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut gap = false;
    while let Some(ch) = next_visible(&mut chars) {
        if ch.is_whitespace() || ch.is_control() {
            gap = true;
        } else {
            if gap && !cleaned.is_empty() {
                cleaned.push(' ');
            }
            gap = false;
            cleaned.push(ch);
        }
    }
    cleaned
}

/// Clean a multi-line body: the same removals as [`single_line`], but line
/// feeds and tabs are kept so the text keeps its layout. Carriage returns are
/// dropped, since one could send the cursor back over an earlier part of the
/// line, and other control characters become a space.
#[must_use]
pub fn multi_line(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = next_visible(&mut chars) {
        match ch {
            '\n' | '\t' => cleaned.push(ch),
            '\r' => {}
            c if c.is_control() => cleaned.push(' '),
            c => cleaned.push(c),
        }
    }
    cleaned
}

/// Show an identifier the operator may copy back into a command, such as a
/// memory key, so that two different identifiers never print the same.
///
/// An identifier made only of printable characters and spaces prints as it
/// is, every space kept, so it can be copied back. Otherwise every control
/// character, other whitespace and invisible formatting character is shown
/// escaped (`\n`, `\t`, `\u{1b}`, `\u{200b}`), backslashes are doubled so a
/// literal `\n` stays distinct from a line break, and ` (label)` is appended
/// to mark the result as display text. `label` is the caller's localized word
/// for "escaped". A printable identifier that already ends with ` (label)` is
/// escaped the same way, so it cannot pass for an escaped one. Nothing an
/// escape sequence needs reaches the terminal raw.
#[must_use]
pub fn exact_line(text: &str, label: &str) -> String {
    let marker = format!(" ({label})");
    let hidden =
        |c: char| c != ' ' && (c.is_whitespace() || c.is_control() || is_invisible_format(c));
    if !text.ends_with(&marker) && !text.chars().any(hidden) {
        return text.to_owned();
    }
    let mut shown = String::with_capacity(text.len() + marker.len() + 8);
    for ch in text.chars() {
        if ch == '\\' {
            shown.push_str("\\\\");
        } else if hidden(ch) {
            shown.extend(ch.escape_default());
        } else {
            shown.push(ch);
        }
    }
    shown.push_str(&marker);
    shown
}

/// The next character that is not part of an escape sequence and is not an
/// invisible formatting character. Plain control characters are returned for
/// the caller to fold.
fn next_visible(chars: &mut Chars<'_>) -> Option<char> {
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => skip_escape_sequence(chars),
            // The 8-bit forms of CSI, DCS, SOS, OSC, PM and APC.
            '\u{9b}' => skip_control_sequence(chars),
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_control_string(chars),
            c if is_invisible_format(c) => {}
            c => return Some(c),
        }
    }
    None
}

/// Skip what follows an ESC: a control sequence, a control string, or a short
/// escape with optional intermediate bytes.
fn skip_escape_sequence(chars: &mut Chars<'_>) {
    match chars.peek().copied() {
        Some('[') => {
            chars.next();
            skip_control_sequence(chars);
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            skip_control_string(chars);
        }
        Some(_) => {
            while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
            // A second ESC cancels this one and starts its own sequence.
            chars.next_if(|c| *c != '\u{1b}');
        }
        None => {}
    }
}

/// Skip a control sequence's parameter and intermediate bytes, then its final
/// byte when one follows.
fn skip_control_sequence(chars: &mut Chars<'_>) {
    while chars.next_if(|c| (' '..='?').contains(c)).is_some() {}
    chars.next_if(|c| ('@'..='~').contains(c));
}

/// Skip a control string through its terminator: BEL, the 8-bit string
/// terminator, or ESC `\`. An unterminated string runs to the end of the text.
fn skip_control_string(chars: &mut Chars<'_>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{7}' | '\u{9c}' => return,
            '\u{1b}' => {
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {}
        }
    }
}

/// Characters that render as nothing but change how the text around them
/// displays: bidirectional marks, embeddings, overrides and isolates, and
/// zero-width characters.
fn is_invisible_format(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_csi_and_osc_sequences_whole() {
        assert_eq!(
            single_line("normal\u{1b}[31;1mred\u{1b}[0m normal"),
            "normalred normal"
        );
        assert_eq!(single_line("text\u{1b}]0;Title\u{7}after"), "textafter");
        assert_eq!(
            single_line("text\u{1b}]52;c;Y2F0Cg==\u{1b}\\after"),
            "textafter"
        );
        assert_eq!(single_line("\u{9b}2Jclear"), "clear");
    }

    #[test]
    fn consumes_intermediate_bytes_after_esc() {
        assert_eq!(single_line("\u{1b}(Bhello"), "hello");
        assert_eq!(single_line("\u{1b}\u{1b}[31mx"), "x");
    }

    #[test]
    fn drops_bidi_and_zero_width_characters() {
        assert_eq!(single_line("report\u{202e}fdp.exe"), "reportfdp.exe");
        assert_eq!(single_line("a\u{200b}b\u{2067}c\u{2069}"), "abc");
    }

    #[test]
    fn single_line_folds_whitespace_and_controls() {
        assert_eq!(
            single_line("  one\n\ttwo \r\n three\u{7} "),
            "one two three"
        );
    }

    #[test]
    fn exact_line_keeps_spacing_and_shows_controls_escaped() {
        assert_eq!(exact_line("team  plan", "escaped"), "team  plan");
        assert_ne!(
            exact_line("team  plan", "escaped"),
            exact_line("team plan", "escaped")
        );
        assert_eq!(exact_line(" lead ", "escaped"), " lead ");
        assert_eq!(exact_line("C:\\notes", "escaped"), "C:\\notes");
        assert_eq!(
            exact_line("a\nb\tc\u{7}d", "escaped"),
            "a\\nb\\tc\\u{7}d (escaped)"
        );
        assert_eq!(
            exact_line("key\u{1b}[31m\u{202e}red", "escaped"),
            "key\\u{1b}[31m\\u{202e}red (escaped)"
        );
    }

    #[test]
    fn exact_line_never_shows_two_identifiers_the_same() {
        let keys = [
            "a\nb",
            "a\\nb",
            "a\\\\nb",
            "a\\nb (escaped)",
            "a\u{200b}b",
            "ab",
            "a\\u{200b}b",
            "a\\u{200b}b (escaped)",
            "ab (escaped)",
            "ab (escaped) (escaped)",
            "a\tb",
            // Both escaped: only the doubled backslash tells them apart.
            "a\nb\t",
            "a\\nb\t",
            "a b",
            "a  b",
        ];
        // Also with a label that is not English and not ASCII.
        for label in ["escaped", "已转义"] {
            let mut seen = std::collections::HashMap::new();
            for key in keys.iter().copied().chain(["ab (已转义)", "a\nb (已转义)"]) {
                let shown = exact_line(key, label);
                assert!(
                    !shown
                        .chars()
                        .any(|c| c.is_control() || is_invisible_format(c)),
                    "{key:?} printed raw controls: {shown:?}"
                );
                if let Some(other) = seen.insert(shown.clone(), key) {
                    panic!("{other:?} and {key:?} both print as {shown:?}");
                }
            }
        }
    }

    #[test]
    fn multi_line_keeps_layout_but_drops_controls() {
        assert_eq!(
            multi_line("line1\r\nline2\ttab\u{7}bell\u{1b}[2J"),
            "line1\nline2\ttab bell"
        );
    }
}

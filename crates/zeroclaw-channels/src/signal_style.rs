//! Markdown to Signal text styles.
//!
//! Models write Markdown; Signal renders none of it. A Signal client styles only the ranges that
//! travel with the message. signal-cli takes them as `--text-style start:length:STYLE` (JSON-RPC
//! `textStyle`), with start and length in **UTF-16 code units**. [`markdown_to_signal`] strips the
//! Markdown markers and returns the plain text together with those ranges.
//!
//! Signal has no underline, so none is produced; SPOILER is never produced either. Anything this
//! converter does not recognise stays literal: the text a user sees is never worse than before.

/// Plain text plus the styles to send with it (`"start:length:STYLE"`, UTF-16 units).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Styled {
    pub text: String,
    pub styles: Vec<String>,
}

/// Steps one line may spend looking for closers. A pathological line (thousands of unmatched
/// openers) runs out and the rest of it stays literal, instead of costing quadratic time.
const SCAN_BUDGET: usize = 100_000;
/// Nesting depth of emphasis and links; deeper text stays literal.
const MAX_DEPTH: usize = 16;
/// More ranges than this go out unstyled: no real reply needs them, and a message that
/// signal-cli refuses for any other reason would not get the plain retry.
const MAX_STYLE_RANGES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Style {
    Bold,
    Italic,
    Strikethrough,
    Monospace,
}

impl Style {
    fn name(self) -> &'static str {
        match self {
            Style::Bold => "BOLD",
            Style::Italic => "ITALIC",
            Style::Strikethrough => "STRIKETHROUGH",
            Style::Monospace => "MONOSPACE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Range {
    start: usize,
    len: usize,
    style: Style,
}

/// The text built so far, its length in UTF-16 units, and the ranges over it.
struct Out {
    text: String,
    units: usize,
    ranges: Vec<Range>,
}

impl Out {
    fn new() -> Self {
        Out {
            text: String::new(),
            units: 0,
            ranges: Vec::new(),
        }
    }

    fn push_char(&mut self, c: char) {
        self.text.push(c);
        self.units += c.len_utf16();
    }

    fn push_str(&mut self, s: &str) {
        self.text.push_str(s);
        self.units += s.encode_utf16().count();
    }

    /// Run `f` and cover whatever it wrote with `styles`.
    fn span(&mut self, styles: &[Style], f: impl FnOnce(&mut Out)) {
        let start = self.units;
        f(self);
        let len = self.units - start;
        if len > 0 {
            for &style in styles {
                self.ranges.push(Range { start, len, style });
            }
        }
    }

    /// Append another buffer, shifting its ranges to where it landed.
    fn append(&mut self, other: Out) {
        let shift = self.units;
        self.text.push_str(&other.text);
        self.units += other.units;
        for r in other.ranges {
            self.ranges.push(Range {
                start: r.start + shift,
                ..r
            });
        }
    }
}

fn tick(budget: &mut usize) -> bool {
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    true
}

fn run_len(s: &[char], i: usize, c: char) -> usize {
    s[i..].iter().take_while(|&&x| x == c).count()
}

/// Convert Markdown to plain text plus Signal text styles.
pub fn markdown_to_signal(input: &str) -> Styled {
    let mut out = Out::new();
    let mut first = true;
    let mut fence: Option<Fence> = None;
    for line in input.split('\n') {
        if let Some(mut f) = fence.take() {
            if is_fence_close(line, f.ch, f.len) {
                f.close(&mut out);
                continue;
            }
            newline(&mut out, &mut first);
            if f.start.is_none() {
                f.start = Some(out.units);
            }
            out.push_str(line);
            fence = Some(f);
            continue;
        }
        if let Some((ch, len)) = fence_open(line) {
            fence = Some(Fence {
                ch,
                len,
                start: None,
            });
            continue;
        }
        newline(&mut out, &mut first);
        block_line(line, &mut out);
    }
    if let Some(f) = fence {
        f.close(&mut out);
    }
    finish(out)
}

/// Whether every style fits inside the text and is well formed. A message whose ranges do not
/// fit must go out unstyled: signal-cli refuses a bad range and the message would be lost.
pub fn styles_fit(styled: &Styled) -> bool {
    styled.styles.len() <= MAX_STYLE_RANGES && ranges_well_formed(styled)
}

/// Whether every range is inside the text and names a style signal-cli knows, whatever their
/// number: `styles_fit` adds the cap on top.
fn ranges_well_formed(styled: &Styled) -> bool {
    let total = styled.text.encode_utf16().count();
    styled.styles.iter().all(|s| {
        let mut parts = s.splitn(3, ':');
        let (Some(start), Some(len), Some(name)) = (parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let (Ok(start), Ok(len)) = (start.parse::<usize>(), len.parse::<usize>()) else {
            return false;
        };
        len > 0
            && start.checked_add(len).is_some_and(|end| end <= total)
            && matches!(name, "BOLD" | "ITALIC" | "STRIKETHROUGH" | "MONOSPACE")
    })
}

fn finish(mut out: Out) -> Styled {
    out.ranges.retain(|r| r.len > 0);
    out.ranges.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then(b.len.cmp(&a.len))
            .then(a.style.cmp(&b.style))
    });
    out.ranges.dedup();
    let styles = out
        .ranges
        .iter()
        .map(|r| format!("{}:{}:{}", r.start, r.len, r.style.name()))
        .collect();
    Styled {
        text: out.text,
        styles,
    }
}

fn newline(out: &mut Out, first: &mut bool) {
    if !*first {
        out.push_char('\n');
    }
    *first = false;
}

// ── block level ──────────────────────────────────────────────────

struct Fence {
    ch: char,
    len: usize,
    /// UTF-16 start of the first inner line, once there is one.
    start: Option<usize>,
}

impl Fence {
    fn close(&self, out: &mut Out) {
        if let Some(start) = self.start {
            let len = out.units - start;
            if len > 0 {
                out.ranges.push(Range {
                    start,
                    len,
                    style: Style::Monospace,
                });
            }
        }
    }
}

fn fence_open(line: &str) -> Option<(char, usize)> {
    let t = line.trim_start();
    let ch = t.chars().next().filter(|&c| matches!(c, '`' | '~'))?;
    let len = t.chars().take_while(|&c| c == ch).count();
    if len < 3 {
        return None;
    }
    // ```code``` on one line is an inline span, not a fence
    if ch == '`' && t[len..].contains('`') {
        return None;
    }
    Some((ch, len))
}

fn is_fence_close(line: &str, ch: char, len: usize) -> bool {
    let t = line.trim();
    t.chars().count() >= len && t.chars().all(|c| c == ch)
}

fn is_rule(line: &str) -> bool {
    let t: Vec<char> = line.chars().filter(|c| !c.is_whitespace()).collect();
    t.len() >= 3 && matches!(t[0], '-' | '*' | '_') && t.iter().all(|&c| c == t[0])
}

/// `# text` .. `###### text`: the text without the marker and any closing `#` run.
fn heading(line: &str) -> Option<&str> {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &t[hashes..];
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let rest = rest.trim();
    let stripped = rest.trim_end_matches('#');
    if stripped.len() != rest.len() && (stripped.is_empty() || stripped.ends_with([' ', '\t'])) {
        return Some(stripped.trim_end());
    }
    Some(rest)
}

/// `- item`, `* item`, `+ item`: the indent and the text after the marker.
fn bullet(line: &str) -> Option<(&str, &str)> {
    let t = line.trim_start_matches([' ', '\t']);
    let indent = &line[..line.len() - t.len()];
    if !t.starts_with(['-', '*', '+']) {
        return None;
    }
    let rest = &t[1..];
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    Some((indent, rest.trim_start_matches([' ', '\t'])))
}

fn block_line(line: &str, out: &mut Out) {
    let mut budget = SCAN_BUDGET;
    if is_rule(line) {
        out.push_str(line);
        return;
    }
    if let Some(content) = heading(line) {
        let start = out.units;
        let chars: Vec<char> = content.chars().collect();
        inline(&chars, out, 0, &mut budget);
        let len = out.units - start;
        if len > 0 {
            out.ranges.push(Range {
                start,
                len,
                style: Style::Bold,
            });
        }
        return;
    }
    if let Some((indent, rest)) = bullet(line) {
        out.push_str(indent);
        out.push_str("• ");
        let chars: Vec<char> = rest.chars().collect();
        inline(&chars, out, 0, &mut budget);
        return;
    }
    let chars: Vec<char> = line.chars().collect();
    inline(&chars, out, 0, &mut budget);
}

// ── inline ───────────────────────────────────────────────────────

/// Length of a bare URL (`http://`, `https://` or `www.`) starting at `i`, up to whitespace or an
/// angle bracket. It is copied as written: Signal links it as typed, so a marker or an escape
/// inside it must not change where it points (`#object.__init__` is not `#object.init`).
fn bare_url_len(s: &[char], i: usize, budget: &mut usize) -> Option<usize> {
    if !matches!(s[i], 'h' | 'H' | 'w' | 'W') || (i > 0 && s[i - 1].is_alphanumeric()) {
        return None;
    }
    let starts = |prefix: &str| {
        prefix
            .chars()
            .enumerate()
            .all(|(k, p)| s.get(i + k).is_some_and(|c| c.eq_ignore_ascii_case(&p)))
    };
    if !(starts("http://") || starts("https://") || starts("www.")) {
        return None;
    }
    let mut end = i;
    while end < s.len() && !s[end].is_whitespace() && s[end] != '<' && s[end] != '>' && tick(budget)
    {
        end += 1;
    }
    Some(end - i)
}

fn inline(s: &[char], out: &mut Out, depth: usize, budget: &mut usize) {
    let mut i = 0;
    while i < s.len() {
        if let Some(n) = bare_url_len(s, i, budget).filter(|&n| n > 0) {
            for &u in &s[i..i + n] {
                out.push_char(u);
            }
            i += n;
            continue;
        }
        let c = s[i];
        match c {
            _ if depth > MAX_DEPTH => {
                out.push_char(c);
                i += 1;
            }
            '\\' if s.get(i + 1).is_some_and(|n| n.is_ascii_punctuation()) => {
                out.push_char(s[i + 1]);
                i += 2;
            }
            '`' => {
                let n = run_len(s, i, '`');
                match code_span(s, i, n, out, budget) {
                    Some(next) => i = next,
                    None => {
                        for _ in 0..n {
                            out.push_char('`');
                        }
                        i += n;
                    }
                }
            }
            '!' if s.get(i + 1) == Some(&'[') => match link(s, i + 1, out, depth, budget) {
                Some(next) => i = next,
                None => {
                    out.push_char('!');
                    i += 1;
                }
            },
            '[' => match link(s, i, out, depth, budget) {
                Some(next) => i = next,
                None => {
                    out.push_char('[');
                    i += 1;
                }
            },
            '*' | '_' | '~' => {
                let run = run_len(s, i, c);
                match emphasis_at(s, i, depth, budget) {
                    Some(em) => {
                        let inner = &s[i + run..em.closer];
                        out.span(em.styles, |o| inline(inner, o, depth + 1, budget));
                        i = em.closer + run;
                    }
                    None => {
                        for _ in 0..run {
                            out.push_char(c);
                        }
                        i += run;
                    }
                }
            }
            _ => {
                out.push_char(c);
                i += 1;
            }
        }
    }
}

/// Index of the backtick run of exactly `n` that closes a span whose content starts at `from`.
fn find_code_close(s: &[char], from: usize, n: usize, budget: &mut usize) -> Option<usize> {
    let mut j = from;
    while j < s.len() {
        if !tick(budget) {
            return None;
        }
        if s[j] == '`' {
            let m = run_len(s, j, '`');
            if m == n {
                return Some(j);
            }
            j += m;
        } else {
            j += 1;
        }
    }
    None
}

/// A code span opened by the run of `n` backticks at `i`: written monospace, markers dropped.
/// Returns the index after the closing run.
fn code_span(s: &[char], i: usize, n: usize, out: &mut Out, budget: &mut usize) -> Option<usize> {
    let close = find_code_close(s, i + n, n, budget)?;
    let mut inner = &s[i + n..close];
    if inner.len() >= 2
        && inner[0] == ' '
        && inner[inner.len() - 1] == ' '
        && inner.iter().any(|&c| c != ' ')
    {
        inner = &inner[1..inner.len() - 1];
    }
    if inner.is_empty() {
        return None;
    }
    out.span(&[Style::Monospace], |o| {
        for &c in inner {
            o.push_char(c);
        }
    });
    Some(close + n)
}

/// Index of the `]` that matches the `[` at `i`.
fn find_bracket_close(s: &[char], i: usize, budget: &mut usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = i;
    while j < s.len() {
        if !tick(budget) {
            return None;
        }
        match s[j] {
            '\\' => j += 1,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

/// Index of the `)` that matches the `(` at `i`.
fn find_paren_close(s: &[char], i: usize, budget: &mut usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = i;
    while j < s.len() {
        if !tick(budget) {
            return None;
        }
        match s[j] {
            '\\' => j += 1,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j);
                }
            }
            _ => {}
        }
        j += 1;
    }
    None
}

/// `[text](url)` at `i` (the `[`): written `text (url)`, or just `url` when the text is the url.
/// Returns the index after the `)`.
fn link(s: &[char], i: usize, out: &mut Out, depth: usize, budget: &mut usize) -> Option<usize> {
    let close = find_bracket_close(s, i, budget)?;
    if s.get(close + 1) != Some(&'(') {
        return None;
    }
    let paren = find_paren_close(s, close + 1, budget)?;
    let dest: String = s[close + 2..paren].iter().collect();
    let url = dest
        .split_whitespace()
        .next()?
        .trim_matches(['<', '>'])
        .to_string();
    if url.is_empty() {
        return None;
    }
    let mut label = Out::new();
    inline(&s[i + 1..close], &mut label, depth + 1, budget);
    if label.text.is_empty() || label.text == url {
        out.push_str(&url);
    } else {
        out.append(label);
        out.push_str(" (");
        out.push_str(&url);
        out.push_char(')');
    }
    Some(paren + 1)
}

struct Emphasis {
    styles: &'static [Style],
    /// Index of the closing run (its first `run` characters close the span).
    closer: usize,
}

/// The emphasis span opened at `i`, if the run there opens one that closes.
fn emphasis_at(s: &[char], i: usize, depth: usize, budget: &mut usize) -> Option<Emphasis> {
    if depth > MAX_DEPTH {
        return None;
    }
    let ch = s[i];
    let run = run_len(s, i, ch);
    let styles: &'static [Style] = match (ch, run) {
        ('*' | '_', 1) => &[Style::Italic],
        ('*' | '_', 2) => &[Style::Bold],
        ('*' | '_', 3) => &[Style::Bold, Style::Italic],
        ('~', 2) => &[Style::Strikethrough],
        _ => return None,
    };
    let after = i + run;
    if after >= s.len() || s[after].is_whitespace() {
        return None;
    }
    // snake_case_name and a*b*c stay literal
    let word_bound = ch == '_' || (ch == '*' && run == 1);
    if word_bound && i > 0 && s[i - 1].is_alphanumeric() {
        return None;
    }
    let closer = find_closer(s, after, ch, run, depth, budget)?;
    Some(Emphasis { styles, closer })
}

/// Index of the run that closes an opener of `run` `ch`s whose content starts at `from`.
/// Code spans and complete nested spans are skipped.
fn find_closer(
    s: &[char],
    from: usize,
    ch: char,
    run: usize,
    depth: usize,
    budget: &mut usize,
) -> Option<usize> {
    let mut j = from;
    while j < s.len() {
        if !tick(budget) {
            return None;
        }
        let c = s[j];
        if c == '\\' {
            j += 2;
            continue;
        }
        // A bare URL is copied as written, so a marker inside it closes nothing. A run of `ch` that
        // ends the address, before any trailing punctuation, is not part of it: it is the closer
        // (`**https://x.org/a**.`).
        if let Some(n) = bare_url_len(s, j, budget).filter(|&n| n > 0) {
            let token_end = j + n;
            let mut end = token_end;
            while end > j
                && matches!(
                    s[end - 1],
                    '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\'' | '"'
                )
            {
                end -= 1;
            }
            let mut run_start = end;
            while run_start > j && s[run_start - 1] == ch {
                run_start -= 1;
            }
            j = if run_start < end {
                run_start
            } else {
                token_end
            };
            continue;
        }
        if c == '`' {
            let n = run_len(s, j, '`');
            j = match find_code_close(s, j + n, n, budget) {
                Some(end) => end + n,
                None => j + n,
            };
            continue;
        }
        if c == ch {
            let r = run_len(s, j, ch);
            let closes = j > from
                && r >= run
                && !s[j - 1].is_whitespace()
                && (ch != '_' || s.get(j + run).is_none_or(|n| !n.is_alphanumeric()));
            if closes {
                return Some(j);
            }
            // a complete nested span: its closer takes exactly as many characters as its opener
            if let Some(nested) = emphasis_at(s, j, depth + 1, budget) {
                j = nested.closer + r;
                continue;
            }
            j += r;
            continue;
        }
        j += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice16(text: &str, start: usize, len: usize) -> String {
        let units: Vec<u16> = text.encode_utf16().collect();
        String::from_utf16(&units[start..start + len])
            .expect("a range must not split a surrogate pair")
    }

    /// `(STYLE, the text it covers)` for every range, so offsets are checked against the text.
    fn covered(styled: &Styled) -> Vec<(String, String)> {
        styled
            .styles
            .iter()
            .map(|s| {
                let mut p = s.splitn(3, ':');
                let start: usize = p.next().unwrap().parse().unwrap();
                let len: usize = p.next().unwrap().parse().unwrap();
                (
                    p.next().unwrap().to_string(),
                    slice16(&styled.text, start, len),
                )
            })
            .collect()
    }

    fn pair(style: &str, text: &str) -> (String, String) {
        (style.to_string(), text.to_string())
    }

    fn plain(input: &str) {
        let got = markdown_to_signal(input);
        assert_eq!(got.text, input, "text changed");
        assert!(got.styles.is_empty(), "{input:?} got {:?}", got.styles);
    }

    #[test]
    fn a_reply_with_a_bulleted_list() {
        let input = "The only solid detail I found is that Example Plaza is in Springfield, has 220+ stores, and is open 10:00 AM to 8:00 PM.\n\
\n\
To go further, I need one of these:\n\
- **Resend the photo.** If it still doesn't come through, tell me the store name from the sign.\n\
- **The store name.** I'll look up its hours, phone number and what it offers.\n\
- **What you want from the store.** For example, that could be printing documents, copies, or a photo or banner.";
        let want = "The only solid detail I found is that Example Plaza is in Springfield, has 220+ stores, and is open 10:00 AM to 8:00 PM.\n\
\n\
To go further, I need one of these:\n\
• Resend the photo. If it still doesn't come through, tell me the store name from the sign.\n\
• The store name. I'll look up its hours, phone number and what it offers.\n\
• What you want from the store. For example, that could be printing documents, copies, or a photo or banner.";
        let got = markdown_to_signal(input);
        assert_eq!(got.text, want);
        assert_eq!(
            covered(&got),
            vec![
                pair("BOLD", "Resend the photo."),
                pair("BOLD", "The store name."),
                pair("BOLD", "What you want from the store."),
            ]
        );
        assert!(styles_fit(&got));
        assert!(!got.text.contains("**"));
    }

    #[test]
    fn offsets_are_utf16_units() {
        // an accent is one unit, an emoji two: "Hola " 5 + emoji 2 + " " 1 + "Zürichsee" 9 + " " 1
        let got = markdown_to_signal("Hola 😀 Zürichsee **x**");
        assert_eq!(got.text, "Hola 😀 Zürichsee x");
        assert_eq!(got.styles, vec!["18:1:BOLD"]);
        assert_eq!(got.text.chars().count(), 18);
        // a span after an emoji also covers an emoji
        let got = markdown_to_signal("**😀 ok** 😀");
        assert_eq!(got.styles, vec!["0:5:BOLD"]);
        assert_eq!(covered(&got), vec![pair("BOLD", "😀 ok")]);
    }

    #[test]
    fn nesting() {
        let got = markdown_to_signal("**bold *it***");
        assert_eq!(got.text, "bold it");
        assert_eq!(got.styles, vec!["0:7:BOLD", "5:2:ITALIC"]);
        let got = markdown_to_signal("***x***");
        assert_eq!(got.text, "x");
        assert_eq!(got.styles, vec!["0:1:BOLD", "0:1:ITALIC"]);
        let got = markdown_to_signal("*a **b** c*");
        assert_eq!(got.text, "a b c");
        assert_eq!(got.styles, vec!["0:5:ITALIC", "2:1:BOLD"]);
    }

    #[test]
    fn markers_that_do_not_pair_stay_literal() {
        for input in [
            "2 * 3 * 4",
            "snake_case_name and more_snake_here",
            "a*b*c",
            "a lone **",
            "** x **",
            "~ single ~ tilde",
            "**unclosed bold",
            "_unclosed",
            "trailing *",
            "x ~~ y",
            "a_b_c d",
            "****",
        ] {
            plain(input);
        }
        // a literal run next to a real span: only the span is styled
        let got = markdown_to_signal("**x *y*");
        assert_eq!(got.text, "**x y");
        assert_eq!(covered(&got), vec![pair("ITALIC", "y")]);
    }

    #[test]
    fn underscores_and_strikethrough() {
        let got = markdown_to_signal("_it_ and __bold__ and ~~gone~~ stays foo_bar_baz");
        assert_eq!(got.text, "it and bold and gone stays foo_bar_baz");
        assert_eq!(
            covered(&got),
            vec![
                pair("ITALIC", "it"),
                pair("BOLD", "bold"),
                pair("STRIKETHROUGH", "gone")
            ]
        );
    }

    #[test]
    fn code_spans() {
        let got = markdown_to_signal("run `a **b** c` now");
        assert_eq!(got.text, "run a **b** c now");
        assert_eq!(got.styles, vec!["4:9:MONOSPACE"]);
        let got = markdown_to_signal("``a ` b`` and ` x `");
        assert_eq!(got.text, "a ` b and x");
        assert_eq!(
            covered(&got),
            vec![pair("MONOSPACE", "a ` b"), pair("MONOSPACE", "x")]
        );
        // unmatched backticks stay
        plain("a ` b");
        plain("two `` open");
    }

    #[test]
    fn fenced_blocks() {
        let got = markdown_to_signal("before\n```rust\nlet x = **y**;\n\nz\n```\nafter **b**");
        assert_eq!(got.text, "before\nlet x = **y**;\n\nz\nafter b");
        assert_eq!(
            covered(&got),
            vec![pair("MONOSPACE", "let x = **y**;\n\nz"), pair("BOLD", "b")]
        );
        // unclosed: closes at the end
        let got = markdown_to_signal("```\nabc\ndef");
        assert_eq!(got.text, "abc\ndef");
        assert_eq!(covered(&got), vec![pair("MONOSPACE", "abc\ndef")]);
        // tildes, and an empty block makes no range
        let got = markdown_to_signal("~~~\nq\n~~~");
        assert_eq!(got.text, "q");
        assert_eq!(got.styles, vec!["0:1:MONOSPACE"]);
        let got = markdown_to_signal("a\n```\n```\nb");
        assert_eq!(got.text, "a\nb");
        assert!(got.styles.is_empty());
        // ```code``` on one line is an inline span
        let got = markdown_to_signal("x ```y``` z");
        assert_eq!(got.text, "x y z");
        assert_eq!(covered(&got), vec![pair("MONOSPACE", "y")]);
    }

    #[test]
    fn headings() {
        let got = markdown_to_signal("# Title **x**\nbody");
        assert_eq!(got.text, "Title x\nbody");
        assert_eq!(
            covered(&got),
            vec![pair("BOLD", "Title x"), pair("BOLD", "x")]
        );
        let got = markdown_to_signal("### Done ###");
        assert_eq!(got.text, "Done");
        assert_eq!(got.styles, vec!["0:4:BOLD"]);
        plain("#hashtag");
        plain("####### seven");
        plain("not # a heading");
    }

    #[test]
    fn bullets_and_rules() {
        let got = markdown_to_signal("- one\n  * two\n+ three\n-4 degrees\n*italic* word");
        assert_eq!(got.text, "• one\n  • two\n• three\n-4 degrees\nitalic word");
        assert_eq!(covered(&got), vec![pair("ITALIC", "italic")]);
        plain("---\n***\n___\n- - -");
    }

    #[test]
    fn links_and_escapes() {
        let got = markdown_to_signal(
            "[docs](https://x.y/a) and [https://x.y](https://x.y) ![alt](u.png)",
        );
        assert_eq!(got.text, "docs (https://x.y/a) and https://x.y alt (u.png)");
        assert!(got.styles.is_empty());
        let got = markdown_to_signal("[**b**](u \"title\")");
        assert_eq!(got.text, "b (u)");
        assert_eq!(got.styles, vec!["0:1:BOLD"]);
        plain("[not a link] (x)");
        plain("a [b](");
        plain("[unclosed");
        let got = markdown_to_signal("\\*not italic\\* and a\\b");
        assert_eq!(got.text, "*not italic* and a\\b");
        assert!(got.styles.is_empty());
    }

    #[test]
    fn bare_urls_are_copied_as_written() {
        plain("see https://docs.example.org/3/reference/datamodel.html#object.__init__ now");
        plain("www.example.org/a_b_c and HTTP://EXAMPLE.ORG/~x~~y~~");
        let got = markdown_to_signal("**bold** then https://example.org/a*b*c");
        assert_eq!(got.text, "bold then https://example.org/a*b*c");
        assert_eq!(covered(&got), vec![pair("BOLD", "bold")]);
        let got = markdown_to_signal("**https://example.org/a_b_**");
        assert_eq!(got.text, "https://example.org/a_b_");
        assert_eq!(
            covered(&got),
            vec![pair("BOLD", "https://example.org/a_b_")]
        );
        // only a URL at a word start counts: "xhttps://" is prose
        let got = markdown_to_signal("xhttps://a *b*");
        assert_eq!(got.text, "xhttps://a b");
    }

    #[test]
    fn a_closer_never_lands_inside_a_bare_url() {
        // the marker run that ends the URL token is the closer; the markers inside it are the address
        let got = markdown_to_signal("*see https://x.org/a*b*");
        assert_eq!(got.text, "see https://x.org/a*b");
        assert_eq!(covered(&got), vec![pair("ITALIC", "see https://x.org/a*b")]);
        let got = markdown_to_signal("_see https://x.org/a_b_");
        assert_eq!(got.text, "see https://x.org/a_b");
        assert_eq!(covered(&got), vec![pair("ITALIC", "see https://x.org/a_b")]);
        let got = markdown_to_signal("~~gone https://x.org/a~~b~~");
        assert_eq!(got.text, "gone https://x.org/a~~b");
        assert_eq!(
            covered(&got),
            vec![pair("STRIKETHROUGH", "gone https://x.org/a~~b")]
        );
        // trailing punctuation does not hide the closer
        let got = markdown_to_signal("**see https://x.org/a**.");
        assert_eq!(got.text, "see https://x.org/a.");
        assert_eq!(covered(&got), vec![pair("BOLD", "see https://x.org/a")]);
        // nothing after the URL ends the span: the markers stay as written, the address intact
        plain("**see https://x.org/a**b");
    }

    #[test]
    fn too_many_ranges_do_not_fit() {
        let many = "**a** ".repeat(MAX_STYLE_RANGES + 1);
        let got = markdown_to_signal(&many);
        assert_eq!(got.styles.len(), MAX_STYLE_RANGES + 1);
        assert!(!styles_fit(&got));
        let ok = markdown_to_signal(&"**a** ".repeat(MAX_STYLE_RANGES));
        assert!(styles_fit(&ok));
    }

    #[test]
    fn plain_text_is_identical() {
        for input in [
            "",
            "plain text",
            "line1\nline2\n\nline4\n",
            "trailing newline\n",
            "<u>x</u> ||spoiler|| 1 < 2 > 0",
            "a | table | row\n--- | --- | ---",
        ] {
            plain(input);
        }
    }

    #[test]
    fn never_underline_or_spoiler() {
        let got = markdown_to_signal("<u>x</u> ||s|| **b** _i_ ~~s~~ `m`");
        for s in &got.styles {
            assert!(!s.contains("UNDERLINE") && !s.contains("SPOILER"), "{s}");
        }
    }

    #[test]
    fn styles_fit_rejects_bad_ranges() {
        let mut s = markdown_to_signal("ab **cd**");
        assert!(styles_fit(&s));
        for bad in [
            "0:0:BOLD",
            "5:9:BOLD",
            "x:1:BOLD",
            "0:1:UNDERLINE",
            "0:1",
            "0:1:BOLD:x",
            "18446744073709551615:2:BOLD",
        ] {
            s.styles = vec![bad.to_string()];
            assert!(!styles_fit(&s), "{bad}");
        }
    }

    /// A tiny deterministic generator: no dependency, same corpus every run.
    fn corpus(count: usize) -> Vec<String> {
        let alphabet: Vec<&str> = vec![
            "*", "**", "***", "_", "__", "~", "~~", "`", "``", "```", "[", "]", "(", ")", "a", "b",
            " ", "#", "-", "\n", "\\", "😀", "é", "!", "http://x", "1.", ">", "|",
        ];
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        (0..count)
            .map(|_| {
                let len = (next() % 40) as usize;
                (0..len)
                    .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn styles_always_fit_and_nothing_grows() {
        let mut tricky: Vec<String> = vec![
            "**😀**".into(),
            "~~😀 é~~ `😀`".into(),
            "```\n😀\n```".into(),
            "- 😀 **é**".into(),
            "# 😀".into(),
        ];
        tricky.extend(corpus(3000));
        for input in &tricky {
            let got = markdown_to_signal(input);
            assert!(styles_fit(&got), "{input:?} -> {got:?}");
            let _ = covered(&got); // panics when a range splits a surrogate pair or overruns
            assert!(
                got.text.chars().count() <= input.chars().count(),
                "{input:?} grew to {:?}",
                got.text
            );
        }
    }

    #[test]
    fn pathological_lines_stay_fast_and_valid() {
        for input in [
            "*a ".repeat(20_000),
            "[a](".repeat(10_000),
            "`a ".repeat(20_000),
            format!("{}x{}", "*a ".repeat(5_000), "*".repeat(5_000)),
            "**a *b ".repeat(10_000),
        ] {
            let got = markdown_to_signal(&input);
            // Some of these produce more ranges than a message may carry; the ranges that are
            // produced must be well formed all the same.
            assert!(ranges_well_formed(&got));
        }
    }
}

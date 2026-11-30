//! Render Markdown for SimpleX's small native text formatting language.
//!
//! The JavaScript bridge remains authoritative for this derived view. This
//! module mirrors its token handling, including the bounded-message fallback.

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag};
use std::ops::Range;

const MESSAGE_CHARS: usize = 12_000;
const MAX_JSON_MESSAGE_BYTES: usize = 14_500;
const CHUNK_JSON_BYTES: usize = 13_500;
const MESSAGE_JSON_PREFIX: &str = "{\"msgContent\":{\"type\":\"text\",\"text\":";
const MESSAGE_JSON_SUFFIX: &str = "}}";

enum MarkdownNode<'a> {
    Element {
        tag: Tag<'a>,
        range: Range<usize>,
        children: Vec<MarkdownNode<'a>>,
    },
    Leaf {
        event: Event<'a>,
        range: Range<usize>,
    },
}

impl MarkdownNode<'_> {
    fn range(&self) -> &Range<usize> {
        match self {
            Self::Element { range, .. } | Self::Leaf { range, .. } => range,
        }
    }
}

struct OpenElement<'a> {
    tag: Tag<'a>,
    range: Range<usize>,
    children: Vec<MarkdownNode<'a>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Piece {
    text: String,
    mark: Option<char>,
    literal: bool,
}

impl Piece {
    fn new(text: impl Into<String>, mark: Option<char>, literal: bool) -> Self {
        Self {
            text: text.into(),
            mark,
            literal,
        }
    }
}

struct MessageBuilder {
    messages: Vec<String>,
    current: String,
    size: usize,
    max_chars: usize,
}

impl MessageBuilder {
    fn new(max_chars: usize) -> Self {
        Self {
            messages: Vec::new(),
            current: String::new(),
            size: 0,
            max_chars,
        }
    }

    fn flush(&mut self) {
        if !self.current.is_empty() {
            self.messages.push(std::mem::take(&mut self.current));
            self.size = 0;
        }
    }

    fn append(&mut self, text: &str) {
        self.current.push_str(text);
        self.size += text.chars().count();
    }

    fn append_char(&mut self, ch: char) {
        self.current.push(ch);
        self.size += 1;
    }

    fn finish(mut self) -> Vec<String> {
        self.flush();
        self.messages
    }
}

/// Render Markdown into the bounded text payloads accepted by the SimpleX CLI.
pub(super) fn simplex_text_messages(markdown: &str) -> Vec<String> {
    let messages = render(markdown, MESSAGE_CHARS);
    if messages.iter().all(|message| {
        MESSAGE_JSON_PREFIX.len() + json_string_len(message) + MESSAGE_JSON_SUFFIX.len()
            <= MAX_JSON_MESSAGE_BYTES
    }) {
        return messages;
    }

    let mut cost = 1;
    for message in &messages {
        for ch in message.chars() {
            cost = cost.max(json_string_len(&ch.to_string()) - 2);
        }
    }
    render(markdown, MESSAGE_CHARS.min(CHUNK_JSON_BYTES / cost))
}

fn parse_nodes(source: &str) -> Vec<MarkdownNode<'_>> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut roots = Vec::new();
    let mut stack: Vec<OpenElement<'_>> = Vec::new();

    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(tag) => stack.push(OpenElement {
                tag,
                range,
                children: Vec::new(),
            }),
            Event::End(_) => {
                let Some(element) = stack.pop() else {
                    continue;
                };
                let node = MarkdownNode::Element {
                    tag: element.tag,
                    range: element.range,
                    children: element.children,
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    roots.push(node);
                }
            }
            event => {
                let node = MarkdownNode::Leaf { event, range };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    roots.push(node);
                }
            }
        }
    }

    roots
}

fn render(markdown: &str, max_chars: usize) -> Vec<String> {
    let nodes = parse_nodes(markdown);
    let pieces = merge_pieces(render_document(markdown, &nodes));
    render_pieces(&pieces, max_chars)
}

fn render_document<'a>(source: &'a str, nodes: &[MarkdownNode<'a>]) -> Vec<Piece> {
    if nodes.is_empty() {
        return (!source.is_empty())
            .then(|| Piece::new(source, None, false))
            .into_iter()
            .collect();
    }

    let mut result = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        result.extend(render_node(source, node, None, false));
        let gap_start = node.range().end;
        let gap_end = nodes
            .get(index + 1)
            .map_or(source.len(), |next| effective_source_start(source, next));
        if let Some(gap) = source.get(gap_start..gap_end)
            && !gap.is_empty()
        {
            result.push(Piece::new(gap, None, false));
        }
    }
    result
}

fn effective_source_start(source: &str, node: &MarkdownNode<'_>) -> usize {
    if let MarkdownNode::Element {
        tag: Tag::CodeBlock(CodeBlockKind::Indented),
        range,
        ..
    } = node
    {
        line_start(source, range.start)
    } else {
        node.range().start
    }
}

fn render_children(
    source: &str,
    children: &[MarkdownNode<'_>],
    inherited: Option<char>,
    heading: bool,
) -> Vec<Piece> {
    let mut result = Vec::new();
    let mut index = 0;
    while index < children.len() {
        let MarkdownNode::Leaf {
            event: Event::Text(first),
            range: first_range,
        } = &children[index]
        else {
            result.extend(render_node(source, &children[index], inherited, heading));
            index += 1;
            continue;
        };

        let mut parsed = first.to_string();
        let mut range = first_range.clone();
        index += 1;
        while let Some(MarkdownNode::Leaf {
            event: Event::Text(text),
            range: next_range,
        }) = children.get(index)
        {
            parsed.push_str(text);
            range.end = next_range.end;
            index += 1;
        }
        result.extend(text_pieces(source_text(source, &range, &parsed), inherited));
    }
    result
}

fn render_node(
    source: &str,
    node: &MarkdownNode<'_>,
    inherited: Option<char>,
    heading: bool,
) -> Vec<Piece> {
    match node {
        MarkdownNode::Leaf { event, range } => {
            render_leaf(source, event, range, inherited, heading)
        }
        MarkdownNode::Element {
            tag,
            range,
            children,
        } => match tag {
            Tag::Paragraph => {
                let mut pieces = render_children(source, children, inherited, heading);
                append_trailing_newlines(source, range, &mut pieces);
                pieces
            }
            Tag::Heading { .. } => {
                let mut pieces = render_children(source, children, Some('*'), true);
                append_trailing_newlines(source, range, &mut pieces);
                pieces
            }
            Tag::Strong => render_children(source, children, Some('*'), heading),
            Tag::Emphasis => render_children(source, children, inherited.or(Some('_')), heading),
            Tag::Strikethrough => {
                render_children(source, children, inherited.or(Some('~')), heading)
            }
            Tag::Superscript | Tag::Subscript => {
                render_children(source, children, inherited, heading)
            }
            Tag::CodeBlock(kind) => vec![Piece::new(
                code_block_source(source, range, kind),
                None,
                true,
            )],
            Tag::HtmlBlock => vec![Piece::new(source_slice(source, range), None, true)],
            Tag::BlockQuote(_) => render_block_quote(source, range, children, inherited, heading),
            Tag::List(start) => render_list(source, children, *start, inherited, heading),
            Tag::Table(_) => render_table(source, children, inherited, heading),
            Tag::TableHead => render_table_row(source, children, Some('*'), heading),
            Tag::TableRow => render_table_row(source, children, inherited, heading),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                let label = render_children(source, children, inherited, heading);
                let label_text = label
                    .iter()
                    .map(|piece| piece.text.as_str())
                    .collect::<String>();
                let mut result = label;
                if label_text != dest_url.as_ref() {
                    result.push(Piece::new(format!(" ({dest_url})"), None, false));
                }
                result
            }
            Tag::Item
            | Tag::TableCell
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition => {
                render_children(source, children, inherited, heading)
            }
            Tag::FootnoteDefinition(_) | Tag::MetadataBlock(_) => {
                render_children(source, children, inherited, heading)
            }
        },
    }
}

fn render_leaf(
    source: &str,
    event: &Event<'_>,
    range: &Range<usize>,
    inherited: Option<char>,
    heading: bool,
) -> Vec<Piece> {
    match event {
        Event::Text(text) => text_pieces(source_text(source, range, text), inherited),
        Event::Code(text) if heading => vec![Piece::new(text.as_ref(), inherited, false)],
        Event::Code(_)
        | Event::Html(_)
        | Event::InlineHtml(_)
        | Event::InlineMath(_)
        | Event::DisplayMath(_) => {
            vec![Piece::new(source_slice(source, range), None, true)]
        }
        Event::SoftBreak | Event::HardBreak => vec![Piece::new("\n", None, false)],
        Event::Rule => {
            let trailing = trailing_newlines(source, range);
            vec![Piece::new(format!("────────{trailing}"), None, false)]
        }
        Event::TaskListMarker(_) => Vec::new(),
        Event::FootnoteReference(label) => {
            vec![Piece::new(format!("[^{label}]"), inherited, false)]
        }
        Event::Start(_) | Event::End(_) => Vec::new(),
    }
}

fn source_text(source: &str, range: &Range<usize>, parsed: &str) -> String {
    let mut text = source_slice(source, range).to_owned();
    if range.start > 0
        && source.as_bytes().get(range.start - 1) == Some(&b'\\')
        && parsed
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_punctuation())
    {
        text.insert(0, '\\');
    }
    text
}

fn text_pieces(text: String, inherited: Option<char>) -> Vec<Piece> {
    let mut result = Vec::new();
    let mut cursor = 0;

    while let Some(start) = next_math_start(&text, cursor) {
        if start > cursor {
            result.push(Piece::new(&text[cursor..start], inherited, false));
        }
        if let Some(math) = parse_simple_math(&text, start) {
            let mark = if math.literal { None } else { inherited };
            result.push(Piece::new(math.text, mark, math.literal));
            cursor = math.end;
        } else {
            let ch = text[start..].chars().next().unwrap_or('$');
            result.push(Piece::new(
                text[start..start + ch.len_utf8()].to_owned(),
                inherited,
                false,
            ));
            cursor = start + ch.len_utf8();
        }
    }

    if cursor < text.len() {
        result.push(Piece::new(&text[cursor..], inherited, false));
    }
    result
}

struct SimpleMath {
    text: String,
    literal: bool,
    end: usize,
}

fn next_math_start(source: &str, from: usize) -> Option<usize> {
    source
        .get(from..)?
        .bytes()
        .enumerate()
        .find_map(|(offset, byte)| {
            let index = from + offset;
            let candidate = byte == b'$'
                || source
                    .get(index..)
                    .is_some_and(|tail| tail.starts_with("\\(") || tail.starts_with("\\["));
            (candidate && !backslash_escaped(source, index)).then_some(index)
        })
}

fn backslash_escaped(source: &str, index: usize) -> bool {
    source.as_bytes()[..index]
        .iter()
        .rev()
        .take_while(|byte| **byte == b'\\')
        .count()
        % 2
        == 1
}

fn parse_simple_math(source: &str, start: usize) -> Option<SimpleMath> {
    let tail = source.get(start..)?;
    let (body, end) = if let Some(after) = tail.strip_prefix("$$") {
        let close = after.find("$$")?;
        (&after[..close], start + 2 + close + 2)
    } else if let Some(after) = tail.strip_prefix('$') {
        let close = after.find('$')?;
        (&after[..close], start + 1 + close + 1)
    } else if let Some(after) = tail.strip_prefix("\\(") {
        let close = after.find("\\)")?;
        (&after[..close], start + 2 + close + 2)
    } else if let Some(after) = tail.strip_prefix("\\[") {
        let close = after.find("\\]")?;
        (&after[..close], start + 2 + close + 2)
    } else {
        return None;
    };
    if body.is_empty() || body.contains('\n') || body.contains('$') || !has_latex_command(body) {
        return None;
    }

    let mut minified = String::with_capacity(body.len());
    let bytes = body.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            let name_start = index + 1;
            let mut name_end = name_start;
            while name_end < bytes.len() && bytes[name_end].is_ascii_alphabetic() {
                name_end += 1;
            }
            if name_end > name_start {
                let name = &body[name_start..name_end];
                minified.push_str(arrow(name).unwrap_or_else(|| &body[index..name_end]));
                index = name_end;
                continue;
            }
        }
        let ch = body[index..].chars().next()?;
        minified.push(ch);
        index += ch.len_utf8();
    }

    let literal = minified
        .chars()
        .any(|ch| matches!(ch, '\\' | '$' | '{' | '}' | '^' | '_'));
    Some(SimpleMath {
        text: if literal {
            source[start..end].to_owned()
        } else {
            minified.trim().to_owned()
        },
        literal,
        end,
    })
}

fn has_latex_command(body: &str) -> bool {
    body.as_bytes()
        .windows(2)
        .any(|pair| pair[0] == b'\\' && pair[1].is_ascii_alphabetic())
}

fn arrow(name: &str) -> Option<&'static str> {
    Some(match name {
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" => "⇔",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "mapsto" => "↦",
        _ => return None,
    })
}

fn render_block_quote(
    source: &str,
    range: &Range<usize>,
    children: &[MarkdownNode<'_>],
    inherited: Option<char>,
    heading: bool,
) -> Vec<Piece> {
    let inner = render_children(source, children, inherited, heading);
    let mut result = vec![Piece::new("> ", None, false)];
    for mut piece in inner.iter().cloned() {
        piece.text = prefix_quote_lines(&piece.text);
        result.push(piece);
    }
    if source_slice(source, range).ends_with('\n')
        && !result
            .last()
            .is_some_and(|piece| piece.text.ends_with('\n'))
    {
        result.push(Piece::new("\n", None, false));
    }
    result
}

fn prefix_quote_lines(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        result.push(ch);
        if ch == '\n' && chars.peek().is_some_and(|next| *next != '\n') {
            result.push_str("> ");
        }
    }
    result
}

fn render_list(
    source: &str,
    children: &[MarkdownNode<'_>],
    start: Option<u64>,
    inherited: Option<char>,
    heading: bool,
) -> Vec<Piece> {
    let mut result = Vec::new();
    let mut item_index = 0_u64;
    for child in children {
        let MarkdownNode::Element {
            tag: Tag::Item,
            children,
            ..
        } = child
        else {
            result.extend(render_node(source, child, inherited, heading));
            continue;
        };
        let prefix = start.map_or_else(
            || "• ".to_owned(),
            |first| format!("{}. ", first + item_index),
        );
        result.push(Piece::new(prefix, None, false));
        item_index += 1;

        let mut emitted_task = false;
        for item_child in children {
            if !emitted_task
                && let MarkdownNode::Leaf {
                    event: Event::TaskListMarker(checked),
                    ..
                } = item_child
            {
                result.push(Piece::new(
                    if *checked { "[x] " } else { "[ ] " },
                    None,
                    false,
                ));
                emitted_task = true;
                continue;
            }
            result.extend(render_node(source, item_child, inherited, heading));
        }
        result.push(Piece::new("\n", None, false));
    }
    result
}

fn render_table(
    source: &str,
    children: &[MarkdownNode<'_>],
    inherited: Option<char>,
    heading: bool,
) -> Vec<Piece> {
    children
        .iter()
        .flat_map(|child| render_node(source, child, inherited, heading))
        .collect()
}

fn render_table_row(
    source: &str,
    children: &[MarkdownNode<'_>],
    inherited: Option<char>,
    heading: bool,
) -> Vec<Piece> {
    let mut result = Vec::new();
    for (index, child) in children.iter().enumerate() {
        if index > 0 {
            result.push(Piece::new(" | ", None, false));
        }
        result.extend(render_node(source, child, inherited, heading));
    }
    result.push(Piece::new("\n", None, false));
    result
}

fn append_trailing_newlines(source: &str, range: &Range<usize>, pieces: &mut Vec<Piece>) {
    let trailing = trailing_newlines(source, range);
    if !trailing.is_empty() {
        pieces.push(Piece::new(trailing, None, false));
    }
}

fn trailing_newlines<'a>(source: &'a str, range: &Range<usize>) -> &'a str {
    let text = source_slice(source, range);
    let start = text
        .as_bytes()
        .iter()
        .rposition(|byte| *byte != b'\n')
        .map_or(0, |index| index + 1);
    &text[start..]
}

fn code_block_source<'a>(
    source: &'a str,
    range: &Range<usize>,
    kind: &CodeBlockKind<'_>,
) -> &'a str {
    let start = match kind {
        CodeBlockKind::Indented => line_start(source, range.start),
        CodeBlockKind::Fenced(_) => range.start,
    };
    source.get(start..range.end).unwrap_or_default()
}

fn line_start(source: &str, index: usize) -> usize {
    source
        .get(..index)
        .and_then(|prefix| prefix.rfind('\n'))
        .map_or(0, |newline| newline + 1)
}

fn source_slice<'a>(source: &'a str, range: &Range<usize>) -> &'a str {
    source.get(range.clone()).unwrap_or_default()
}

fn merge_pieces(pieces: Vec<Piece>) -> Vec<Piece> {
    let mut merged: Vec<Piece> = Vec::new();
    for piece in pieces {
        if let Some(previous) = merged.last_mut()
            && previous.mark == piece.mark
            && previous.literal == piece.literal
        {
            previous.text.push_str(&piece.text);
        } else {
            merged.push(piece);
        }
    }
    merged
}

fn render_pieces(pieces: &[Piece], max_chars: usize) -> Vec<String> {
    let mut builder = MessageBuilder::new(max_chars);
    for (index, piece) in pieces.iter().enumerate() {
        let mut mark = piece.mark;
        let previous = if index == 0 {
            None
        } else {
            pieces[index - 1].text.chars().next_back()
        };
        let next = pieces
            .get(index + 1)
            .and_then(|part| part.text.chars().next());
        if mark.is_some_and(|mark| {
            previous.is_some_and(is_word_character)
                || next.is_some_and(is_word_character)
                || piece.text.contains(mark)
        }) {
            mark = None;
        }

        let Some(mark) = mark else {
            append_unmarked(&mut builder, piece);
            continue;
        };
        append_marked(&mut builder, piece, mark);
    }
    builder.finish()
}

fn is_word_character(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn append_unmarked(builder: &mut MessageBuilder, piece: &Piece) {
    let chars: Vec<char> = piece.text.chars().collect();
    if piece.literal
        && chars.len() <= builder.max_chars
        && builder.size + chars.len() > builder.max_chars
    {
        builder.flush();
    }
    for ch in chars {
        if builder.size == builder.max_chars {
            builder.flush();
        }
        builder.append_char(ch);
    }
}

fn append_marked(builder: &mut MessageBuilder, piece: &Piece, mark: char) {
    for line in piece.text.split_inclusive('\n') {
        if line.is_empty() {
            continue;
        }
        if line == "\n" || line.trim().is_empty() {
            for ch in line.chars() {
                if builder.size == builder.max_chars {
                    builder.flush();
                }
                builder.append_char(ch);
            }
            continue;
        }

        let (leading, content, trailing) = split_whitespace(line);
        for ch in leading.chars() {
            if builder.size == builder.max_chars {
                builder.flush();
            }
            builder.append_char(ch);
        }
        if !builder.current.is_empty()
            && !builder
                .current
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
        {
            if builder.size == builder.max_chars {
                builder.flush();
            }
            builder.append(" ");
        }

        let chars: Vec<char> = content.chars().collect();
        let mut offset = 0;
        while offset < chars.len() {
            if builder.max_chars.saturating_sub(builder.size) < 3 {
                builder.flush();
            }
            let take = builder
                .max_chars
                .saturating_sub(builder.size)
                .saturating_sub(2);
            let end = (offset + take).min(chars.len());
            let chunk = chars[offset..end].iter().collect::<String>();
            let (left, core, right) = split_whitespace(&chunk);
            builder.append(left);
            if !core.is_empty() {
                let rendered = format!("{mark}{core}{mark}");
                builder.append(&rendered);
            }
            builder.append(right);
            offset = end;
            if offset < chars.len() {
                builder.flush();
            }
        }

        for ch in trailing.chars() {
            if builder.size == builder.max_chars {
                builder.flush();
            }
            builder.append_char(ch);
        }
    }
}

fn split_whitespace(text: &str) -> (&str, &str, &str) {
    let content_start = text
        .char_indices()
        .find_map(|(index, ch)| (!ch.is_whitespace()).then_some(index))
        .unwrap_or(text.len());
    if content_start == text.len() {
        return ("", "", text);
    }
    let content_end = text
        .char_indices()
        .rev()
        .find_map(|(index, ch)| (!ch.is_whitespace()).then_some(index + ch.len_utf8()))
        .unwrap_or(content_start);
    (
        &text[..content_start],
        &text[content_start..content_end],
        &text[content_end..],
    )
}

fn json_string_len(value: &str) -> usize {
    value
        .chars()
        .fold(2, |length, ch| length + json_char_len(ch))
}

fn json_char_len(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\u{0008}' | '\u{000c}' | '\n' | '\r' | '\t' => 2,
        '\u{0000}'..='\u{001f}' => 6,
        _ => ch.len_utf8(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MESSAGE_CHARS, MESSAGE_JSON_PREFIX, MESSAGE_JSON_SUFFIX, json_string_len,
        simplex_text_messages,
    };

    fn text(source: &str) -> String {
        simplex_text_messages(source).concat()
    }

    #[test]
    fn standard_markdown_emphasis_becomes_simplex_emphasis() {
        assert_eq!(
            text("**Bold** and __strong__, *italic*, _emphasis_, ~~removed~~."),
            "*Bold* and *strong*, _italic_, _emphasis_, ~removed~."
        );
        assert_eq!(
            text("**bold with *italic* inside**"),
            "*bold with italic inside*"
        );
        assert_eq!(text("Status:**ready**"), "Status: *ready*");
        assert_eq!(text("word**middle**word"), "wordmiddleword");
    }

    #[test]
    fn literals_urls_and_raw_html_are_not_rewritten() {
        for source in [
            "Use `**literal**` and `a_b`.",
            "```js\nconst value = \"**literal**\";\n```\n",
            "    const value = \"**literal**\";\n",
            "https://example.test/a_b?x=1&y=2",
            "\\*literal\\* and snake_case_identifier",
            "<script>**literal**</script>\n",
        ] {
            assert_eq!(text(source), source);
        }
    }

    #[test]
    fn block_markdown_gets_readable_fallbacks() {
        assert_eq!(
            text("## Heading\n\n- **First**\n- Second"),
            "*Heading*\n\n• *First*\n• Second\n"
        );
        assert_eq!(text("1. **One**\n2. [ ] Task"), "1. *One*\n2. [ ] Task\n");
        assert_eq!(text("> **Quote**\n"), "> *Quote*\n");
        assert_eq!(
            text("| A | B |\n| - | - |\n| **x** | y |"),
            "*A* | *B*\n*x* | y\n"
        );
    }

    #[test]
    fn links_keep_visible_destinations() {
        assert_eq!(
            text(
                "[Documentation](https://example.test/a_b) and \
                 ![diagram](https://example.test/image.png)"
            ),
            "Documentation (https://example.test/a_b) and \
             diagram (https://example.test/image.png)"
        );
    }

    #[test]
    fn simple_math_arrows_are_rendered() {
        assert_eq!(
            text(r"**Plan $\rightarrow$ Dispatch $\to$ Review $\Rightarrow$ Refine**"),
            "*Plan → Dispatch → Review ⇒ Refine*"
        );
        assert_eq!(
            text(r"$a \leftrightarrow b$; $$\Leftarrow$$; \(\mapsto\); \[\downarrow\]"),
            "a ↔ b; ⇐; ↦; ↓"
        );
        assert_eq!(text(r"$\leftarrow$ $\Leftrightarrow$ $\uparrow$"), "← ⇔ ↑");
    }

    #[test]
    fn unsupported_or_literal_math_remains_source_text() {
        for source in [
            "`$\\rightarrow$`",
            "```tex\n$\\rightarrow$\n```\n",
            r"$\frac{a}{b} \rightarrow c$",
            r"\(\unknown\)",
            r"$x_1 \rightarrow y^2$",
            r"$\rightarrowtail$",
            r"\$\rightarrow\$",
            "$5 and $10",
            "https://example.test/$to$/file",
        ] {
            assert_eq!(text(source), source);
        }
        assert_eq!(
            text(r"[Docs](https://example.test/$\rightarrow$)"),
            r"Docs (https://example.test/$\rightarrow$)"
        );
    }

    #[test]
    fn headings_and_rules_remain_readable() {
        assert_eq!(
            text("### Updating `PROFILE.md` (now)\n\n---\n\nReady."),
            "*Updating PROFILE.md (now)*\n\n────────\n\nReady."
        );
        assert_eq!(
            text("### Update [`PROFILE.md`](https://example.test/profile)\n"),
            "*Update PROFILE.md* (https://example.test/profile)\n"
        );
        assert_eq!(text("***\n"), "────────\n");
        assert_eq!(text("    ---\n"), "    ---\n");
    }

    #[test]
    fn large_unicode_replies_close_markers_in_each_message() {
        let content = "Words 😀 and text ".repeat(2500);
        let content = content.trim();
        let messages = simplex_text_messages(&format!("**{content}**"));
        assert!(messages.len() > 1);
        for message in &messages {
            assert!(message.chars().count() <= MESSAGE_CHARS);
            let core = message.trim();
            assert!(core.starts_with('*'));
            assert!(core.ends_with('*'));
            assert!(
                MESSAGE_JSON_PREFIX.len() + json_string_len(message) + MESSAGE_JSON_SUFFIX.len()
                    <= 14_500
            );
        }
        assert_eq!(
            messages
                .iter()
                .map(|message| message.replace('*', ""))
                .collect::<String>(),
            content
        );
    }

    #[test]
    fn code_span_boundaries_are_preserved() {
        let source = format!("{} `**literal**`", "a".repeat(11_995));
        let messages = simplex_text_messages(&source);
        assert_eq!(messages[1], "`**literal**`");
        assert_eq!(messages.concat(), source);

        let code = format!("```\n{}\n```", "😀".repeat(24_000));
        assert_eq!(text(&code), code);
        assert!(
            simplex_text_messages(&code)
                .iter()
                .all(|message| message.chars().count() <= MESSAGE_CHARS)
        );
        assert!(simplex_text_messages("").is_empty());
    }
}

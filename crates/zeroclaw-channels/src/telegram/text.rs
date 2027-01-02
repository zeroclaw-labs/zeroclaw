use super::{
    TELEGRAM_CONTINUED_PREFIX, TELEGRAM_CONTINUES_SUFFIX, TELEGRAM_FENCE_CLOSE,
    TELEGRAM_FENCE_REOPEN, TELEGRAM_MAX_MESSAGE_LENGTH, TELEGRAM_RICH_MAX_MESSAGE_LENGTH,
    TELEGRAM_RICH_MAX_TABLE_COLUMNS, TelegramChannel,
};
use std::fmt::Write as _;

struct MarkdownTableSpan {
    start: usize,
    end: usize,
    columns: usize,
}

fn is_fence_delimiter(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

fn table_cells(line: &str) -> Option<Vec<&str>> {
    let trimmed = line.trim();
    if !trimmed.contains('|') {
        return None;
    }
    let mut body = trimmed;
    if let Some(rest) = body.strip_prefix('|') {
        body = rest;
    }
    if let Some(rest) = body.strip_suffix('|') {
        body = rest;
    }
    let cells: Vec<&str> = body.split('|').collect();
    if cells.is_empty() { None } else { Some(cells) }
}

fn is_separator_cell(cell: &str) -> bool {
    let trimmed = cell.trim();
    if trimmed.is_empty() {
        return false;
    }
    let core = trimmed.trim_matches(':');
    core.len() >= 3 && core.chars().all(|ch| ch == '-')
}

fn separator_column_count(line: &str) -> Option<usize> {
    let cells = table_cells(line)?;
    if cells.iter().all(|cell| is_separator_cell(cell)) {
        Some(cells.len())
    } else {
        None
    }
}

fn looks_like_table_row(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty() && trimmed.contains('|') && separator_column_count(trimmed).is_none()
}

fn markdown_lines(text: &str) -> Vec<(usize, usize, &str)> {
    let mut offset = 0usize;
    let mut lines = Vec::new();
    for line in text.split_inclusive('\n') {
        let start = offset;
        let end = offset + line.len();
        offset = end;
        lines.push((start, end, line.trim_end_matches(['\r', '\n'])));
    }
    lines
}

/// GitHub-flavored tables that are not inside a fence.
fn markdown_table_spans(text: &str) -> Vec<MarkdownTableSpan> {
    let lines = markdown_lines(text);
    let mut spans = Vec::new();
    let mut in_fence = false;
    let mut index = 0usize;
    while index < lines.len() {
        let (_, _, content) = lines[index];
        if is_fence_delimiter(content) {
            in_fence = !in_fence;
            index += 1;
            continue;
        }
        if !in_fence
            && index + 1 < lines.len()
            && looks_like_table_row(content)
            && let Some(columns) = separator_column_count(lines[index + 1].2)
        {
            let start = lines[index].0;
            let mut end = lines[index + 1].1;
            let mut next = index + 2;
            while next < lines.len() {
                let row = lines[next].2;
                if is_fence_delimiter(row) || !looks_like_table_row(row) {
                    break;
                }
                end = lines[next].1;
                next += 1;
            }
            spans.push(MarkdownTableSpan {
                start,
                end,
                columns,
            });
            index = next;
            continue;
        }
        index += 1;
    }
    spans
}

/// Fenced regions whose body contains a table separator.
fn fenced_table_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let lines = markdown_lines(text);
    let mut ranges = Vec::new();
    let mut fence_start: Option<usize> = None;
    let mut fence_has_separator = false;
    for (start, end, content) in lines {
        if is_fence_delimiter(content) {
            if let Some(open) = fence_start.take() {
                if fence_has_separator {
                    ranges.push(open..end);
                }
                fence_has_separator = false;
            } else {
                fence_start = Some(start);
            }
            continue;
        }
        if fence_start.is_some() && separator_column_count(content).is_some() {
            fence_has_separator = true;
        }
    }
    ranges
}

pub(super) fn protected_markdown_ranges(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut ranges: Vec<std::ops::Range<usize>> = markdown_table_spans(text)
        .into_iter()
        .map(|span| span.start..span.end)
        .collect();
    ranges.extend(fenced_table_ranges(text));
    ranges.sort_by_key(|range| range.start);
    ranges.retain(|range| range.start < range.end);
    ranges
}

/// Wrap tables wider than `max_columns` in a fence so they render as code.
/// `max_columns == 0` wraps every table.
fn wrap_markdown_tables(text: &str, max_columns: usize) -> String {
    let spans = markdown_table_spans(text);
    if spans
        .iter()
        .all(|span| max_columns > 0 && span.columns <= max_columns)
    {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len() + spans.len() * 8);
    let mut cursor = 0usize;
    for span in spans {
        // Spans are whole lines of `text`, in order.
        let (Some(before), Some(raw)) =
            (text.get(cursor..span.start), text.get(span.start..span.end))
        else {
            return text.to_string();
        };
        out.push_str(before);
        if max_columns > 0 && span.columns <= max_columns {
            out.push_str(raw);
        } else {
            let body = raw.trim_end_matches(['\n', '\r']);
            let trailing = raw.strip_prefix(body).unwrap_or_default();
            out.push_str("```\n");
            out.push_str(body);
            out.push('\n');
            out.push_str("```");
            out.push_str(trailing);
        }
        cursor = span.end;
    }
    out.push_str(text.get(cursor..).unwrap_or_default());
    out
}

/// Split plain text at `limit`, closing and reopening a code fence that
/// crosses a chunk boundary so the next message does not leave the fence.
pub(super) fn split_plain_keeping_fences(message: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    if message.is_empty() {
        return Vec::new();
    }
    if message.chars().count() <= limit {
        return vec![message.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = message;
    let mut in_code_block = false;
    while !remaining.is_empty() {
        let starts_in_code_block = in_code_block;
        let reopen_len = if starts_in_code_block {
            TELEGRAM_FENCE_REOPEN.chars().count()
        } else {
            0
        };
        if remaining.chars().count() + reopen_len <= limit {
            chunks.push(build_telegram_chunk(remaining, starts_in_code_block, false));
            break;
        }
        let close_reserve = TELEGRAM_FENCE_CLOSE.chars().count() + 1;
        let room = limit
            .saturating_sub(reopen_len)
            .saturating_sub(close_reserve)
            .max(1);
        let hard = byte_index_after_chars(remaining, room.min(remaining.chars().count()));
        let mut end = hard;
        if let Some((before_newline, _)) = remaining
            .get(..hard)
            .and_then(|area| area.rsplit_once('\n'))
        {
            let candidate = before_newline.len() + '\n'.len_utf8();
            if before_newline.chars().count() >= room / 2 && candidate > 0 {
                end = candidate;
            }
        }
        if end == 0 {
            end = remaining.chars().next().map_or(1, char::len_utf8);
        }
        // `end` is a char boundary: from `byte_index_after_chars`, just past
        // an ASCII `\n`, or the length of the first char.
        let Some((raw, rest)) = remaining.split_at_checked(end) else {
            chunks.push(build_telegram_chunk(remaining, starts_in_code_block, false));
            break;
        };
        in_code_block = code_block_state_after(raw, starts_in_code_block);
        chunks.push(build_telegram_chunk(
            raw,
            starts_in_code_block,
            in_code_block,
        ));
        remaining = rest;
    }
    chunks
}

pub(super) fn split_plain_for_limit(text: &str, limit: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let limit = limit.max(1);
    let mut chunks = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.chars().count() <= limit {
            chunks.push(rest.to_string());
            break;
        }
        let hard = byte_index_after_chars(rest, limit);
        let mut end = hard;
        if let Some((before_newline, _)) = rest.get(..hard).and_then(|area| area.rsplit_once('\n'))
        {
            let candidate = before_newline.len() + '\n'.len_utf8();
            if before_newline.chars().count() >= limit / 2 && candidate > 0 {
                end = candidate;
            }
        }
        if end == 0 {
            end = rest.chars().next().map_or(1, char::len_utf8);
        }
        // `end` is a char boundary: from `byte_index_after_chars`, just past
        // an ASCII `\n`, or the length of the first char.
        let Some((chunk, after)) = rest.split_at_checked(end) else {
            chunks.push(rest.to_string());
            break;
        };
        chunks.push(chunk.to_string());
        rest = after;
    }
    chunks
}

fn merge_into_last(chunks: &mut [String], parts: &mut Vec<String>, limit: usize) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = chunks.last_mut()
        && !last.is_empty()
        && last.chars().count() + parts[0].chars().count() <= limit
    {
        last.push_str(&parts.remove(0));
    }
}

/// Split `message`, keeping `protected` byte ranges intact when they fit in
/// `limit`. A protected table that does not fit breaks between rows and
/// repeats its header. Ranges must be char boundaries and non-overlapping.
pub(super) fn split_message_protecting(
    message: &str,
    limit: usize,
    protected: &[std::ops::Range<usize>],
) -> Vec<String> {
    if protected.is_empty() {
        let parts = split_plain_keeping_fences(message, limit);
        return if parts.is_empty() {
            vec![String::new()]
        } else {
            parts
        };
    }

    let mut chunks = Vec::new();
    let mut cursor = 0usize;
    for range in protected {
        if range.start < cursor || range.end > message.len() || range.start > range.end {
            continue;
        }
        // A range off a char boundary is skipped like the malformed ones above.
        let (Some(before), Some(piece)) = (
            message.get(cursor..range.start),
            message.get(range.start..range.end),
        ) else {
            continue;
        };
        if !before.is_empty() {
            let mut parts = split_plain_keeping_fences(before, limit);
            merge_into_last(&mut chunks, &mut parts, limit);
            chunks.extend(parts);
        }
        append_limited_pieces(&mut chunks, piece, limit);
        cursor = range.end;
    }
    if let Some(tail) = message.get(cursor..).filter(|tail| !tail.is_empty()) {
        let mut parts = split_plain_keeping_fences(tail, limit);
        merge_into_last(&mut chunks, &mut parts, limit);
        chunks.extend(parts);
    }
    if chunks.is_empty() {
        vec![String::new()]
    } else {
        chunks
    }
}

fn append_plain_telegram_chunks(chunks: &mut Vec<String>, text: &str) {
    if text.is_empty() {
        return;
    }
    let mut parts = split_message_for_telegram(text);
    let limit = TELEGRAM_MAX_MESSAGE_LENGTH
        .saturating_sub(telegram_chunk_marker_len(true, true))
        .max(1);
    if let (Some(last), Some(first)) = (chunks.last(), parts.first()) {
        let open_fence = code_block_state_after(last, false);
        if !open_fence && !last.is_empty() && last.chars().count() + first.chars().count() <= limit
        {
            merge_into_last(chunks, &mut parts, limit);
        }
    }
    chunks.extend(parts);
}

fn append_protected_piece(chunks: &mut Vec<String>, piece: &str) {
    let limit = TELEGRAM_MAX_MESSAGE_LENGTH
        .saturating_sub(telegram_chunk_marker_len(true, true))
        .max(1);
    append_limited_pieces(chunks, piece, limit);
}

fn append_limited_pieces(chunks: &mut Vec<String>, piece: &str, limit: usize) {
    if piece.is_empty() {
        return;
    }
    let parts = split_oversized_table(piece, limit);
    for part in parts {
        if let Some(last) = chunks.last_mut() {
            let open_fence = code_block_state_after(last, false);
            if !open_fence
                && !last.is_empty()
                && last.chars().count() + part.chars().count() <= limit
            {
                last.push_str(&part);
                continue;
            }
        }
        chunks.push(part);
    }
}

/// Keep a markdown table intact when it fits in `limit`. Otherwise break it
/// between rows and repeat the header and separator on each continuation.
/// A single row that still does not fit is split as plain text so later rows
/// are not dropped. A fenced table is split as code, closing and reopening
/// the fence on each piece.
fn split_oversized_table(table: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(1);
    if table.chars().count() <= limit {
        return vec![table.to_string()];
    }
    let Some((header, separator, rows)) = table_header_and_rows(table) else {
        // An opening fence (a wide table wrapped as code, or a table the
        // caller already fenced) is not a header row. Split that block as
        // code so each piece closes and reopens the fence.
        return split_plain_keeping_fences(table, limit);
    };
    let prefix = format!("{header}\n{separator}\n");
    if prefix.chars().count() >= limit {
        return split_plain_for_limit(table, limit);
    }

    let mut chunks = Vec::new();
    let mut current = prefix.clone();
    let mut has_row = false;
    for row in rows {
        let row_line = format!("{row}\n");
        if current.chars().count() + row_line.chars().count() <= limit {
            current.push_str(&row_line);
            has_row = true;
            continue;
        }
        if has_row {
            chunks.push(std::mem::take(&mut current));
            current = prefix.clone();
        }
        if current.chars().count() + row_line.chars().count() <= limit {
            current.push_str(&row_line);
            has_row = true;
            continue;
        }
        let mut oversized = current.clone();
        oversized.push_str(&row_line);
        chunks.extend(split_plain_for_limit(&oversized, limit));
        current = prefix.clone();
        has_row = false;
    }
    if has_row || chunks.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn table_header_and_rows(table: &str) -> Option<(String, String, Vec<String>)> {
    let lines: Vec<&str> = table
        .split_inclusive('\n')
        .map(|line| line.trim_end_matches(['\r', '\n']))
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() < 2 || !looks_like_table_row(lines[0]) {
        return None;
    }
    let separator = lines[1];
    separator_column_count(separator)?;
    let rows = lines[2..].iter().map(|line| (*line).to_string()).collect();
    Some((lines[0].to_string(), separator.to_string(), rows))
}

/// Like [`split_message_for_telegram`], but a markdown table is not broken
/// mid-row. A table that exceeds Telegram's text limit continues on the next
/// message with its header repeated.
pub(super) fn split_message_for_telegram_keeping_tables(message: &str) -> Vec<String> {
    let spans = markdown_table_spans(message);
    if spans.is_empty() {
        return split_message_for_telegram(message);
    }
    let mut chunks = Vec::new();
    let mut cursor = 0usize;
    for span in spans {
        // Spans are whole lines of `message`, in order.
        let (Some(before), Some(table)) = (
            message.get(cursor..span.start),
            message.get(span.start..span.end),
        ) else {
            return split_message_for_telegram(message);
        };
        if !before.is_empty() {
            append_plain_telegram_chunks(&mut chunks, before);
        }
        append_protected_piece(&mut chunks, table);
        cursor = span.end;
    }
    if let Some(tail) = message.get(cursor..).filter(|tail| !tail.is_empty()) {
        append_plain_telegram_chunks(&mut chunks, tail);
    }
    if chunks.is_empty() {
        vec![String::new()]
    } else {
        chunks
    }
}

fn neutralize_rich_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_fence = false;
    let mut math_block: Option<String> = None;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        let newline = line.strip_prefix(content).unwrap_or_default();
        if math_block.is_some() {
            if content.trim() == "$$" {
                let rendered = math_block.take().unwrap_or_default();
                out.push_str(rendered.trim_end_matches(['\n', '\r']));
                out.push_str(newline);
            } else if let Some(body) = math_block.as_mut() {
                body.push_str(line);
            }
            continue;
        }
        if is_fence_delimiter(content) {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence {
            out.push_str(line);
            continue;
        }
        if content.trim() == "$$" {
            math_block = Some(String::new());
            continue;
        }
        out.push_str(&neutralize_rich_line(content));
        out.push_str(newline);
    }
    if let Some(body) = math_block {
        out.push_str("$$");
        out.push('\n');
        out.push_str(&body);
    }
    out
}

/// The char that starts at byte `index` of `text`; `None` at the end or off a
/// char boundary. The byte scanners below only step by whole chars or past
/// ASCII delimiters, so their `index` is always a boundary.
fn char_at(text: &str, index: usize) -> Option<char> {
    text.get(index..)?.chars().next()
}

fn neutralize_rich_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let bytes = line.as_bytes();
    let mut index = 0usize;
    while index < line.len() {
        if bytes[index] == b'\\' {
            let ch = char_at(line, index).unwrap_or('\\');
            out.push(ch);
            index += ch.len_utf8();
            if index < line.len() {
                let next = char_at(line, index).unwrap_or('\0');
                out.push(next);
                index += next.len_utf8();
            }
            continue;
        }
        if bytes[index] == b'`'
            && let Some(span) = line
                .get(index..)
                .and_then(|rest| rest.get(..matching_backtick_span(rest)?))
        {
            out.push_str(span);
            index += span.len();
            continue;
        }
        if bytes[index] == b'!'
            && let Some((len, replacement)) = line.get(index..).and_then(rewrite_markdown_image)
        {
            out.push_str(&replacement);
            index += len;
            continue;
        }
        if bytes[index] == b'$'
            && let Some((len, inner)) = line.get(index..).and_then(take_math_span)
        {
            out.push_str(inner);
            index += len;
            continue;
        }
        let Some(ch) = char_at(line, index) else {
            break;
        };
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// Length of a backtick span whose closer is the same length as its opener.
/// ``echo "$HOME$"`` is one span; a single backtick must not close it.
fn matching_backtick_span(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    if bytes.first() != Some(&b'`') {
        return None;
    }
    let open = bytes.iter().take_while(|byte| **byte == b'`').count();
    let mut search = open;
    while search < bytes.len() {
        if bytes[search] != b'`' {
            search += 1;
            continue;
        }
        let close = bytes[search..]
            .iter()
            .take_while(|byte| **byte == b'`')
            .count();
        if close == open {
            return Some(search + close);
        }
        search += close;
    }
    None
}

fn take_math_span(line: &str) -> Option<(usize, &str)> {
    if let Some(rest) = line.strip_prefix("$$") {
        let end = find_unescaped(rest, "$$")?;
        if end == 0 {
            return None;
        }
        Some((end + 4, rest.get(..end)?))
    } else if let Some(rest) = line.strip_prefix('$') {
        let end = find_unescaped(rest, "$")?;
        if end == 0 {
            return None;
        }
        // `end` is the offset of the closing ASCII `$`.
        let (inner, closing) = rest.split_at_checked(end)?;
        // `$400 and $x^2$` must not become one span. A real inline span does not
        // start or end with whitespace, and it does not close in front of a digit.
        if inner.starts_with(char::is_whitespace) || inner.ends_with(char::is_whitespace) {
            return None;
        }
        if closing
            .strip_prefix('$')?
            .starts_with(|ch: char| ch.is_ascii_digit())
        {
            return None;
        }
        Some((end + 2, inner))
    } else {
        None
    }
}

/// Byte index of `delimiter` whose first byte is not escaped.
///
/// `$a\$b$` closes on the final dollar. The `\$` stays inside the span.
fn find_unescaped(text: &str, delimiter: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 1;
            if index < bytes.len() {
                let next = char_at(text, index).unwrap_or('\0');
                index += next.len_utf8();
            }
            continue;
        }
        if text
            .get(index..)
            .is_some_and(|rest| rest.starts_with(delimiter))
        {
            return Some(index);
        }
        let ch = char_at(text, index).unwrap_or('\0');
        index += ch.len_utf8();
    }
    None
}

fn rewrite_markdown_image(text: &str) -> Option<(usize, String)> {
    let rest = text.strip_prefix("![")?;
    let (alt, after_bracket) = rest.split_once(']')?;
    let url_body = after_bracket.strip_prefix('(')?;
    let paren_end = matching_paren_end(url_body)?;
    let url = url_body.get(..paren_end)?;
    if url.is_empty() {
        return None;
    }
    let replacement = if alt.is_empty() {
        url.to_string()
    } else {
        format!("[{alt}]({url})")
    };
    let len = 2 + alt.len() + 1 + 1 + paren_end + 1;
    Some((len, replacement))
}

/// Byte index of the `)` that closes a markdown destination.
///
/// `![](https://example.com/a_(b).png)` keeps the parenthesis in the path.
/// The wrapper's closer is the one that returns the depth to zero.
fn matching_paren_end(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut depth = 1usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\\' {
            index += 1;
            if index < bytes.len() {
                let next = char_at(body, index).unwrap_or('\0');
                index += next.len_utf8();
            }
            continue;
        }
        match bytes[index] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
        let ch = char_at(body, index).unwrap_or('\0');
        index += ch.len_utf8();
    }
    None
}

/// Markdown passed to `sendRichMessage`. Strips math delimiters and image
/// embeds, and fences tables that exceed the 20-column limit.
pub(super) fn prepare_rich_markdown(text: &str) -> String {
    let neutralized = neutralize_rich_markdown(text);
    wrap_markdown_tables(&neutralized, TELEGRAM_RICH_MAX_TABLE_COLUMNS)
}

pub(super) fn project_rich_message(value: &serde_json::Value) -> Option<String> {
    let blocks = value.get("blocks")?.as_array()?;
    let text = project_blocks(blocks);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Visible body of an inbound Telegram message.
///
/// A plain `text` string wins. Rich-only messages, and messages whose `text`
/// is itself a RichText value (string, array, or typed object), become
/// GitHub-flavored markdown. Models and the WebUI already consume that form.
pub(super) fn incoming_message_text(message: &serde_json::Value) -> Option<String> {
    if let Some(text) = message.get("text") {
        let rendered = match text {
            serde_json::Value::String(text) if !text.is_empty() => text.clone(),
            serde_json::Value::String(_) => String::new(),
            other => project_rich_text(other),
        };
        let trimmed = rendered.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    message.get("rich_message").and_then(project_rich_message)
}

fn project_blocks(blocks: &[serde_json::Value]) -> String {
    blocks
        .iter()
        .map(project_block)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn project_block(block: &serde_json::Value) -> String {
    let kind = block
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    match kind {
        "table" => project_table(block),
        "list" => project_list(block),
        "heading" => {
            let size = block
                .get("size")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(1);
            let level = usize::try_from(size).unwrap_or(1).clamp(1, 6);
            let text = block.get("text").map(project_rich_text).unwrap_or_default();
            format!("{} {text}", "#".repeat(level))
        }
        "pre" => {
            let lang = block
                .get("language")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let text = block.get("text").map(project_rich_text).unwrap_or_default();
            format!("```{lang}\n{text}\n```")
        }
        "divider" => "---".to_string(),
        "mathematical_expression" => block
            .get("expression")
            .map(project_rich_text)
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| project_nested_content(block)),
        "block_quotation" | "expandable_block_quotation" | "pull_quotation" => {
            project_nested_content(block)
                .lines()
                .map(|line| format!("> {line}"))
                .collect::<Vec<_>>()
                .join("\n")
        }
        _ => project_nested_content(block),
    }
}

fn project_nested_content(block: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    if let Some(text) = block.get("text") {
        let rendered = project_rich_text(text);
        if !rendered.is_empty() {
            parts.push(rendered);
        }
    }
    if let Some(summary) = block.get("summary") {
        let rendered = project_rich_text(summary);
        if !rendered.is_empty() {
            parts.push(rendered);
        }
    }
    if let Some(caption) = block.get("caption") {
        let rendered = project_rich_text(caption);
        if !rendered.is_empty() {
            parts.push(rendered);
        }
    }
    if let Some(blocks) = block.get("blocks").and_then(serde_json::Value::as_array) {
        let nested = project_blocks(blocks);
        if !nested.is_empty() {
            parts.push(nested);
        }
    }
    parts.join("\n")
}

fn project_rich_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items.iter().map(project_rich_text).collect(),
        serde_json::Value::Object(map) => project_rich_text_object(map),
        _ => String::new(),
    }
}

fn project_rich_text_object(map: &serde_json::Map<String, serde_json::Value>) -> String {
    let kind = map
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let inner = map.get("text").map(project_rich_text).unwrap_or_default();
    let formatted = match kind {
        "bold" => wrap_markdown_affix("**", &inner, "**"),
        "italic" => wrap_markdown_affix("*", &inner, "*"),
        "strikethrough" => wrap_markdown_affix("~~", &inner, "~~"),
        "code" => wrap_inline_code(&inner),
        "url" | "text_link" | "email_address" | "phone_number" | "text_mention" => {
            project_rich_link(map, &inner)
        }
        "mathematical_expression" => first_nonempty_field(map, &["expression", "latex", "source"])
            .unwrap_or_else(|| inner.clone()),
        "custom_emoji" => first_nonempty_field(map, &["alternative_text", "emoji"])
            .unwrap_or_else(|| inner.clone()),
        "button" => map
            .get("button")
            .map(project_rich_text)
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| inner.clone()),
        _ => String::new(),
    };
    let body = if !formatted.is_empty() {
        formatted
    } else if !inner.is_empty() {
        inner
    } else {
        first_nonempty_field(
            map,
            &["source", "expression", "latex", "value", "alternative_text"],
        )
        .unwrap_or_default()
    };
    match map.get("credit").map(project_rich_text) {
        Some(credit) if !credit.is_empty() && !body.is_empty() => format!("{body} {credit}"),
        Some(credit) if !credit.is_empty() => credit,
        _ => body,
    }
}

fn wrap_markdown_affix(prefix: &str, text: &str, suffix: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("{prefix}{text}{suffix}")
    }
}

fn wrap_inline_code(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    if text.contains('`') {
        format!("`` {text} ``")
    } else {
        format!("`{text}`")
    }
}

fn project_rich_link(map: &serde_json::Map<String, serde_json::Value>, inner: &str) -> String {
    let href = first_nonempty_field(map, &["url", "email", "email_address", "phone_number"]);
    match (inner.is_empty(), href) {
        (true, Some(href)) => href,
        (false, Some(href)) if href != inner => format!("[{inner}]({href})"),
        _ => inner.to_string(),
    }
}

fn first_nonempty_field(
    map: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<String> {
    keys.iter().find_map(|key| {
        map.get(*key)
            .and_then(serde_json::Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    })
}

fn project_list(block: &serde_json::Value) -> String {
    let Some(items) = block.get("items").and_then(serde_json::Value::as_array) else {
        return String::new();
    };
    let mut lines = Vec::new();
    for item in items {
        let has_checkbox = item
            .get("has_checkbox")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let checked = item
            .get("is_checked")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let label = item
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let marker = if has_checkbox {
            if checked { "- [x]" } else { "- [ ]" }
        } else if label.is_empty() {
            "-"
        } else {
            label
        };
        let body = item
            .get("blocks")
            .and_then(serde_json::Value::as_array)
            .map(|blocks| project_blocks(blocks))
            .unwrap_or_default();
        if body.is_empty() {
            lines.push(marker.to_string());
            continue;
        }
        let mut body_lines = body.lines();
        if let Some(first) = body_lines.next() {
            lines.push(format!("{marker} {first}"));
            for extra in body_lines {
                lines.push(format!("  {extra}"));
            }
        }
    }
    lines.join("\n")
}

fn project_table(block: &serde_json::Value) -> String {
    let Some(rows) = block.get("cells").and_then(serde_json::Value::as_array) else {
        return String::new();
    };
    let mut lines = Vec::new();
    for (row_index, row) in rows.iter().enumerate() {
        let Some(cells) = row.as_array() else {
            continue;
        };
        let rendered: Vec<String> = cells
            .iter()
            .map(|cell| {
                cell.get("text")
                    .map(project_rich_text)
                    .unwrap_or_default()
                    .replace('\n', " ")
            })
            .collect();
        lines.push(format!("| {} |", rendered.join(" | ")));
        if row_index == 0 {
            let separator = vec!["---"; rendered.len()].join(" | ");
            lines.push(format!("| {separator} |"));
        }
    }
    if let Some(caption) = block.get("caption") {
        let caption = project_rich_text(caption);
        if !caption.is_empty() {
            lines.push(caption);
        }
    }
    lines.join("\n")
}

/// Split a message into chunks that respect Telegram's 4096 character limit.
/// Tries to split at word boundaries when possible, and handles continuation.
/// The split budget includes continuation markers and synthetic code fences
/// exactly as `send_text_chunks` will send them.
pub(super) fn split_message_for_telegram(message: &str) -> Vec<String> {
    if message.chars().count() <= TELEGRAM_MAX_MESSAGE_LENGTH {
        return vec![message.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = message;
    let mut in_code_block = false;

    while !remaining.is_empty() {
        let has_previous = !chunks.is_empty();

        if telegram_chunk_send_len(remaining, in_code_block, has_previous, false)
            <= TELEGRAM_MAX_MESSAGE_LENGTH
        {
            let chunk = build_telegram_chunk(remaining, in_code_block, false);
            chunks.push(chunk);
            break;
        }

        let max_take = max_nonfinal_telegram_raw_chars(remaining, in_code_block, has_previous);
        let hard_split = byte_index_after_chars(remaining, max_take);
        let chunk_end = preferred_telegram_split_end(
            remaining,
            hard_split,
            max_take,
            in_code_block,
            has_previous,
        );

        // `chunk_end` is a char boundary: from `byte_index_after_chars` or
        // just past an ASCII `\n` or ` `.
        let Some((raw_chunk, rest)) = remaining.split_at_checked(chunk_end) else {
            chunks.push(build_telegram_chunk(remaining, in_code_block, false));
            break;
        };
        let starts_in_code_block = in_code_block;
        in_code_block = code_block_state_after(raw_chunk, in_code_block);
        chunks.push(build_telegram_chunk(raw_chunk, starts_in_code_block, true));
        remaining = rest;
    }

    chunks
}

fn build_telegram_chunk(raw_chunk: &str, starts_in_code_block: bool, has_next: bool) -> String {
    let reopen_prefix = if starts_in_code_block {
        TELEGRAM_FENCE_REOPEN
    } else {
        ""
    };
    let ends_in_code_block = code_block_state_after(raw_chunk, starts_in_code_block);
    let needs_synthetic_close = has_next && ends_in_code_block;
    let mut chunk = String::with_capacity(
        reopen_prefix.len()
            + raw_chunk.len()
            + if needs_synthetic_close {
                "\n```".len()
            } else {
                0
            },
    );
    chunk.push_str(reopen_prefix);
    chunk.push_str(raw_chunk);
    if needs_synthetic_close {
        if !chunk.ends_with('\n') {
            chunk.push('\n');
        }
        chunk.push_str(TELEGRAM_FENCE_CLOSE);
    }
    chunk
}

pub(super) fn format_telegram_text_chunk(chunk: &str, index: usize, total: usize) -> String {
    if total <= 1 {
        return chunk.to_string();
    }

    if index == 0 {
        format!("{chunk}{TELEGRAM_CONTINUES_SUFFIX}")
    } else if index == total - 1 {
        format!("{TELEGRAM_CONTINUED_PREFIX}{chunk}")
    } else {
        format!("{TELEGRAM_CONTINUED_PREFIX}{chunk}{TELEGRAM_CONTINUES_SUFFIX}")
    }
}

/// Chunk list `send_text_chunks_resuming` posts for `rich`.
///
/// Narration progress indexes this list. A skip computed from another
/// splitter would drop or repeat text.
pub(super) fn delivery_chunks(message: &str, rich: bool) -> Vec<String> {
    if !rich {
        return split_message_for_telegram_keeping_tables(message);
    }
    let prepared = prepare_rich_markdown(message);
    let budget = TELEGRAM_RICH_MAX_MESSAGE_LENGTH
        .saturating_sub(telegram_chunk_marker_len(true, true))
        .max(1);
    split_message_protecting(&prepared, budget, &protected_markdown_ranges(&prepared))
}

/// Text actually handed to one send call for `chunks[index]`.
pub(super) fn telegram_chunk_payload(
    chunks: &[String],
    index: usize,
    rich: bool,
) -> Option<String> {
    let chunk = chunks.get(index)?;
    let marked = format_telegram_text_chunk(chunk, index, chunks.len());
    let limit = if rich {
        TELEGRAM_RICH_MAX_MESSAGE_LENGTH
    } else {
        TELEGRAM_MAX_MESSAGE_LENGTH
    };
    Some(if marked.chars().count() <= limit {
        marked
    } else {
        chunk.clone()
    })
}

/// `(skip_chunks, html_fallback_skip)` for a narration resume.
///
/// Complete chunks are trusted only when their concatenation still matches
/// `prefix`. An HTML fallback position is trusted only when the chunk it
/// belongs to is still the resume point.
pub(super) fn narration_resume_cursor(
    chunks: &[String],
    rich: bool,
    delivered: usize,
    prefix: &str,
    html_fallback_skip: usize,
    html_fallback_chunk: &str,
) -> (usize, usize) {
    let complete =
        delivered > 0 && chunks.len() >= delivered && chunks[..delivered].concat() == prefix;
    let skip = if complete { delivered } else { 0 };
    if html_fallback_skip == 0 || html_fallback_chunk.is_empty() {
        return (skip, 0);
    }
    let index = if delivered == 0 {
        0
    } else if complete {
        delivered
    } else {
        return (0, 0);
    };
    match telegram_chunk_payload(chunks, index, rich) {
        Some(payload) if payload == html_fallback_chunk => (index, html_fallback_skip),
        _ => (skip, 0),
    }
}

pub(super) fn telegram_chunk_marker_len(has_previous: bool, has_next: bool) -> usize {
    let prefix_len = if has_previous {
        TELEGRAM_CONTINUED_PREFIX.chars().count()
    } else {
        0
    };
    let suffix_len = if has_next {
        TELEGRAM_CONTINUES_SUFFIX.chars().count()
    } else {
        0
    };
    prefix_len + suffix_len
}

fn telegram_chunk_body_len(raw_chunk: &str, starts_in_code_block: bool, has_next: bool) -> usize {
    let reopen_len = if starts_in_code_block {
        TELEGRAM_FENCE_REOPEN.chars().count()
    } else {
        0
    };
    let raw_len = raw_chunk.chars().count();
    let ends_in_code_block = code_block_state_after(raw_chunk, starts_in_code_block);
    let synthetic_close_len = if has_next && ends_in_code_block {
        TELEGRAM_FENCE_CLOSE.chars().count() + usize::from(!raw_chunk.ends_with('\n'))
    } else {
        0
    };

    reopen_len + raw_len + synthetic_close_len
}

fn telegram_chunk_send_len(
    raw_chunk: &str,
    starts_in_code_block: bool,
    has_previous: bool,
    has_next: bool,
) -> usize {
    telegram_chunk_marker_len(has_previous, has_next)
        + telegram_chunk_body_len(raw_chunk, starts_in_code_block, has_next)
}

fn max_nonfinal_telegram_raw_chars(
    remaining: &str,
    starts_in_code_block: bool,
    has_previous: bool,
) -> usize {
    let remaining_chars = remaining.chars().count();
    let marker_len = telegram_chunk_marker_len(has_previous, true);
    let reopen_len = if starts_in_code_block {
        TELEGRAM_FENCE_REOPEN.chars().count()
    } else {
        0
    };
    let upper = remaining_chars
        .saturating_sub(1)
        .min(TELEGRAM_MAX_MESSAGE_LENGTH - marker_len - reopen_len);

    for take in (1..=upper).rev() {
        let end = byte_index_after_chars(remaining, take);
        if remaining.get(..end).is_some_and(|prefix| {
            telegram_chunk_send_len(prefix, starts_in_code_block, has_previous, true)
                <= TELEGRAM_MAX_MESSAGE_LENGTH
        }) {
            return take;
        }
    }

    1
}

fn byte_index_after_chars(s: &str, char_count: usize) -> usize {
    if char_count == 0 {
        return 0;
    }
    s.char_indices()
        .nth(char_count)
        .map_or(s.len(), |(idx, _)| idx)
}

fn preferred_telegram_split_end(
    remaining: &str,
    hard_split: usize,
    max_take: usize,
    starts_in_code_block: bool,
    has_previous: bool,
) -> usize {
    // `hard_split` comes from `byte_index_after_chars`; a miss finds no
    // newline or space and keeps the hard split.
    let search_area = remaining.get(..hard_split).unwrap_or_default();
    let candidate_fits = |end: usize| {
        end > 0
            && end < remaining.len()
            && remaining.get(..end).is_some_and(|prefix| {
                telegram_chunk_send_len(prefix, starts_in_code_block, has_previous, true)
                    <= TELEGRAM_MAX_MESSAGE_LENGTH
            })
    };

    if let Some((before_newline, _)) = search_area.rsplit_once('\n') {
        let end = before_newline.len() + '\n'.len_utf8();
        if before_newline.chars().count() >= max_take / 2 && candidate_fits(end) {
            return end;
        }
    }

    if let Some(pos) = search_area.rfind(' ') {
        let end = pos + ' '.len_utf8();
        if candidate_fits(end) {
            return end;
        }
    }

    hard_split
}

pub(super) fn code_block_state_after(text: &str, mut in_code_block: bool) -> bool {
    for line in text.split('\n') {
        if line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
        }
    }
    in_code_block
}

impl TelegramChannel {
    /// Convert Markdown to Telegram HTML format.
    /// Telegram HTML supports: <b>, <i>, <u>, <s>, <code>, <pre>, <a href="...">
    /// This mirrors OpenClaw's markdownToTelegramHtml approach.
    pub(super) fn markdown_to_telegram_html(text: &str) -> String {
        let text = wrap_markdown_tables(text, 0);
        let lines: Vec<&str> = text.split('\n').collect();
        let mut result_lines: Vec<String> = Vec::new();
        let mut in_fence = false;

        for line in &lines {
            let trimmed_line = line.trim_start();
            if trimmed_line.starts_with("```") {
                // Preserve fence lines so the second-pass block parser can consume them
                // without interference from inline backtick handling.
                in_fence = !in_fence;
                result_lines.push(trimmed_line.to_string());
                continue;
            }
            if in_fence {
                // Telegram rejects inline HTML nested inside `<pre><code>`, so a
                // fenced table must be escaped rather than formatted.
                result_lines.push(Self::escape_html(line));
                continue;
            }

            let mut line_out = String::new();

            // Handle code blocks (``` ... ```) - handled at text level below
            // Handle headers: ## Title → <b>Title</b>
            let stripped = line.trim_start_matches('#');
            let header_level = line.len() - stripped.len();
            if header_level > 0 && line.starts_with('#') && stripped.starts_with(' ') {
                let title = Self::escape_html(stripped.trim());
                result_lines.push(format!("<b>{title}</b>"));
                continue;
            }

            // Inline formatting
            let mut i = 0;
            let bytes = line.as_bytes();
            let len = bytes.len();
            // `i` only steps by whole chars or past ASCII markers, so it is
            // always a char boundary of `line`.
            while i < len {
                // Bold: **text** or __text__
                if i + 1 < len
                    && bytes[i] == b'*'
                    && bytes[i + 1] == b'*'
                    && let Some((inner, _)) =
                        line.get(i + 2..).and_then(|rest| rest.split_once("**"))
                {
                    i += 4 + inner.len();
                    let inner = Self::escape_html(inner);
                    let _ = write!(line_out, "<b>{inner}</b>");
                    continue;
                }
                if i + 1 < len
                    && bytes[i] == b'_'
                    && bytes[i + 1] == b'_'
                    && let Some((inner, _)) =
                        line.get(i + 2..).and_then(|rest| rest.split_once("__"))
                {
                    i += 4 + inner.len();
                    let inner = Self::escape_html(inner);
                    let _ = write!(line_out, "<b>{inner}</b>");
                    continue;
                }
                // Italic: *text* or _text_ (single)
                if bytes[i] == b'*'
                    && (i == 0 || bytes[i - 1] != b'*')
                    && let Some((inner, _)) =
                        line.get(i + 1..).and_then(|rest| rest.split_once('*'))
                    && !inner.is_empty()
                {
                    i += 2 + inner.len();
                    let inner = Self::escape_html(inner);
                    let _ = write!(line_out, "<i>{inner}</i>");
                    continue;
                }
                // Inline code: `code`
                if bytes[i] == b'`'
                    && (i == 0 || bytes[i - 1] != b'`')
                    && let Some((inner, _)) =
                        line.get(i + 1..).and_then(|rest| rest.split_once('`'))
                {
                    i += 2 + inner.len();
                    let inner = Self::escape_html(inner);
                    let _ = write!(line_out, "<code>{inner}</code>");
                    continue;
                }
                // Markdown link: [text](url)
                if bytes[i] == b'['
                    && let Some((text_part, after_bracket)) =
                        line.get(i + 1..).and_then(|rest| rest.split_once(']'))
                    && let Some((url, _)) = after_bracket
                        .strip_prefix('(')
                        .and_then(|rest| rest.split_once(')'))
                    && (url.starts_with("http://") || url.starts_with("https://"))
                {
                    let text_html = Self::escape_html(text_part);
                    let url_html = Self::escape_html(url);
                    let _ = write!(line_out, "<a href=\"{url_html}\">{text_html}</a>");
                    // `[` text `](` url `)`
                    i += 1 + text_part.len() + 2 + url.len() + 1;
                    continue;
                }
                // Strikethrough: ~~text~~
                if i + 1 < len
                    && bytes[i] == b'~'
                    && bytes[i + 1] == b'~'
                    && let Some((inner, _)) =
                        line.get(i + 2..).and_then(|rest| rest.split_once("~~"))
                {
                    i += 4 + inner.len();
                    let inner = Self::escape_html(inner);
                    let _ = write!(line_out, "<s>{inner}</s>");
                    continue;
                }
                // Default: escape HTML entities
                let Some(ch) = char_at(line, i) else {
                    break;
                };
                match ch {
                    '<' => line_out.push_str("&lt;"),
                    '>' => line_out.push_str("&gt;"),
                    '&' => line_out.push_str("&amp;"),
                    '"' => line_out.push_str("&quot;"),
                    '\'' => line_out.push_str("&#39;"),
                    _ => line_out.push(ch),
                }
                i += ch.len_utf8();
            }
            result_lines.push(line_out);
        }

        // Second pass: handle ``` code blocks across lines
        let joined = result_lines.join("\n");
        let mut final_out = String::with_capacity(joined.len());
        let mut in_code_block = false;
        let mut code_buf = String::new();

        for line in joined.split('\n') {
            let trimmed = line.trim();
            if trimmed.starts_with("```") {
                if in_code_block {
                    in_code_block = false;
                    let escaped = code_buf.trim_end_matches('\n');
                    // Telegram HTML parse mode supports <pre> and <code>, but not class attributes.
                    let _ = writeln!(final_out, "<pre><code>{escaped}</code></pre>");
                    code_buf.clear();
                } else {
                    in_code_block = true;
                    code_buf.clear();
                }
            } else if in_code_block {
                code_buf.push_str(line);
                code_buf.push('\n');
            } else {
                final_out.push_str(line);
                final_out.push('\n');
            }
        }
        if in_code_block && !code_buf.is_empty() {
            let _ = writeln!(final_out, "<pre><code>{}</code></pre>", code_buf.trim_end());
        }

        final_out.trim_end_matches('\n').to_string()
    }

    pub(super) fn escape_html(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    }
}

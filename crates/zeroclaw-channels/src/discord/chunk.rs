//! Outbound message chunking: split agent text into Discord's 2000-character
//! message limit, with a paragraph- and code-fence-aware multi-message mode.
//! Also fits a message's embeds to Discord's structural limits (see
//! [`budget_embeds`]).

use super::embed::DiscordEmbed;
use super::types::DISCORD_MAX_MESSAGE_LENGTH;

/// Room kept free in each chunk of a fenced message for the fence that closes
/// a code block at the end of one chunk and the one that reopens it at the
/// start of the next.
const FENCE_RESERVE: usize = 32;
/// Longest opening fence line (with its language tag) repeated when a code
/// block is reopened; a longer one is reopened as a bare fence.
const MAX_REOPEN_FENCE_CHARS: usize = 24;

/// Split a message into chunks that respect Discord's 2000-character limit.
/// Tries to split at word boundaries when possible. A fenced code block cut
/// across chunks is closed at the end of each chunk and reopened (with its
/// language tag) at the start of the next, so every chunk renders on its own.
pub(crate) fn split_message_for_discord(message: &str) -> Vec<String> {
    if message.chars().count() <= DISCORD_MAX_MESSAGE_LENGTH {
        return vec![message.to_string()];
    }
    if !message.contains("```") {
        return split_plain(message, DISCORD_MAX_MESSAGE_LENGTH);
    }

    let mut chunks = Vec::new();
    let mut open_fence: Option<String> = None;
    for piece in split_plain(message, DISCORD_MAX_MESSAGE_LENGTH - FENCE_RESERVE) {
        let mut chunk = String::with_capacity(piece.len() + FENCE_RESERVE);
        if let Some(fence) = &open_fence {
            chunk.push_str(fence);
            chunk.push('\n');
        }
        chunk.push_str(&piece);
        for line in piece.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") {
                open_fence = match open_fence {
                    Some(_) => None,
                    None if trimmed.chars().count() <= MAX_REOPEN_FENCE_CHARS => {
                        Some(trimmed.trim_end().to_string())
                    }
                    None => Some("```".to_string()),
                };
            }
        }
        if open_fence.is_some() {
            if !chunk.ends_with('\n') {
                chunk.push('\n');
            }
            chunk.push_str("```");
        }
        chunks.push(chunk);
    }
    chunks
}

/// Split `message` into chunks of at most `limit` characters, breaking at a
/// newline or space when one is close enough to the limit.
fn split_plain(message: &str, limit: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut remaining = message;

    while !remaining.is_empty() {
        // Split at the `limit`th character boundary. If there are fewer than
        // `limit` chars left, `after_limit` is empty and the tail is emitted
        // directly.
        let (search_area, after_limit) = remaining
            .char_indices()
            .nth(limit)
            .and_then(|(idx, _)| remaining.split_at_checked(idx))
            .unwrap_or((remaining, ""));
        let hard_split = search_area.len();

        let chunk_end = if after_limit.is_empty() {
            hard_split
        } else {
            // Try to find a good break point (newline, then space).
            // Prefer splitting at newline
            if let Some((before_newline, _)) = search_area.rsplit_once('\n') {
                // Don't split if the newline is too close to the end
                if before_newline.chars().count() >= limit / 2 {
                    before_newline.len() + 1
                } else {
                    // Try space as fallback
                    search_area.rfind(' ').map_or(hard_split, |space| space + 1)
                }
            } else if let Some(pos) = search_area.rfind(' ') {
                pos + 1
            } else {
                // Hard split at the limit
                hard_split
            }
        };

        // Every candidate end is a char boundary: the `limit`th char's offset or
        // one byte past an ASCII `\n` or ` `.
        let Some((chunk, rest)) = remaining.split_at_checked(chunk_end) else {
            chunks.push(remaining.to_string());
            break;
        };
        chunks.push(chunk.to_string());
        remaining = rest;
    }

    chunks
}

/// Split a message into multiple logical chunks at paragraph boundaries for
/// multi-message delivery. Respects code fences — never splits inside a
/// fenced code block. Falls back to [`split_message_for_discord`] for any
/// segment that exceeds `max_len`.
pub(crate) fn split_message_for_discord_multi(content: &str, max_len: usize) -> Vec<String> {
    if content.is_empty() {
        return vec![];
    }

    // Gather paragraph-level segments, respecting code fences.
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_fence = false;

    for line in content.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        }

        // If we hit a blank line outside a fence, that's a paragraph break.
        if line.is_empty() && !in_fence && !current.is_empty() {
            segments.push(current.trim_end().to_string());
            current.clear();
            continue;
        }

        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        segments.push(current.trim_end().to_string());
    }

    // Now coalesce small segments and split oversized ones.
    let mut chunks: Vec<String> = Vec::new();

    for segment in segments {
        if segment.chars().count() > max_len {
            // This segment (possibly a large code fence) exceeds the limit.
            // Fall back to the word-boundary splitter.
            let sub_chunks = split_message_for_discord(&segment);
            chunks.extend(sub_chunks);
        } else {
            chunks.push(segment);
        }
    }

    if chunks.is_empty() {
        vec![content.to_string()]
    } else {
        chunks
    }
}

pub(crate) fn chunks_for_send(
    content: &str,
    stream_mode: zeroclaw_config::schema::StreamMode,
    max_len: usize,
    has_local_files: bool,
) -> Vec<String> {
    let mut chunks = match stream_mode {
        zeroclaw_config::schema::StreamMode::MultiMessage => {
            split_message_for_discord_multi(content, max_len)
        }
        _ => split_message_for_discord(content),
    };
    if chunks.is_empty() && has_local_files {
        chunks.push(String::new());
    }
    chunks
}

const EMBED_MAX_TITLE: usize = 256;
const EMBED_MAX_DESCRIPTION: usize = 4096;
const EMBED_MAX_FIELD_NAME: usize = 256;
const EMBED_MAX_FIELD_VALUE: usize = 1024;
const EMBED_MAX_FOOTER_TEXT: usize = 2048;
const EMBED_MAX_AUTHOR_NAME: usize = 256;
const EMBED_MAX_FIELDS: usize = 25;
const EMBED_MAX_PER_MESSAGE: usize = 10;
/// Discord caps the *sum* of all characters across one embed (and across the
/// whole message's embeds) at 6000.
const EMBED_MAX_TOTAL_CHARS: usize = 6000;

/// Clamp `embeds` to Discord's limits in place. Returns `true` when a
/// structural limit forced something to be dropped (so the caller fires ⚠️);
/// silent length trims alone return `false`.
pub(crate) fn budget_embeds(embeds: &mut Vec<DiscordEmbed>) -> bool {
    let mut overflow = false;

    if embeds.len() > EMBED_MAX_PER_MESSAGE {
        embeds.truncate(EMBED_MAX_PER_MESSAGE);
        overflow = true;
    }

    for embed in embeds.iter_mut() {
        if let Some(title) = embed.title.as_mut() {
            truncate_chars(title, EMBED_MAX_TITLE);
        }
        if let Some(description) = embed.description.as_mut() {
            truncate_chars(description, EMBED_MAX_DESCRIPTION);
        }
        if let Some(footer) = embed.footer.as_mut() {
            truncate_chars(&mut footer.text, EMBED_MAX_FOOTER_TEXT);
        }
        if let Some(author) = embed.author.as_mut() {
            truncate_chars(&mut author.name, EMBED_MAX_AUTHOR_NAME);
        }
        if embed.fields.len() > EMBED_MAX_FIELDS {
            embed.fields.truncate(EMBED_MAX_FIELDS);
            overflow = true;
        }
        for field in embed.fields.iter_mut() {
            truncate_chars(&mut field.name, EMBED_MAX_FIELD_NAME);
            truncate_chars(&mut field.value, EMBED_MAX_FIELD_VALUE);
        }
    }

    while total_embed_chars(embeds) > EMBED_MAX_TOTAL_CHARS {
        if embeds.len() > 1 {
            embeds.pop();
            overflow = true;
            continue;
        }
        let embed = &mut embeds[0];
        let excess = embed_char_count(embed).saturating_sub(EMBED_MAX_TOTAL_CHARS);
        if let Some(description) = embed.description.as_mut() {
            let target = description.chars().count().saturating_sub(excess);
            truncate_chars(description, target);
        }
        while embed_char_count(embed) > EMBED_MAX_TOTAL_CHARS && !embed.fields.is_empty() {
            embed.fields.pop();
        }
        overflow = true;
        break;
    }

    overflow
}

/// Number of characters Discord counts toward an embed's 6000-char budget:
/// title, description, every field name+value, footer text, and author name.
fn embed_char_count(embed: &DiscordEmbed) -> usize {
    let mut count = 0;
    count += embed.title.as_ref().map_or(0, |s| s.chars().count());
    count += embed.description.as_ref().map_or(0, |s| s.chars().count());
    count += embed.footer.as_ref().map_or(0, |f| f.text.chars().count());
    count += embed.author.as_ref().map_or(0, |a| a.name.chars().count());
    for field in &embed.fields {
        count += field.name.chars().count() + field.value.chars().count();
    }
    count
}

fn total_embed_chars(embeds: &[DiscordEmbed]) -> usize {
    embeds.iter().map(embed_char_count).sum()
}

/// Truncate `s` to at most `max` characters, appending an ellipsis when it had
/// to cut (the ellipsis counts toward `max`). A char-boundary-safe trim.
fn truncate_chars(s: &mut String, max: usize) {
    if s.chars().count() <= max {
        return;
    }
    if max == 0 {
        s.clear();
        return;
    }
    let keep = max - 1;
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    *s = out;
}

#[cfg(test)]
mod embed_budget_tests {
    use super::super::embed::{DiscordEmbed, EmbedField, EmbedFooter};
    use super::{budget_embeds, embed_char_count};

    #[test]
    fn description_over_limit_is_trimmed_without_flagging_overflow() {
        let mut embeds = vec![DiscordEmbed {
            description: Some("x".repeat(5000)),
            ..Default::default()
        }];
        let overflow = budget_embeds(&mut embeds);
        assert!(
            !overflow,
            "a graceful length trim is not structural overflow"
        );
        let desc = embeds[0].description.as_ref().unwrap();
        assert_eq!(desc.chars().count(), 4096);
        assert!(desc.ends_with('…'));
    }

    #[test]
    fn more_than_25_fields_drops_extras_and_flags_overflow() {
        let fields: Vec<EmbedField> = (0..30)
            .map(|i| EmbedField {
                name: format!("n{i}"),
                value: "v".to_string(),
                inline: false,
            })
            .collect();
        let mut embeds = vec![DiscordEmbed {
            fields,
            ..Default::default()
        }];
        assert!(budget_embeds(&mut embeds));
        assert_eq!(embeds[0].fields.len(), 25);
    }

    #[test]
    fn more_than_10_embeds_drops_extras_and_flags_overflow() {
        let mut embeds: Vec<DiscordEmbed> = (0..15)
            .map(|i| DiscordEmbed {
                title: Some(format!("t{i}")),
                ..Default::default()
            })
            .collect();
        assert!(budget_embeds(&mut embeds));
        assert_eq!(embeds.len(), 10);
    }

    #[test]
    fn total_char_budget_drops_trailing_embeds() {
        let big = || DiscordEmbed {
            description: Some("x".repeat(4000)),
            ..Default::default()
        };
        let mut embeds = vec![big(), big()];
        assert!(budget_embeds(&mut embeds));
        assert_eq!(embeds.len(), 1);
    }

    #[test]
    fn single_embed_with_oversized_fields_is_shrunk_to_fit() {
        // The overflow lives entirely in fields (no description to shave), so
        // the budgeter must drop trailing fields to fit the 6000 cap — else the
        // embed reaches Discord oversized and the whole message 400s.
        let fields: Vec<EmbedField> = (0..25)
            .map(|i| EmbedField {
                name: format!("{i:0<256}"),
                value: "v".repeat(1024),
                inline: false,
            })
            .collect();
        let mut embeds = vec![DiscordEmbed {
            fields,
            ..Default::default()
        }];
        assert!(budget_embeds(&mut embeds));
        assert!(
            embed_char_count(&embeds[0]) <= 6000,
            "single embed must fit the 6000 message-wide cap, got {}",
            embed_char_count(&embeds[0])
        );
    }

    #[test]
    fn single_embed_total_over_6000_trims_description() {
        let mut embeds = vec![DiscordEmbed {
            description: Some("d".repeat(5000)),
            footer: Some(EmbedFooter {
                text: "f".repeat(2000),
                icon_url: None,
            }),
            ..Default::default()
        }];
        assert!(budget_embeds(&mut embeds));
        let total = embeds[0].description.as_ref().unwrap().chars().count()
            + embeds[0].footer.as_ref().unwrap().text.chars().count();
        assert!(total <= 6000, "embed total {total} must fit 6000");
    }

    #[test]
    fn within_limits_is_left_untouched() {
        let mut embeds = vec![DiscordEmbed {
            title: Some("T".to_string()),
            description: Some("body".to_string()),
            ..Default::default()
        }];
        let before = embeds.clone();
        assert!(!budget_embeds(&mut embeds));
        assert_eq!(embeds, before);
    }
}

#[cfg(test)]
mod fence_split_tests {
    use super::*;

    fn fence_count(chunk: &str) -> usize {
        chunk
            .lines()
            .filter(|l| l.trim_start().starts_with("```"))
            .count()
    }

    #[test]
    fn long_code_block_split_keeps_every_chunk_fenced() {
        let body: String = (0..120)
            .map(|i| format!("let value_{i:03} = {i};\n"))
            .collect();
        let message = format!("Here is the file:\n\n```rust\n{body}```\n");
        assert!(message.chars().count() > DISCORD_MAX_MESSAGE_LENGTH);
        let chunks = split_message_for_discord(&message);
        assert!(chunks.len() > 1);
        assert!(
            chunks[1].starts_with("```rust\n"),
            "continuation chunk should reopen the code block: {:?}",
            chunks[1]
        );
        for chunk in &chunks {
            assert!(chunk.chars().count() <= DISCORD_MAX_MESSAGE_LENGTH);
            assert_eq!(
                fence_count(chunk) % 2,
                0,
                "unbalanced fence in chunk: {chunk:?}"
            );
        }
    }
}

// Line-based markdown chunker — splits documents into semantic chunks.
// Splits on markdown headings and paragraph boundaries, respecting
// a max token limit per chunk. Preserves heading context.

use std::rc::Rc;

/// A single chunk of text with metadata.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub index: usize,
    pub content: String,
    pub heading: Option<Rc<str>>,
}

pub fn chunk_markdown(text: &str, max_tokens: usize) -> Vec<Chunk> {
    if text.trim().is_empty() {
        return Vec::new();
    }

    let max_chars = max_tokens * 4;
    let sections = split_on_headings(text);
    let mut chunks = Vec::with_capacity(sections.len());

    for (heading, body) in sections {
        let heading: Option<Rc<str>> = heading.map(Rc::from);
        let full = if let Some(ref h) = heading {
            format!("{h}\n{body}")
        } else {
            body.clone()
        };

        if full.len() <= max_chars || body.trim().is_empty() {
            chunks.push(Chunk {
                index: chunks.len(),
                content: full.trim().to_string(),
                heading: heading.clone(),
            });
        } else {
            // Buffer only body text. A heading belongs with the next paragraph
            // or line group and must never trigger a flush on its own.
            let mut prefix = heading
                .as_deref()
                .map_or_else(String::new, |h| format!("{h}\n"));
            let body_limit = if prefix.len() < max_chars {
                max_chars - prefix.len()
            } else {
                max_chars
            };
            let mut emit = |part: &str| {
                let content = if prefix.is_empty() {
                    part.trim().to_string()
                } else {
                    format!("{prefix}{}", part.trim_end())
                };
                chunks.push(Chunk {
                    index: chunks.len(),
                    content,
                    heading: heading.clone(),
                });
                // Include an oversized heading only on the first part.
                if prefix.len() >= max_chars {
                    prefix.clear();
                }
            };

            let mut current = String::new();
            for para in split_on_blank_lines(&body) {
                if !current.is_empty() && current.len() + para.len() > body_limit {
                    emit(&current);
                    current.clear();
                }
                if para.len() > body_limit {
                    for part in split_on_lines(&para, body_limit) {
                        emit(&part);
                    }
                } else {
                    current.push_str(&para);
                    current.push('\n');
                }
            }
            if !current.is_empty() {
                emit(&current);
            }
        }
    }

    // Filter out empty chunks
    chunks.retain(|c| !c.content.is_empty());

    // Re-index
    for (i, chunk) in chunks.iter_mut().enumerate() {
        chunk.index = i;
    }

    chunks
}

/// Split text into `(heading, body)` sections. Lines inside a fenced code
/// block stay in the body, so a `# comment` in a shell or Python snippet is
/// not taken for a heading.
fn split_on_headings(text: &str) -> Vec<(Option<String>, String)> {
    let mut sections = Vec::new();
    let mut current_heading: Option<String> = None;
    let mut current_body = String::new();
    let mut open_fence: Option<(char, usize)> = None;

    for line in text.lines() {
        if let Some((marker, len)) = code_fence(line) {
            match open_fence {
                None => open_fence = Some((marker, len)),
                Some((open, open_len))
                    if marker == open
                        && len >= open_len
                        && line.trim().trim_start_matches(marker).is_empty() =>
                {
                    open_fence = None;
                }
                Some(_) => {}
            }
        }
        if open_fence.is_none()
            && (line.starts_with("# ") || line.starts_with("## ") || line.starts_with("### "))
        {
            if !current_body.trim().is_empty() || current_heading.is_some() {
                sections.push((current_heading.take(), std::mem::take(&mut current_body)));
            }
            current_heading = Some(line.to_string());
        } else {
            current_body.push_str(line);
            current_body.push('\n');
        }
    }

    if !current_body.trim().is_empty() || current_heading.is_some() {
        sections.push((current_heading, current_body));
    }

    sections
}

/// The fence character and run length when `line` opens or closes a fenced
/// code block (three or more backticks or tildes, indented at most three
/// spaces).
fn code_fence(line: &str) -> Option<(char, usize)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = line.trim_start_matches(' ');
    let marker = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let len = rest.chars().take_while(|c| *c == marker).count();
    (len >= 3).then_some((marker, len))
}

/// Split text on blank lines (paragraph boundaries)
fn split_on_blank_lines(text: &str) -> Vec<String> {
    let mut paragraphs = Vec::new();
    let mut current = String::new();

    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.trim().is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
        } else {
            current.push_str(line);
            current.push('\n');
        }
    }

    if !current.trim().is_empty() {
        paragraphs.push(current);
    }

    paragraphs
}

/// Split text on line boundaries to fit within `max_chars`
fn split_on_lines(text: &str, max_chars: usize) -> Vec<String> {
    let mut chunks = Vec::with_capacity(text.len() / max_chars.max(1) + 1);
    let mut current = String::new();

    for line in text.lines() {
        if current.len() + line.len() + 1 > max_chars && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
        }
        current.push_str(line);
        current.push('\n');
    }

    if !current.is_empty() {
        chunks.push(current);
    }

    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_text() {
        assert!(chunk_markdown("", 512).is_empty());
        assert!(chunk_markdown("   ", 512).is_empty());
    }

    #[test]
    fn single_short_paragraph() {
        let chunks = chunk_markdown("Hello world", 512);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].content, "Hello world");
        assert!(chunks[0].heading.is_none());
    }

    #[test]
    fn heading_sections() {
        let text = "# Title\nSome intro.\n\n## Section A\nContent A.\n\n## Section B\nContent B.";
        let chunks = chunk_markdown(text, 512);
        assert!(chunks.len() >= 3);
        assert!(chunks[0].heading.is_none() || chunks[0].heading.as_deref() == Some("# Title"));
    }

    #[test]
    fn respects_max_tokens() {
        // Build multi-line text (one sentence per line) to exercise line-level splitting
        let long_text: String = (0..200).fold(String::new(), |mut s, i| {
            use std::fmt::Write;
            let _ = writeln!(
                s,
                "This is sentence number {i} with some extra words to fill it up."
            );
            s
        });
        let chunks = chunk_markdown(&long_text, 50); // 50 tokens ≈ 200 chars
        assert!(
            chunks.len() > 1,
            "Expected multiple chunks, got {}",
            chunks.len()
        );
        for chunk in &chunks {
            // Allow some slack (heading re-insertion etc.)
            assert!(
                chunk.content.len() <= 300,
                "Chunk too long: {} chars",
                chunk.content.len()
            );
        }
    }

    #[test]
    fn preserves_heading_in_split_sections() {
        let mut text = String::from("## Big Section\n");
        for i in 0..100 {
            use std::fmt::Write;
            let _ = write!(text, "Line {i} with some content here.\n\n");
        }
        let chunks = chunk_markdown(&text, 50);
        assert!(chunks.len() > 1);
        // All chunks from this section should reference the heading
        for chunk in &chunks {
            if chunk.heading.is_some() {
                assert_eq!(chunk.heading.as_deref(), Some("## Big Section"));
            }
        }
    }

    #[test]
    fn split_datasheet_preserves_empty_sections_and_all_body_lines() {
        let body = format!("start\n\n{}\nend", "value\n".repeat(12));
        let text = format!("# Empty\n## Data\n{body}\n# Last");
        let chunks = chunk_markdown(&text, 8);
        assert_eq!(chunks.first().unwrap().content, "# Empty");
        assert_eq!(chunks.last().unwrap().content, "# Last");
        let mut lines = Vec::new();
        for chunk in &chunks[1..chunks.len() - 1] {
            assert_eq!(chunk.heading.as_deref(), Some("## Data"));
            let content = chunk
                .content
                .strip_prefix("## Data\n")
                .expect("heading must stay with the body");
            assert!(chunk.content.len() <= 32);
            lines.extend(content.lines().filter(|line| !line.is_empty()));
        }
        assert!(
            lines
                .into_iter()
                .eq(body.lines().filter(|line| !line.is_empty()))
        );
    }

    #[test]
    fn split_datasheet_keeps_an_oversized_heading_once() {
        let heading = "## Long heading";
        for budget in [0, 2] {
            let chunks = chunk_markdown(&format!("{heading}\nfirst\nsecond"), budget);
            assert_eq!(chunks.len(), 2);
            assert_eq!(chunks[0].content, format!("{heading}\nfirst"));
            assert_eq!(chunks[1].content, "second");
            assert!(
                chunks
                    .iter()
                    .all(|chunk| chunk.heading.as_deref() == Some(heading))
            );
            assert_eq!(chunk_markdown(heading, budget)[0].content, heading);
        }
    }

    #[test]
    fn indexes_are_sequential() {
        let text = "# A\nContent A\n\n# B\nContent B\n\n# C\nContent C";
        let chunks = chunk_markdown(text, 512);
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.index, i);
        }
    }

    #[test]
    fn chunk_count_reasonable() {
        let text = "Hello world. This is a test document.";
        let chunks = chunk_markdown(text, 512);
        assert_eq!(chunks.len(), 1);
    }

    // ── Edge cases ───────────────────────────────────────────────

    #[test]
    fn headings_only_no_body() {
        let text = "# Title\n## Section A\n## Section B\n### Subsection";
        let chunks = chunk_markdown(text, 512);
        // Should produce chunks for each heading (even with empty bodies)
        assert!(!chunks.is_empty());
    }

    #[test]
    fn deeply_nested_headings_ignored() {
        // #### and deeper are NOT treated as heading splits
        let text = "# Top\nIntro\n#### Deep heading\nDeep content";
        let chunks = chunk_markdown(text, 512);
        // "#### Deep heading" should stay with its parent section
        assert!(!chunks.is_empty());
        let all_content: String = chunks.iter().map(|c| c.content.clone()).collect();
        assert!(all_content.contains("Deep heading"));
        assert!(all_content.contains("Deep content"));
    }

    #[test]
    fn very_long_single_line_no_newlines() {
        // One giant line with no newlines — can't split on lines effectively
        let text = "word ".repeat(5000);
        let chunks = chunk_markdown(&text, 50);
        // Should produce at least 1 chunk without panicking
        assert!(!chunks.is_empty());
    }

    #[test]
    fn only_newlines_and_whitespace() {
        assert!(chunk_markdown("\n\n\n   \n\n", 512).is_empty());
    }

    #[test]
    fn max_tokens_zero() {
        // max_tokens=0 → max_chars=0, should not panic or infinite loop
        let chunks = chunk_markdown("Hello world", 0);
        // Every chunk will exceed 0 chars, so it splits maximally
        assert!(!chunks.is_empty());
    }

    #[test]
    fn max_tokens_one() {
        // max_tokens=1 → max_chars=4, very aggressive splitting
        let text = "Line one\nLine two\nLine three";
        let chunks = chunk_markdown(text, 1);
        assert!(!chunks.is_empty());
    }

    #[test]
    fn unicode_content() {
        let text = "# 日本語\nこんにちは世界\n\n## Émojis\n🦀 Rust is great 🚀";
        let chunks = chunk_markdown(text, 512);
        assert!(!chunks.is_empty());
        let all: String = chunks.iter().map(|c| c.content.clone()).collect();
        assert!(all.contains("こんにちは"));
        assert!(all.contains("🦀"));
    }

    #[test]
    fn fts5_special_chars_in_content() {
        let text = "Content with \"quotes\" and (parentheses) and * asterisks *";
        let chunks = chunk_markdown(text, 512);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].content.contains("\"quotes\""));
    }

    #[test]
    fn multiple_blank_lines_between_paragraphs() {
        let text = "Paragraph one.\n\n\n\n\nParagraph two.\n\n\n\nParagraph three.";
        let chunks = chunk_markdown(text, 512);
        assert_eq!(chunks.len(), 1); // All fits in one chunk
        assert!(chunks[0].content.contains("Paragraph one"));
        assert!(chunks[0].content.contains("Paragraph three"));
    }

    #[test]
    fn heading_at_end_of_text() {
        let text = "Some content\n# Trailing Heading";
        let chunks = chunk_markdown(text, 512);
        assert!(!chunks.is_empty());
    }

    #[test]
    fn single_heading_no_content() {
        let text = "# Just a heading";
        let chunks = chunk_markdown(text, 512);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].heading.as_deref(), Some("# Just a heading"));
    }

    #[test]
    fn no_content_loss() {
        let text = "# A\nContent A line 1\nContent A line 2\n\n## B\nContent B\n\n## C\nContent C";
        let chunks = chunk_markdown(text, 512);
        let reassembled: String = chunks.iter().fold(String::new(), |mut s, c| {
            use std::fmt::Write;
            let _ = writeln!(s, "{}", c.content);
            s
        });
        // All original content words should appear
        for word in ["Content", "line", "1", "2"] {
            assert!(
                reassembled.contains(word),
                "Missing word '{word}' in reassembled chunks"
            );
        }
    }

    #[test]
    fn comment_lines_inside_a_code_fence_are_not_headings() {
        let text = "## Flashing\nRun:\n\n```bash\n# erase first\nst-flash erase\n## then write\nst-flash write fw.bin 0x8000000\n```\n\n~~~python\n# blink\nled.on()\n~~~\nDone.\n";
        let chunks = chunk_markdown(text, 512);
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        assert_eq!(chunks[0].heading.as_deref(), Some("## Flashing"));
        assert!(
            chunks[0]
                .content
                .contains("```bash\n# erase first\nst-flash erase\n## then write\n")
        );
        assert!(
            chunks[0]
                .content
                .contains("~~~python\n# blink\nled.on()\n~~~\nDone.")
        );
    }

    #[test]
    fn a_heading_after_a_closed_fence_still_splits() {
        let text = "## A\n```\n# not a heading\n```\n## B\nbody b\n";
        let chunks = chunk_markdown(text, 512);
        let headings: Vec<_> = chunks.iter().map(|c| c.heading.as_deref()).collect();
        assert_eq!(headings, vec![Some("## A"), Some("## B")]);
    }
}

//! RAG pipeline for hardware datasheet retrieval.
//!
//! **Deprecated**: Use [`crate::document_rag::DocumentRag`] instead.
//! `DocumentRag` uses a disposable local full-text index. This module
//! retains the previous keyword matcher for backward compatibility.

use crate::chunker;
use std::collections::HashMap;
use std::path::Path;

/// A chunk of datasheet content with board metadata.
#[derive(Debug, Clone)]
pub struct DatasheetChunk {
    /// Board this chunk applies to (e.g. "nucleo-f401re", "rpi-gpio"), or None for generic.
    pub board: Option<String>,
    /// Source file path (for debugging).
    pub source: String,
    /// Chunk content.
    pub content: String,
}

/// Pin alias: human-readable name → pin number (e.g. "red_led" → 13).
pub type PinAliases = HashMap<String, u32>;

/// Parse pin aliases from markdown. Looks for:
/// - `## Pin Aliases` section with `alias: pin` lines
/// - Markdown table `| alias | pin |`
pub fn parse_pin_aliases(content: &str) -> PinAliases {
    let mut aliases = PinAliases::new();

    let section_markers = ["## pin aliases", "## pin alias", "## pins"];
    let Some(section) = section_markers.into_iter().find_map(|marker| {
        let mut lines = content.lines();
        lines
            .any(|line| {
                let line = line.trim();
                line.starts_with("## ") && line.to_lowercase() == marker
            })
            .then_some(lines)
    }) else {
        return aliases;
    };

    // Parse "alias: pin" or "alias = pin" lines
    for line in section.take_while(|line| !line.trim_start().starts_with("## ")) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Table row: | red_led | 13 | (skip header | alias | pin | and separator |---|)
        if line.starts_with('|') {
            let parts: Vec<&str> = line.split('|').map(|s| s.trim()).collect();
            if parts.len() >= 3 {
                let alias = parts[1].trim().to_lowercase().replace(' ', "_");
                let pin_str = parts[2].trim();
                // Skip header row and separator (|---|)
                if alias.eq("alias")
                    || alias.eq("pin")
                    || pin_str.eq("pin")
                    || alias.contains("---")
                    || pin_str.contains("---")
                {
                    continue;
                }
                if let Ok(pin) = pin_str.parse::<u32>()
                    && !alias.is_empty()
                {
                    aliases.insert(alias, pin);
                }
            }
            continue;
        }
        // Key: value
        if let Some((k, v)) = line.split_once(':').or_else(|| line.split_once('=')) {
            let alias = k.trim().to_lowercase().replace(' ', "_");
            if let Ok(pin) = v.trim().parse::<u32>()
                && !alias.is_empty()
            {
                aliases.insert(alias, pin);
            }
        }
    }

    aliases
}

fn collect_md_txt_paths(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_md_txt_paths(&path, out);
        } else if path.is_file() {
            let ext = path.extension().and_then(|e| e.to_str());
            if ext == Some("md") || ext == Some("txt") {
                out.push(path);
            }
        }
    }
}

/// Hardware RAG index — loads and retrieves datasheet chunks.
///
/// **Deprecated**: Use [`crate::document_rag::DocumentRag`] instead.
#[deprecated(
    since = "0.9.1",
    note = "use DocumentRag from document_rag module instead"
)]
pub struct HardwareRag {
    chunks: Vec<DatasheetChunk>,
    /// Per-board pin aliases (board -> alias -> pin).
    pin_aliases: HashMap<String, PinAliases>,
}

#[expect(
    deprecated,
    reason = "HardwareRag impl methods reference deprecated struct fields"
)]
impl HardwareRag {
    /// Load datasheets from a directory. Expects .md and .txt files.
    /// Filename (without extension) is used as board tag.
    /// Supports `## Pin Aliases` section for explicit alias→pin mapping.
    /// For duplicate aliases on the same board, the last file in sorted path order wins.
    #[deprecated(since = "0.9.1", note = "use DocumentRag::load_documents instead")]
    pub fn load(workspace_dir: &Path, datasheet_dir: &str) -> anyhow::Result<Self> {
        let base = workspace_dir.join(datasheet_dir);
        if !base.exists() || !base.is_dir() {
            return Ok(Self {
                chunks: Vec::new(),
                pin_aliases: HashMap::new(),
            });
        }

        let mut paths: Vec<std::path::PathBuf> = Vec::new();
        collect_md_txt_paths(&base, &mut paths);
        paths.sort();

        let mut chunks = Vec::new();
        let mut pin_aliases: HashMap<String, PinAliases> = HashMap::new();
        let max_tokens = 512;

        for path in paths {
            let content = std::fs::read_to_string(&path).unwrap_or_default();

            if content.trim().is_empty() {
                continue;
            }

            let board = infer_board_from_path(&path, &base);
            let source = path
                .strip_prefix(workspace_dir)
                .unwrap_or(&path)
                .display()
                .to_string();

            // Parse pin aliases from full content
            let aliases = parse_pin_aliases(&content);
            if let Some(ref b) = board
                && !aliases.is_empty()
            {
                pin_aliases.entry(b.clone()).or_default().extend(aliases);
            }

            for chunk in chunker::chunk_markdown(&content, max_tokens) {
                chunks.push(DatasheetChunk {
                    board: board.clone(),
                    source: source.clone(),
                    content: chunk.content,
                });
            }
        }

        Ok(Self {
            chunks,
            pin_aliases,
        })
    }

    /// Get pin aliases for a board (e.g. "red_led" -> 13).
    #[deprecated(
        since = "0.9.1",
        note = "use DocumentRag::pin_aliases_for_board instead"
    )]
    pub fn pin_aliases_for_board(&self, board: &str) -> Option<&PinAliases> {
        self.pin_aliases.get(board)
    }

    /// Build pin-alias context for query. When user says "red led", inject "red_led: 13" for matching boards.
    #[deprecated(since = "0.9.1", note = "use DocumentRag::pin_alias_context instead")]
    pub fn pin_alias_context(&self, query: &str, boards: &[String]) -> String {
        pin_alias_context(&self.pin_aliases, query, boards)
    }

    /// Retrieve chunks relevant to the query and boards.
    /// Uses keyword matching and board filter. Pin-alias context is built separately via `pin_alias_context`.
    #[deprecated(since = "0.9.1", note = "use DocumentRag::retrieve instead")]
    pub fn retrieve(&self, query: &str, boards: &[String], limit: usize) -> Vec<&DatasheetChunk> {
        if self.chunks.is_empty() || limit == 0 {
            return Vec::new();
        }

        let query_lower = query.to_lowercase();
        let query_terms: Vec<&str> = query_lower
            .split_whitespace()
            .filter(|w| w.len() > 2)
            .collect();

        let mut scored: Vec<(&DatasheetChunk, f32)> = Vec::new();
        for chunk in &self.chunks {
            let content_lower = chunk.content.to_lowercase();
            let mut score = 0.0f32;

            for term in &query_terms {
                if content_lower.contains(term) {
                    score += 1.0;
                }
            }

            if score > 0.0 {
                let board_match = chunk.board.as_ref().is_some_and(|b| boards.contains(b));
                if board_match {
                    score += 2.0;
                }
                scored.push((chunk, score));
            }
        }

        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored.truncate(limit);
        scored.into_iter().map(|(c, _)| c).collect()
    }

    /// Number of indexed chunks.
    #[deprecated(since = "0.9.1", note = "use DocumentRag::len instead")]
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// True if no chunks are indexed.
    #[deprecated(since = "0.9.1", note = "use DocumentRag::is_empty instead")]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }
}

pub(crate) fn pin_alias_context(
    pin_aliases: &HashMap<String, PinAliases>,
    query: &str,
    boards: &[String],
) -> String {
    let query_lower = query.to_lowercase();
    let query_words: Vec<&str> = query_lower
        .split_whitespace()
        .filter(|w| w.len() > 1)
        .collect();

    let mut lines = Vec::new();
    for board in boards {
        if let Some(aliases) = pin_aliases.get(board) {
            for (alias, pin) in aliases {
                let alias_words: Vec<&str> = alias.split('_').collect();
                let matches = query_words.iter().any(|qw| alias_words.contains(qw))
                    || query_lower.contains(&alias.replace('_', " "));
                if matches {
                    lines.push(format!("{board}: {alias} = pin {pin}"));
                }
            }
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("[Pin aliases for query]\n{}\n\n", lines.join("\n"))
}

/// Infer board tag from file path. `nucleo-f401re.md` → Some("nucleo-f401re").
pub fn infer_board_from_path(path: &Path, base: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let stem = path.file_stem()?.to_str()?;

    if stem == "generic" || stem.starts_with("generic_") {
        return None;
    }
    if rel
        .parent()
        .is_some_and(|parent| parent.iter().any(|component| component == "_generic"))
    {
        return None;
    }

    Some(stem.to_string())
}

#[cfg(test)]
#[expect(deprecated, reason = "tests exercise the deprecated HardwareRag API")]
mod tests {
    use super::*;

    #[test]
    pub fn parse_pin_aliases_key_value() {
        let md = r#"## Pins
fallback: 1
## Pin Aliases
red_led: 13
builtin_led: 13
### User LEDs
user_led = 5
## GPIO
gpio: 6"#;
        let a = parse_pin_aliases(md);
        assert_eq!(a.get("red_led"), Some(&13));
        assert_eq!(a.get("builtin_led"), Some(&13));
        assert_eq!(a.get("user_led"), Some(&5));
        assert_eq!(a.len(), 3);
    }

    #[test]
    pub fn parse_pin_aliases_table() {
        let md = r#"  ## PIN ALIASES
| alias | pin |
|-------|-----|
| red_led | 13 |
| builtin_led | 13 |"#;
        let a = parse_pin_aliases(md);
        assert_eq!(a.get("red_led"), Some(&13));
        assert_eq!(a.get("builtin_led"), Some(&13));
    }

    #[test]
    pub fn parse_pin_aliases_empty() {
        let a = parse_pin_aliases("No aliases here");
        assert!(a.is_empty());
    }

    #[test]
    fn parse_pin_aliases_after_unicode() {
        for prefix in ["K", "İ", "ẞ"] {
            let md = format!("{}\n## Pin Aliases\nred_led: 13", prefix.repeat(20));
            assert_eq!(parse_pin_aliases(&md).get("red_led"), Some(&13), "{prefix}");
        }
    }

    #[test]
    fn parse_pin_aliases_requires_exact_heading() {
        for line in ["See ## pins for details.", "## Pin Aliases Notes"] {
            let md = format!("{line}\nred_led: 13");
            assert!(parse_pin_aliases(&md).is_empty(), "{line}");
        }
    }

    #[test]
    pub fn infer_board_from_path_nucleo() {
        let base = std::path::Path::new("/base");
        let path = std::path::Path::new("/base/nucleo-f401re.md");
        assert_eq!(
            infer_board_from_path(path, base),
            Some("nucleo-f401re".into())
        );
    }

    #[test]
    fn infer_board_generic_none() {
        let base = std::path::Path::new("/base");
        let path = std::path::Path::new("/base/generic.md");
        assert_eq!(infer_board_from_path(path, base), None);
    }

    #[test]
    fn hardware_rag_load_and_retrieve() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("datasheets");
        std::fs::create_dir_all(&base).unwrap();
        let content = r#"# Test Board
## Pin Aliases
red_led: 13
## GPIO
Pin 13: LED
"#;
        std::fs::write(base.join("test-board.md"), content).unwrap();

        let rag = HardwareRag::load(tmp.path(), "datasheets").unwrap();
        assert!(!rag.is_empty());
        let boards = vec!["test-board".to_string()];
        let chunks = rag.retrieve("led", &boards, 5);
        assert!(!chunks.is_empty());
        let ctx = rag.pin_alias_context("red led", &boards);
        assert!(ctx.contains("13"));
    }

    #[test]
    fn hardware_rag_merges_board_pin_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("datasheets");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("test-board.txt"),
            "## Pins\nbuiltin_led: 2\nshared_led: 5",
        )
        .unwrap();
        std::fs::write(
            dir.join("test-board.md"),
            "## Pin Alias\nred_led: 13\nshared_led: 3",
        )
        .unwrap();

        let rag = HardwareRag::load(tmp.path(), "datasheets").unwrap();
        let aliases = rag.pin_aliases_for_board("test-board").unwrap();
        assert_eq!(aliases.get("red_led"), Some(&13));
        assert_eq!(aliases.get("builtin_led"), Some(&2));
        assert_eq!(aliases.get("shared_led"), Some(&5));
    }

    #[test]
    fn split_datasheet_top_two_results_include_body_text() {
        let tmp = tempfile::tempdir().unwrap();
        let text = format!(
            "## Calibration\n{}",
            "Calibration reference data\n".repeat(100)
        );
        std::fs::write(tmp.path().join("board.md"), text).unwrap();
        let rag = HardwareRag::load(tmp.path(), ".").unwrap();
        let hits = rag.retrieve("Calibration", &["board".into()], 2);
        assert_eq!(hits.len(), 2);
        for hit in hits {
            assert!(
                hit.content.contains("reference data"),
                "heading-only hit: {}",
                hit.content
            );
        }
    }

    #[test]
    fn hardware_rag_load_empty_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("empty_ds");
        std::fs::create_dir_all(&base).unwrap();
        let rag = HardwareRag::load(tmp.path(), "empty_ds").unwrap();
        assert!(rag.is_empty());
    }
}

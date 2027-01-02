//! Local, disposable full-text retrieval for operator-configured datasheets.
//!
//! The files are authoritative. The index belongs to this instance and never
//! opens an agent memory backend or calls an embedding provider.

use crate::chunker;
use crate::rag::infer_board_from_path;
use anyhow::Context;
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub use crate::rag::{PinAliases, parse_pin_aliases};

/// A matched datasheet chunk and its provenance.
#[derive(Debug)]
pub struct DocumentMatch {
    /// Source path relative to the datasheet directory, plus chunk ordinal.
    pub key: String,
    /// `None` for generic datasheets.
    pub board: Option<String>,
    pub content: String,
}

/// A rebuildable in-memory FTS5 index scoped to one datasheet directory.
#[derive(Default)]
pub struct DocumentRag {
    index: Option<DocumentIndex>,
}

struct DocumentIndex {
    conn: Connection,
    pin_aliases: HashMap<String, PinAliases>,
}

impl DocumentRag {
    pub fn new() -> Self {
        Self::default()
    }

    /// Rebuild from `.md` and `.txt` files. Missing directories are empty, and
    /// a failed rebuild leaves the index empty rather than serving stale pin data.
    /// Symlinks found inside the directory are not followed.
    pub fn load_documents(&mut self, dir: &Path) -> anyhow::Result<usize> {
        self.index = None;
        let mut paths = Vec::new();
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e).context("open datasheet directory"),
        };
        collect_md_txt_paths(entries, &mut paths)?;
        if paths.is_empty() {
            return Ok(0);
        }
        // For duplicate aliases on a board, the last file in path order wins.
        paths.sort();

        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "PRAGMA temp_store = MEMORY;
             CREATE VIRTUAL TABLE datasheets USING fts5(content, chunk_key UNINDEXED, board UNINDEXED);",
        )?;
        let mut pin_aliases: HashMap<String, PinAliases> = HashMap::new();
        let mut chunk_count = 0;
        let tx = conn.transaction()?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO datasheets (content, chunk_key, board) VALUES (?1, ?2, ?3)",
            )?;
            for path in paths {
                let content = std::fs::read_to_string(&path).context("read datasheet")?;
                if content.trim().is_empty() {
                    continue;
                }

                let board = infer_board_from_path(&path, dir);
                if let Some(board) = &board {
                    let aliases = parse_pin_aliases(&content);
                    if !aliases.is_empty() {
                        pin_aliases
                            .entry(board.clone())
                            .or_default()
                            .extend(aliases);
                    }
                }

                let source = path
                    .strip_prefix(dir)?
                    .iter()
                    .map(|component| component.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                for chunk in chunker::chunk_markdown(&content, 512) {
                    // FTS rowids distinguish even paths that render identically.
                    let key = format!("{source}:{}", chunk.index);
                    insert.execute(params![chunk.content, key, board])?;
                    chunk_count += 1;
                }
            }
        }
        tx.commit()?;
        self.index = Some(DocumentIndex { conn, pin_aliases });
        Ok(chunk_count)
    }

    /// Search the configured boards plus generic sheets, or all sheets when
    /// `boards` is empty. Scope is applied before the BM25 candidate limit.
    pub fn retrieve(
        &self,
        query: &str,
        boards: &[String],
        limit: usize,
    ) -> anyhow::Result<Vec<DocumentMatch>> {
        let Some(index) = &self.index else {
            return Ok(Vec::new());
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let query = datasheet_match_query(query);
        if query.is_empty() {
            return Ok(Vec::new());
        }

        let scope = (!boards.is_empty())
            .then(|| serde_json::to_string(boards))
            .transpose()?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut search = index.conn.prepare_cached(
            "SELECT chunk_key, board, content FROM datasheets
             WHERE datasheets MATCH ?1
               AND (?2 IS NULL OR board IS NULL OR board IN (SELECT value FROM json_each(?2)))
             ORDER BY rank, board IS NULL, rowid LIMIT ?3",
        )?;
        let rows = search.query_map(params![query, scope, limit], |row| {
            Ok(DocumentMatch {
                key: row.get(0)?,
                board: row.get(1)?,
                content: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn pin_aliases_for_board(&self, board: &str) -> Option<&PinAliases> {
        self.index.as_ref()?.pin_aliases.get(board)
    }

    /// Build pin-alias context for a query over the configured boards.
    pub fn pin_alias_context(&self, query: &str, boards: &[String]) -> String {
        self.index.as_ref().map_or_else(String::new, |index| {
            crate::rag::pin_alias_context(&index.pin_aliases, query, boards)
        })
    }
}

fn datasheet_match_query(query: &str) -> String {
    // Bound the number of distinct terms sent to FTS5, and treat input as
    // literal text, not MATCH syntax. Datasheet search does not use recall's
    // wildcard syntax or time-only semantics.
    const MAX_TERMS: usize = 64;
    let mut seen = std::collections::HashSet::new();
    query
        .split_whitespace()
        .filter(|term| term.chars().any(char::is_alphanumeric))
        .filter(|term| seen.insert(term.to_ascii_lowercase()))
        .take(MAX_TERMS)
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn collect_md_txt_paths(entries: std::fs::ReadDir, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_md_txt_paths(std::fs::read_dir(path)?, out)?;
        } else if file_type.is_file()
            && matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("md" | "txt")
            )
        {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{Memory, MemoryCategory};
    use async_trait::async_trait;
    use std::fs;
    use std::sync::{Arc, Mutex};
    use zeroclaw_api::embedding::EmbeddingProvider;
    use zeroclaw_config::schema::SearchMode;

    #[tokio::test]
    async fn unscoped_retrieval_cannot_read_or_write_agent_memory_or_call_its_embedder() {
        #[derive(Default)]
        struct RecordingEmbedder(Mutex<Vec<String>>);

        #[async_trait]
        impl EmbeddingProvider for RecordingEmbedder {
            fn name(&self) -> &str {
                "recording"
            }

            fn dimensions(&self) -> usize {
                2
            }

            async fn embed(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
                self.0
                    .lock()
                    .unwrap()
                    .extend(texts.iter().map(ToString::to_string));
                Ok(vec![vec![1.0, 0.0]; texts.len()])
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("datasheets");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("uno.md"), "Uno: indicator uses GPIO 13.").unwrap();
        fs::write(dir.join("pico.txt"), "Pico: indicator uses GPIO 25.").unwrap();
        fs::write(dir.join("secrets.json"), "GPIO: skip non-datasheet files").unwrap();

        let embedder = Arc::new(RecordingEmbedder::default());
        let memory = crate::sqlite::SqliteMemory::with_embedder(
            "test",
            tmp.path(),
            embedder.clone(),
            0.7,
            0.3,
            10_000,
            None,
            SearchMode::Hybrid,
        )
        .unwrap();
        let memory_text = "GPIO is the name of my workshop notebook.";
        memory
            .store("uno.md:0", memory_text, MemoryCategory::Core, None)
            .await
            .unwrap();
        assert_eq!(*embedder.0.lock().unwrap(), [memory_text]);
        embedder.0.lock().unwrap().clear();

        // The same host has an active embedder and a matching ordinary memory,
        // even with a key equal to a document chunk key. Neither is injectable
        // into the document index.
        let mut rag = DocumentRag::new();
        assert_eq!(rag.load_documents(&dir).unwrap(), 2);
        let results = rag.retrieve("GPIO", &[], 10).unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .any(|hit| hit.board.as_deref() == Some("uno"))
        );
        assert!(
            results
                .iter()
                .any(|hit| hit.board.as_deref() == Some("pico"))
        );
        assert!(results.iter().all(|hit| hit.content != memory_text));
        assert!(embedder.0.lock().unwrap().is_empty());
        let recalled = memory.recall("GPIO", 10, None, None, None).await.unwrap();
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].content, memory_text);
    }

    #[test]
    fn scoped_reload_preserves_same_board_and_generic_files_and_removes_stale_chunks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir_all(dir.join("manuals")).unwrap();
        fs::create_dir_all(dir.join("notes")).unwrap();
        fs::create_dir_all(dir.join("_generic/power")).unwrap();
        let manual = dir.join("manuals/board.md");
        let notes = dir.join("notes/board.md");
        fs::write(&manual, "## wiring\nUse the main connector.\n## Pin Aliases\nold_led: 13\n## Old wiring\nUse obsoletepin.").unwrap();
        fs::write(&notes, "Wiring for the debug port.").unwrap();
        fs::write(dir.join("generic.md"), "Wiring for common ground.").unwrap();
        fs::write(
            dir.join("_generic/power/supply.txt"),
            "Wiring for the power supply.",
        )
        .unwrap();
        fs::write(dir.join("other-board.md"), "Wiring wiring wiring.").unwrap();

        let boards = ["board".to_string()];
        let mut rag = DocumentRag::new();
        assert_eq!(rag.load_documents(dir).unwrap(), 7);
        let results = rag.retrieve("wiring", &boards, 10).unwrap();
        for key in [
            "manuals/board.md:0",
            "manuals/board.md:2",
            "notes/board.md:0",
            "generic.md:0",
            "_generic/power/supply.txt:0",
        ] {
            assert!(
                results.iter().any(|hit| hit.key == key),
                "missing {key}: {results:?}"
            );
        }
        assert_eq!(results.len(), 5, "other-board should be excluded");
        let limited = rag.retrieve("wiring", &boards, 1).unwrap();
        assert_eq!(limited.len(), 1);
        assert_ne!(limited[0].board.as_deref(), Some("other-board"));
        assert!(rag.pin_alias_context("old led", &boards).contains("pin 13"));

        fs::write(&manual, "New wiring uses a keyed connector.").unwrap();
        fs::rename(&notes, dir.join("notes/board.txt")).unwrap();
        fs::remove_file(dir.join("generic.md")).unwrap();
        assert_eq!(rag.load_documents(dir).unwrap(), 4);
        assert!(rag.retrieve("obsoletepin", &boards, 10).unwrap().is_empty());
        assert!(rag.pin_aliases_for_board("board").is_none());
        assert!(rag.pin_alias_context("old led", &boards).is_empty());
        let mut keys: Vec<_> = rag
            .retrieve("wiring", &boards, 10)
            .unwrap()
            .into_iter()
            .map(|hit| hit.key)
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "_generic/power/supply.txt:0",
                "manuals/board.md:0",
                "notes/board.txt:0"
            ]
        );

        assert_eq!(rag.load_documents(&dir.join("missing")).unwrap(), 0);
        assert!(rag.retrieve("wiring", &[], 10).unwrap().is_empty());
    }

    #[test]
    fn failed_reload_drops_the_previous_index() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("board.md");
        fs::write(&path, "Active wiring").unwrap();
        let mut rag = DocumentRag::new();
        assert_eq!(rag.load_documents(tmp.path()).unwrap(), 1);

        fs::write(&path, [0xff]).unwrap();
        assert!(rag.load_documents(tmp.path()).is_err());
        assert!(rag.retrieve("wiring", &[], 10).unwrap().is_empty());
    }

    #[test]
    fn query_syntax_is_not_interpreted_as_fts_operators() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("board.md"), "Wiring for the debug port.").unwrap();
        let mut rag = DocumentRag::new();
        rag.load_documents(tmp.path()).unwrap();
        assert_eq!(rag.retrieve("(\"debug\") (", &[], 1).unwrap().len(), 1);
        assert!(rag.retrieve("*", &[], 10).unwrap().is_empty());
        assert!(rag.retrieve("debug", &[], 0).unwrap().is_empty());

        let long_query = (0..2_000).map(|n| format!("term{n} ")).collect::<String>();
        assert!(rag.retrieve(&long_query, &[], 1).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn does_not_index_symlinked_files_or_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let outside_file = external.path().join("board.md");
        fs::write(&outside_file, "Outside wiring").unwrap();
        std::os::unix::fs::symlink(outside_file, tmp.path().join("board.md")).unwrap();
        std::os::unix::fs::symlink(external.path(), tmp.path().join("subdir")).unwrap();
        let mut rag = DocumentRag::new();
        assert_eq!(rag.load_documents(tmp.path()).unwrap(), 0);
    }
}

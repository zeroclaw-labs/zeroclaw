use super::traits::{Memory, MemoryCategory, MemoryEntry, is_recent_recall_query};
use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, Local, NaiveDate};
use std::path::{Path, PathBuf};
use tokio::fs;

const CONTINUATION_INDENT: &str = "  ";

#[derive(Clone, Copy)]
enum MarkdownEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}

impl MarkdownEncoding {
    fn detect(bytes: &[u8]) -> Self {
        if bytes.starts_with(&[0xFF, 0xFE]) {
            Self::Utf16Le
        } else if bytes.starts_with(&[0xFE, 0xFF]) {
            Self::Utf16Be
        } else {
            Self::Utf8
        }
    }

    fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Utf8 => text.as_bytes().to_vec(),
            Self::Utf16Le => text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            Self::Utf16Be => text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        }
    }

    fn decode(self, bytes: &[u8]) -> anyhow::Result<String> {
        Ok(match self {
            Self::Utf8 => {
                let text = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
                String::from_utf8(text.to_vec())?
            }
            Self::Utf16Le => decode_utf16(&bytes[2..], true)?,
            Self::Utf16Be => decode_utf16(&bytes[2..], false)?,
        })
    }
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> anyhow::Result<String> {
    if !bytes.len().is_multiple_of(2) {
        anyhow::bail!("UTF-16 markdown file has an odd byte length");
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| {
            if little_endian {
                u16::from_le_bytes(*chunk)
            } else {
                u16::from_be_bytes(*chunk)
            }
        })
        .collect();
    Ok(String::from_utf16(&units)?)
}

fn decode_markdown_bytes(bytes: &[u8]) -> anyhow::Result<String> {
    MarkdownEncoding::detect(bytes).decode(bytes)
}

fn detect_handle_encoding(file: &mut std::fs::File) -> std::io::Result<MarkdownEncoding> {
    use std::io::{Read, Seek, SeekFrom};

    file.seek(SeekFrom::Start(0))?;
    let mut bom = [0; 2];
    let mut read = 0;
    while read < bom.len() {
        match file.read(&mut bom[read..])? {
            0 => break,
            n => read += n,
        }
    }
    Ok(MarkdownEncoding::detect(&bom[..read]))
}

fn entry_in_window(
    timestamp: &str,
    since: Option<&DateTime<FixedOffset>>,
    until: Option<&DateTime<FixedOffset>>,
) -> bool {
    if let Ok(ts) = DateTime::parse_from_rfc3339(timestamp) {
        if let Some(s) = since
            && ts < *s
        {
            return false;
        }
        if let Some(u) = until
            && ts > *u
        {
            return false;
        }
        return true;
    }
    if let Some(date) = daily_note_date(timestamp) {
        if let Some(s) = since
            && date < s.date_naive()
        {
            return false;
        }
        if let Some(u) = until
            && date > u.date_naive()
        {
            return false;
        }
        return true;
    }
    // Non-date stems (e.g. MEMORY.md) are evergreen; never window-filtered.
    true
}

/// The date of a daily note from its file stem, which is also the timestamp
/// this backend returns for the note's entries. Daily notes can have a
/// suffix, such as `2026-01-02-0800` or `2026-01-02_notes`. Other stems
/// (`MEMORY`) have no date.
pub(crate) fn daily_note_date(stem: &str) -> Option<NaiveDate> {
    let (date, suffix) = NaiveDate::parse_and_remainder(stem, "%Y-%m-%d").ok()?;
    (suffix.is_empty() || suffix.starts_with(['-', '_'])).then_some(date)
}

pub struct MarkdownMemory {
    alias: String,
    workspace_dir: PathBuf,
}

impl MarkdownMemory {
    pub fn new(alias: &str, workspace_dir: &Path) -> Self {
        Self {
            alias: alias.to_string(),
            workspace_dir: workspace_dir.to_path_buf(),
        }
    }

    fn memory_dir(&self) -> PathBuf {
        self.workspace_dir.join("memory")
    }

    fn core_path(&self) -> PathBuf {
        self.workspace_dir.join("MEMORY.md")
    }

    fn daily_path(&self) -> PathBuf {
        let date = Local::now().format("%Y-%m-%d").to_string();
        self.memory_dir().join(format!("{date}.md"))
    }

    async fn ensure_dirs(&self) -> anyhow::Result<()> {
        fs::create_dir_all(self.memory_dir()).await?;
        Ok(())
    }

    async fn append_to_file(&self, path: &Path, content: &str) -> anyhow::Result<()> {
        self.ensure_dirs().await?;

        let row = format!("\n{content}\n");
        let header = if path == self.core_path() {
            "# Long-Term Memory\n\n".to_string()
        } else {
            let date = Local::now().format("%Y-%m-%d").to_string();
            format!("# Daily Log — {date}\n\n")
        };
        let first_write = format!("{header}{content}\n");
        let path = path.to_path_buf();

        // Never read-modify-write: another handle or process can add a row, or
        // be mid-truncate, between our read and our write. One `write_all` on an
        // append handle lets the kernel place the row at the current end. The
        // encoding probe reads only the BOM; existing contents are never copied
        // or rewritten.
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            use std::fs::OpenOptions;
            use std::io::Write;

            match OpenOptions::new().read(true).append(true).open(&path) {
                Ok(mut file) => {
                    let encoding = detect_handle_encoding(&mut file)?;
                    return file.write_all(&encoding.encode(&row));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            // `create_new` so exactly one creator wins and the file gets created
            // with content on this attempt; the loser falls back to append below.
            // Known limitation: the winner's `create_new` and its `write_all` are
            // two separate syscalls, so a loser can append its row in between and
            // land before the header. Cosmetic only — `parse_entries_from_file`
            // below drops every line starting with `#` regardless of position, so
            // no row is lost and no entry is misread.
            match OpenOptions::new().create_new(true).append(true).open(&path) {
                Ok(mut file) => file.write_all(first_write.as_bytes()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let mut file = OpenOptions::new().read(true).append(true).open(&path)?;
                    let encoding = detect_handle_encoding(&mut file)?;
                    file.write_all(&encoding.encode(&row))
                }
                Err(e) => Err(e),
            }
        })
        .await??;
        Ok(())
    }

    fn parse_entries_from_file(
        path: &Path,
        content: &str,
        category: &MemoryCategory,
    ) -> Vec<MemoryEntry> {
        let filename = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");

        let mut lines = content.lines().peekable();
        std::iter::from_fn(|| {
            let line = lines.by_ref().find(|line| {
                let trimmed = line.trim_start();
                !trimmed.is_empty() && !trimmed.starts_with('#')
            })?;
            // Only top-level keyed bullets use the continuation format. Older
            // indented bullets are still read as separate entries.
            if let Some(row) = line.strip_prefix("- ")
                && row.starts_with("**")
                && row.contains("**: ")
                && lines
                    .peek()
                    .is_some_and(|next| next.starts_with(CONTINUATION_INDENT))
            {
                let mut note = row.to_owned();
                while let Some(continuation) = lines
                    .peek()
                    .and_then(|next| next.strip_prefix(CONTINUATION_INDENT))
                {
                    note.push('\n');
                    note.push_str(continuation);
                    lines.next();
                }
                return Some(note);
            }
            let trimmed = line.trim();
            Some(trimmed.strip_prefix("- ").unwrap_or(trimmed).to_owned())
        })
        .enumerate()
        .map(|(i, content)| MemoryEntry {
            principal_id: None,
            id: format!("{filename}:{i}"),
            key: format!("{filename}:{i}"),
            content,
            category: category.clone(),
            timestamp: filename.to_string(),
            session_id: None,
            score: None,
            namespace: "default".into(),
            importance: None,
            superseded_by: None,
            kind: None,
            pinned: false,
            tenant_id: None,
            agent_alias: None,
            agent_id: None,
        })
        .collect()
    }

    async fn read_entries(
        &self,
        category: Option<&MemoryCategory>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let mut entries = Vec::new();

        // The file determines the category. An unrelated log may not be readable.
        let core_path = self.core_path();
        if matches!(category, None | Some(MemoryCategory::Core)) && core_path.exists() {
            let bytes = fs::read(&core_path).await?;
            let content = decode_markdown_bytes(&bytes)?;
            entries.extend(Self::parse_entries_from_file(
                &core_path,
                &content,
                &MemoryCategory::Core,
            ));
        }

        // Read daily logs
        let mem_dir = self.memory_dir();
        if matches!(category, None | Some(MemoryCategory::Daily)) && mem_dir.exists() {
            let mut dir = fs::read_dir(&mem_dir).await?;
            while let Some(entry) = dir.next_entry().await? {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("md") {
                    let bytes = fs::read(&path).await?;
                    let content = decode_markdown_bytes(&bytes)?;
                    entries.extend(Self::parse_entries_from_file(
                        &path,
                        &content,
                        &MemoryCategory::Daily,
                    ));
                }
            }
        }

        entries.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        Ok(entries)
    }
}

#[async_trait]
impl Memory for MarkdownMemory {
    fn name(&self) -> &str {
        "markdown"
    }

    async fn store(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        _session_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut lines = content.split('\n');
        let first_line = lines.next().unwrap_or_default();
        let mut entry = format!("- **{key}**: {first_line}");
        for line in lines {
            entry.push('\n');
            entry.push_str(CONTINUATION_INDENT);
            entry.push_str(line);
        }
        let path = match category {
            MemoryCategory::Core => self.core_path(),
            _ => self.daily_path(),
        };
        self.append_to_file(&path, &entry).await
    }

    async fn recall(
        &self,
        query: &str,
        limit: usize,
        _session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        let since_dt = since
            .map(chrono::DateTime::parse_from_rfc3339)
            .transpose()
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"field": "since", "error": format!("{}", e)})
                        ),
                    "recall window bound rejected"
                );
                anyhow::Error::msg(format!("invalid 'since' date (expected RFC 3339): {e}"))
            })?;
        let until_dt = until
            .map(chrono::DateTime::parse_from_rfc3339)
            .transpose()
            .map_err(|e| {
                ::zeroclaw_log::record!(
                    WARN,
                    ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Reject)
                        .with_outcome(::zeroclaw_log::EventOutcome::Failure)
                        .with_attrs(
                            ::serde_json::json!({"field": "until", "error": format!("{}", e)})
                        ),
                    "recall window bound rejected"
                );
                anyhow::Error::msg(format!("invalid 'until' date (expected RFC 3339): {e}"))
            })?;
        if let (Some(s), Some(u)) = (&since_dt, &until_dt)
            && s >= u
        {
            anyhow::bail!("'since' must be before 'until'");
        }

        let all = self.read_entries(None).await?;
        let keywords: Vec<String> = if is_recent_recall_query(query) {
            Vec::new()
        } else {
            query
                .to_lowercase()
                .split_whitespace()
                .map(str::to_string)
                .collect()
        };

        let mut scored: Vec<MemoryEntry> = all
            .into_iter()
            .filter_map(|mut entry| {
                if !entry_in_window(&entry.timestamp, since_dt.as_ref(), until_dt.as_ref()) {
                    return None;
                }
                if keywords.is_empty() {
                    entry.score = Some(1.0);
                    return Some(entry);
                }
                let content_lower = entry.content.to_lowercase();
                let matched = keywords
                    .iter()
                    .filter(|kw| content_lower.contains(kw.as_str()))
                    .count();
                if matched > 0 {
                    let score = matched as f64 / keywords.len() as f64;
                    entry.score = Some(score);
                    Some(entry)
                } else {
                    None
                }
            })
            .collect();

        if keywords.is_empty() {
            // Files are already ordered by their timestamps. Within each file,
            // later appends appear after earlier entries.
            for entries in scored.chunk_by_mut(|a, b| a.timestamp == b.timestamp) {
                entries.reverse();
            }
        } else {
            scored.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        scored.truncate(limit);
        Ok(scored)
    }

    async fn get(&self, key: &str) -> anyhow::Result<Option<MemoryEntry>> {
        let mut entries = self.read_entries(None).await?;
        if let Some(index) = entries.iter().position(|entry| entry.key == key) {
            return Ok(Some(entries.swap_remove(index)));
        }
        Ok(entries.into_iter().find(|entry| {
            entry.content.strip_prefix("**").is_some_and(|row| {
                let stored_key = row
                    .split_once("**: ")
                    .map(|(stored_key, _)| stored_key)
                    .or_else(|| row.strip_suffix("**:"));
                stored_key == Some(key)
            })
        }))
    }

    async fn list(
        &self,
        category: Option<&MemoryCategory>,
        _session_id: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.read_entries(category).await
    }

    async fn forget(&self, _key: &str) -> anyhow::Result<bool> {
        // Markdown memory is append-only by design (audit trail)
        // Return false to indicate the entry wasn't removed
        Ok(false)
    }

    async fn forget_for_agent(&self, _key: &str, _agent_id: &str) -> anyhow::Result<bool> {
        Ok(false)
    }

    async fn count(&self) -> anyhow::Result<usize> {
        let all = self.read_entries(None).await?;
        Ok(all.len())
    }

    async fn health_check(&self) -> bool {
        self.workspace_dir.exists()
    }

    async fn store_with_agent(
        &self,
        key: &str,
        content: &str,
        category: MemoryCategory,
        session_id: Option<&str>,
        _namespace: Option<&str>,
        _importance: Option<f64>,
        _agent_id: Option<&str>,
    ) -> anyhow::Result<()> {
        self.store(key, content, category, session_id).await
    }

    async fn recall_for_agents(
        &self,
        _allowed_agent_ids: &[&str],
        query: &str,
        limit: usize,
        session_id: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
    ) -> anyhow::Result<Vec<MemoryEntry>> {
        self.recall(query, limit, session_id, since, until).await
    }
}

impl ::zeroclaw_api::attribution::Attributable for MarkdownMemory {
    fn role(&self) -> ::zeroclaw_api::attribution::Role {
        ::zeroclaw_api::attribution::Role::Memory(::zeroclaw_api::attribution::MemoryKind::Markdown)
    }
    fn alias(&self) -> &str {
        &self.alias
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tempfile::TempDir;

    fn temp_workspace() -> (TempDir, MarkdownMemory) {
        let tmp = TempDir::new().unwrap();
        let mem = MarkdownMemory::new("markdown", tmp.path());
        (tmp, mem)
    }

    fn utf16le_with_bom(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    fn utf16be_with_bom(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFE, 0xFF];
        bytes.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
        bytes
    }

    #[tokio::test]
    async fn markdown_name() {
        let (_tmp, mem) = temp_workspace();
        assert_eq!(mem.name(), "markdown");
    }

    #[tokio::test]
    async fn markdown_health_check() {
        let (_tmp, mem) = temp_workspace();
        assert!(mem.health_check().await);
    }

    #[tokio::test]
    async fn markdown_store_core() {
        let (_tmp, mem) = temp_workspace();
        mem.store("pref", "User likes Rust", MemoryCategory::Core, None)
            .await
            .unwrap();
        let content = fs::read_to_string(mem.core_path()).await.unwrap();
        assert!(content.contains("User likes Rust"));
    }

    #[tokio::test]
    async fn markdown_store_daily() {
        let (_tmp, mem) = temp_workspace();
        mem.store("note", "Finished tests", MemoryCategory::Daily, None)
            .await
            .unwrap();
        let path = mem.daily_path();
        let content = fs::read_to_string(path).await.unwrap();
        assert!(content.contains("Finished tests"));
    }

    #[tokio::test]
    async fn markdown_recall_keyword() {
        let (_tmp, mem) = temp_workspace();
        mem.store("a", "Rust is fast", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "Python is slow", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("c", "Rust and safety", MemoryCategory::Core, None)
            .await
            .unwrap();

        let results = mem.recall("Rust", 10, None, None, None).await.unwrap();
        assert!(results.len() >= 2);
        assert!(
            results
                .iter()
                .all(|r| r.content.to_lowercase().contains("rust"))
        );
    }

    #[tokio::test]
    async fn markdown_recall_no_match() {
        let (_tmp, mem) = temp_workspace();
        mem.store("a", "Rust is great", MemoryCategory::Core, None)
            .await
            .unwrap();
        let results = mem
            .recall("javascript", 10, None, None, None)
            .await
            .unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn markdown_recall_star_query_returns_recent_entries() {
        let (_tmp, mem) = temp_workspace();
        mem.store("a", "first memory", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "second memory", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let results = mem.recall("*", 10, None, None, None).await.unwrap();
        assert_eq!(results.len(), 2);
        assert!(
            results
                .iter()
                .any(|entry| entry.content.contains("first memory"))
        );
        assert!(
            results
                .iter()
                .any(|entry| entry.content.contains("second memory"))
        );
    }

    #[tokio::test]
    async fn markdown_count() {
        let (_tmp, mem) = temp_workspace();
        mem.store("a", "first", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "second", MemoryCategory::Core, None)
            .await
            .unwrap();
        let count = mem.count().await.unwrap();
        assert!(count >= 2);
    }

    #[tokio::test]
    async fn markdown_list_by_category() {
        let (_tmp, mem) = temp_workspace();
        mem.store("a", "core fact", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "daily note", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let core = mem.list(Some(&MemoryCategory::Core), None).await.unwrap();
        assert!(core.iter().all(|e| e.category == MemoryCategory::Core));

        let daily = mem.list(Some(&MemoryCategory::Daily), None).await.unwrap();
        assert!(daily.iter().all(|e| e.category == MemoryCategory::Daily));
    }

    #[tokio::test]
    async fn utf16le_daily_log_is_read_without_breaking_core_list() {
        let (_tmp, mem) = temp_workspace();
        mem.store("guide", "core entry", MemoryCategory::Core, None)
            .await
            .unwrap();
        fs::create_dir_all(mem.memory_dir()).await.unwrap();
        fs::write(mem.daily_path(), utf16le_with_bom("- 旧日记\n"))
            .await
            .unwrap();

        let core = mem.list(Some(&MemoryCategory::Core), None).await.unwrap();
        assert_eq!(core.len(), 1);
        assert_eq!(core[0].content, "**guide**: core entry");

        let daily = mem.list(Some(&MemoryCategory::Daily), None).await.unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].content, "旧日记");

        let all = mem.list(None, None).await.unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn store_appends_to_utf16le_daily_log_in_utf16le() {
        let (_tmp, mem) = temp_workspace();
        fs::create_dir_all(mem.memory_dir()).await.unwrap();
        let before = utf16le_with_bom("# Daily Log\n\n- 旧日记\n");
        fs::write(mem.daily_path(), &before).await.unwrap();

        mem.store("note", "new entry", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let bytes = std::fs::read(mem.daily_path()).unwrap();
        assert!(bytes.starts_with(&before));
        let appended: Vec<u8> = "\n- **note**: new entry\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(&bytes[before.len()..], appended.as_slice());

        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| u16::from_le_bytes(*chunk))
            .collect();
        let decoded = String::from_utf16(&units).unwrap();
        assert!(decoded.contains("旧日记"));
        assert!(decoded.contains("- **note**: new entry"));
    }

    #[tokio::test]
    async fn utf16be_daily_log_is_read_and_appended_in_utf16be() {
        let (_tmp, mem) = temp_workspace();
        fs::create_dir_all(mem.memory_dir()).await.unwrap();
        let before = utf16be_with_bom("# Daily Log\n\n- 旧日记\n");
        fs::write(mem.daily_path(), &before).await.unwrap();

        mem.store("note", "new entry", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let daily = mem.list(Some(&MemoryCategory::Daily), None).await.unwrap();
        assert_eq!(daily.len(), 2);
        assert_eq!(daily[0].content, "旧日记");
        assert_eq!(daily[1].content, "**note**: new entry");

        let bytes = std::fs::read(mem.daily_path()).unwrap();
        assert!(bytes.starts_with(&before));
        let appended: Vec<u8> = "\n- **note**: new entry\n"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(&bytes[before.len()..], appended.as_slice());
    }

    #[tokio::test]
    async fn utf8_bom_daily_log_is_read_and_appended_as_utf8() {
        let (_tmp, mem) = temp_workspace();
        fs::create_dir_all(mem.memory_dir()).await.unwrap();
        let mut before = vec![0xEF, 0xBB, 0xBF];
        before.extend("# Daily Log\n\n- existing\n".as_bytes());
        fs::write(mem.daily_path(), &before).await.unwrap();

        mem.store("note", "new entry", MemoryCategory::Daily, None)
            .await
            .unwrap();

        let daily = mem.list(Some(&MemoryCategory::Daily), None).await.unwrap();
        assert_eq!(daily.len(), 2);
        assert_eq!(daily[0].content, "existing");
        assert_eq!(daily[1].content, "**note**: new entry");

        let bytes = std::fs::read(mem.daily_path()).unwrap();
        assert!(bytes.starts_with(&before));
        assert_eq!(&bytes[before.len()..], b"\n- **note**: new entry\n");
    }

    #[tokio::test]
    async fn core_list_ignores_unreadable_daily_log() {
        let (_tmp, mem) = temp_workspace();
        mem.store("a", "core fact", MemoryCategory::Core, None)
            .await
            .unwrap();
        fs::create_dir_all(mem.memory_dir()).await.unwrap();
        // A malformed UTF-16LE log remains unreadable.
        fs::write(mem.daily_path(), b"\xff\xfeX").await.unwrap();

        let core = mem.list(Some(&MemoryCategory::Core), None).await.unwrap();
        assert_eq!(core.len(), 1);
        assert_eq!(core[0].content, "**a**: core fact");
        assert!(mem.list(Some(&MemoryCategory::Daily), None).await.is_err());
        assert!(mem.list(None, None).await.is_err());
    }

    #[tokio::test]
    async fn daily_list_ignores_unreadable_core_file() {
        let (_tmp, mem) = temp_workspace();
        mem.store("b", "daily note", MemoryCategory::Daily, None)
            .await
            .unwrap();
        fs::write(mem.core_path(), b"\xff").await.unwrap();

        let daily = mem.list(Some(&MemoryCategory::Daily), None).await.unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].content, "**b**: daily note");
        assert!(mem.list(Some(&MemoryCategory::Core), None).await.is_err());
        assert!(mem.list(None, None).await.is_err());
    }

    #[tokio::test]
    async fn markdown_forget_is_noop() {
        let (_tmp, mem) = temp_workspace();
        mem.store("a", "permanent", MemoryCategory::Core, None)
            .await
            .unwrap();
        let removed = mem.forget("a").await.unwrap();
        assert!(!removed, "Markdown memory is append-only");
    }

    #[tokio::test]
    async fn markdown_empty_recall() {
        let (_tmp, mem) = temp_workspace();
        let results = mem.recall("anything", 10, None, None, None).await.unwrap();
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn markdown_empty_count() {
        let (_tmp, mem) = temp_workspace();
        assert_eq!(mem.count().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn markdown_entries_carry_no_agent_attribution() {
        let (_tmp, mem) = temp_workspace();
        mem.store("k", "v", MemoryCategory::Core, None)
            .await
            .unwrap();
        let rows = mem.list(None, None).await.unwrap();
        let [listed] = rows.as_slice() else {
            panic!("expected one stored core row, got {rows:?}");
        };
        let entry = mem
            .get(&listed.key)
            .await
            .unwrap()
            .expect("row from list must be retrievable");
        assert_eq!(entry.key, listed.key);
        for row in [&entry, listed] {
            assert_eq!(row.content, "**k**: v");
            assert!(row.agent_alias.is_none());
            assert!(row.agent_id.is_none());
        }
    }

    #[tokio::test]
    async fn markdown_recall_since_until_filters_daily() {
        let (_tmp, mem) = temp_workspace();
        mem.store("today", "daily standup note", MemoryCategory::Daily, None)
            .await
            .unwrap();
        mem.store("core", "evergreen daily fact", MemoryCategory::Core, None)
            .await
            .unwrap();

        let today = Local::now().date_naive();
        let yesterday = (today - chrono::Duration::days(1))
            .and_hms_opt(23, 59, 59)
            .unwrap();
        let yesterday_rfc = Local.from_local_datetime(&yesterday).unwrap().to_rfc3339();
        let past = (today - chrono::Duration::days(7))
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let past_rfc = Local.from_local_datetime(&past).unwrap().to_rfc3339();

        // until = yesterday: today's daily entry is outside the window and
        // must be dropped, but the evergreen MEMORY.md entry must survive.
        let bounded = mem
            .recall("daily", 10, None, None, Some(&yesterday_rfc))
            .await
            .unwrap();
        assert!(
            !bounded.iter().any(|e| e.content.contains("standup")),
            "today's daily entry must be excluded when until=yesterday"
        );
        assert!(
            bounded.iter().any(|e| e.content.contains("evergreen")),
            "evergreen MEMORY.md entry must not be window-filtered"
        );

        // since = a week ago: today's daily entry is inside the window.
        let recent = mem
            .recall("daily", 10, None, Some(&past_rfc), None)
            .await
            .unwrap();
        assert!(
            recent.iter().any(|e| e.content.contains("standup")),
            "today's daily entry must be included when since is in the past"
        );
    }

    #[tokio::test]
    async fn store_keeps_the_established_file_format() {
        let (tmp, mem) = temp_workspace();
        mem.store("a", "1", MemoryCategory::Core, None)
            .await
            .unwrap();
        mem.store("b", "2", MemoryCategory::Core, None)
            .await
            .unwrap();

        let raw = std::fs::read_to_string(tmp.path().join("MEMORY.md")).unwrap();
        assert_eq!(raw, "# Long-Term Memory\n\n- **a**: 1\n\n- **b**: 2\n");
    }

    #[tokio::test]
    async fn store_keeps_prior_bytes_when_existing_file_is_not_valid_utf8() {
        let (tmp, mem) = temp_workspace();
        let path = tmp.path().join("MEMORY.md");
        std::fs::write(&path, [b'#', b' ', 0xFF, 0xFE, b'\n']).unwrap();

        mem.store("new", "newly stored", MemoryCategory::Core, None)
            .await
            .unwrap();

        let bytes = std::fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(&[b'#', b' ', 0xFF, 0xFE, b'\n']),
            "prior bytes must survive a store"
        );
        assert!(String::from_utf8_lossy(&bytes).contains("- **new**: newly stored"));
    }

    // Append never reads, so it cannot tell "existing but empty" from
    // "missing"; deciding whether a header is owed would require reading.
    #[tokio::test]
    async fn store_adds_no_header_to_an_existing_but_empty_file() {
        let (tmp, mem) = temp_workspace();
        let path = tmp.path().join("MEMORY.md");
        std::fs::write(&path, b"").unwrap();

        mem.store("new", "newly stored", MemoryCategory::Core, None)
            .await
            .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(
            !raw.contains("# Long-Term Memory"),
            "an existing empty file must not retroactively gain a header: {raw:?}"
        );
        assert!(raw.contains("- **new**: newly stored"));
    }

    // `create_new` refuses a path that already exists as a symlink, dangling
    // or not, so a dangling MEMORY.md symlink must now fail instead of
    // silently creating a file at the link's target.
    #[cfg(unix)]
    #[tokio::test]
    async fn store_fails_on_a_dangling_symlink_instead_of_creating_its_target() {
        let (tmp, mem) = temp_workspace();
        let target = tmp.path().join("nowhere.md");
        let link = tmp.path().join("MEMORY.md");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let err = mem
            .store("new", "newly stored", MemoryCategory::Core, None)
            .await
            .expect_err("a dangling symlink must not be silently created through");

        assert!(
            !target.exists(),
            "the link's target must not be created: {err}"
        );
    }

    // Each task builds its own `MarkdownMemory`, as the memory factory does per
    // call, so no per-instance lock can mask a lost update.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_stores_from_independent_instances_lose_no_row() {
        let tmp = TempDir::new().unwrap();
        for round in 0..20 {
            let dir = tmp.path().join(format!("r{round}"));
            std::fs::create_dir_all(&dir).unwrap();
            let mut seed = String::from("# Long-Term Memory\n\n");
            for p in 0..20 {
                seed.push_str(&format!("- **prev{p}**: old\n"));
            }
            std::fs::write(dir.join("MEMORY.md"), seed).unwrap();

            let mut tasks = tokio::task::JoinSet::new();
            for i in 0..8 {
                let dir = dir.clone();
                tasks.spawn(async move {
                    MarkdownMemory::new("markdown", &dir)
                        .store(&format!("row{i}"), "v", MemoryCategory::Core, None)
                        .await
                });
            }
            while let Some(res) = tasks.join_next().await {
                res.unwrap().unwrap();
            }

            let raw = std::fs::read_to_string(dir.join("MEMORY.md")).unwrap();
            for p in 0..20 {
                assert!(
                    raw.contains(&format!("**prev{p}**")),
                    "round {round}: prev{p} lost"
                );
            }
            for i in 0..8 {
                assert!(
                    raw.contains(&format!("**row{i}**")),
                    "round {round}: row{i} lost"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_first_stores_write_one_header_and_every_row() {
        let tmp = TempDir::new().unwrap();
        for round in 0..20 {
            let dir = tmp.path().join(format!("n{round}"));
            std::fs::create_dir_all(&dir).unwrap();
            let mut tasks = tokio::task::JoinSet::new();
            for i in 0..16 {
                let dir = dir.clone();
                tasks.spawn(async move {
                    MarkdownMemory::new("markdown", &dir)
                        .store(&format!("row{i}"), "v", MemoryCategory::Core, None)
                        .await
                });
            }
            while let Some(res) = tasks.join_next().await {
                res.unwrap().unwrap();
            }

            let raw = std::fs::read_to_string(dir.join("MEMORY.md")).unwrap();
            assert_eq!(
                raw.matches("# Long-Term Memory").count(),
                1,
                "round {round}"
            );
            for i in 0..16 {
                assert!(
                    raw.contains(&format!("**row{i}**")),
                    "round {round}: row{i} lost"
                );
            }
        }
    }
}

//! Shared TOML comment-writing helpers used by both the gateway HTTP CRUD
//! handlers and the CLI `zeroclaw config set --comment` / `zeroclaw config patch`
//! flow. Walks a `toml_edit::DocumentMut` to a leaf key by dotted path and
//! decorates its leading whitespace with `# {comment}\n`. Empty comment string

use std::path::Path;

pub async fn apply_comments(
    config_path: &Path,
    annotations: &[(String, String)],
) -> Result<(), std::io::Error> {
    if annotations.is_empty() {
        return Ok(());
    }
    let raw = tokio::fs::read_to_string(config_path).await?;
    #[cfg(any(test, feature = "test-helpers"))]
    test_post_read_pause::pause(config_path).await;
    let mut doc: toml_edit::DocumentMut = match raw.parse() {
        Ok(d) => d,
        Err(_) => return Ok(()), // unparseable; bail without touching file
    };
    for (path, comment) in annotations {
        decorate_key(doc.as_table_mut(), path, comment);
    }
    // Replace the file as every save does, never truncate and rewrite it in
    // place: a crash between the two would leave it empty or partial.
    crate::schema::write_config_atomically(config_path, &doc.to_string())
        .await
        .map_err(|err| std::io::Error::other(format!("{err:#}")))
}

/// Path-scoped coordination for whole-file annotation overlap regressions.
#[cfg(any(test, feature = "test-helpers"))]
pub mod test_post_read_pause {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use tokio::sync::oneshot;

    struct Entry {
        path: PathBuf,
        reached: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    }

    static GATES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

    pub struct Gate {
        path: PathBuf,
        reached: oneshot::Receiver<()>,
        release: Option<oneshot::Sender<()>>,
    }

    impl Gate {
        pub async fn wait_paused(&mut self) {
            (&mut self.reached).await.expect("annotation reaches read");
        }

        pub fn release(mut self) {
            let _ = self.release.take().unwrap().send(());
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            GATES
                .lock()
                .unwrap()
                .retain(|entry| entry.path != self.path);
            // Dropping the sender also releases a paused writer after a test failure.
            self.release.take();
        }
    }

    pub fn arm(path: PathBuf) -> Gate {
        let (reached_tx, reached_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let mut gates = GATES.lock().unwrap();
        assert!(!gates.iter().any(|entry| entry.path == path));
        gates.push(Entry {
            path: path.clone(),
            reached: reached_tx,
            release: release_rx,
        });
        Gate {
            path,
            reached: reached_rx,
            release: Some(release_tx),
        }
    }

    pub(super) async fn pause(path: &Path) {
        let entry = {
            let mut gates = GATES.lock().unwrap();
            gates
                .iter()
                .position(|entry| entry.path == path)
                .map(|index| gates.remove(index))
        };
        if let Some(entry) = entry {
            let _ = entry.reached.send(());
            let _ = entry.release.await;
        }
    }
}

/// Walk to the leaf key for `dotted` and decorate it with `# {comment}\n`,
/// preserving any non-comment whitespace already in the prefix. Empty comment
/// strips comment lines from the existing prefix while leaving blank lines.
pub fn decorate_key(root: &mut toml_edit::Table, dotted: &str, comment: &str) {
    let segments: Vec<&str> = dotted.split('.').collect();
    let (last, rest) = match segments.split_last() {
        Some(s) => s,
        None => return,
    };
    fn walk<'a>(
        table: &'a mut toml_edit::Table,
        segs: &[&str],
    ) -> Option<&'a mut toml_edit::Table> {
        let mut cursor = table;
        for seg in segs {
            cursor = cursor.get_mut(seg)?.as_table_mut()?;
        }
        Some(cursor)
    }
    let table = match walk(root, rest) {
        Some(t) => t,
        None => return,
    };
    if let Some(mut key) = table.key_mut(last) {
        let decor = key.leaf_decor_mut();
        let new_prefix = build_comment_prefix(decor.prefix(), comment);
        decor.set_prefix(new_prefix);
    }
}

/// Build the new leading decor for a leaf, applying `# {comment}\n` while
/// preserving any non-comment whitespace already in the prefix. Empty `comment`
/// strips `#`-prefixed lines from the existing prefix.
pub fn build_comment_prefix(existing: Option<&toml_edit::RawString>, comment: &str) -> String {
    let prev = existing.and_then(|r| r.as_str()).unwrap_or("");
    let mut kept = String::new();
    for line in prev.split_inclusive('\n') {
        if !line.trim_start().starts_with('#') {
            kept.push_str(line);
        }
    }
    if !comment.is_empty() {
        for line in comment.lines() {
            kept.push_str("# ");
            kept.push_str(line);
            kept.push('\n');
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_comment_prefix_appends_to_blank() {
        assert_eq!(build_comment_prefix(None, "why"), "# why\n");
    }

    #[test]
    fn build_comment_prefix_replaces_existing_comment() {
        let raw = toml_edit::RawString::from("\n# old\n");
        let out = build_comment_prefix(Some(&raw), "new");
        assert!(out.contains("# new\n"));
        assert!(!out.contains("old"));
        assert!(out.starts_with('\n')); // blank line preserved
    }

    #[test]
    fn build_comment_prefix_empty_strips() {
        let raw = toml_edit::RawString::from("\n# stale\n");
        let out = build_comment_prefix(Some(&raw), "");
        assert!(!out.contains('#'));
        assert_eq!(out, "\n");
    }

    #[test]
    fn build_comment_prefix_preserves_multi_blank_lines() {
        let raw = toml_edit::RawString::from("\n\n# inline\n");
        let out = build_comment_prefix(Some(&raw), "fresh");
        assert!(out.starts_with("\n\n"));
        assert!(out.contains("# fresh\n"));
        assert!(!out.contains("inline"));
    }

    #[test]
    fn build_comment_prefix_handles_multiline_comment() {
        let out = build_comment_prefix(None, "first\nsecond\nthird");
        assert_eq!(out, "# first\n# second\n# third\n");
    }

    /// The annotated file replaces config.toml the way every save does: a
    /// new owner-only file renamed over it, never a truncate and rewrite of
    /// the live file, which a crash between the two leaves empty or partial.
    #[cfg(unix)]
    #[tokio::test]
    async fn apply_comments_replaces_the_file_atomically() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        tokio::fs::write(&path, "[gateway]\nport = 4242\n")
            .await
            .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let before = std::fs::metadata(&path).unwrap().ino();

        apply_comments(&path, &[("gateway.port".to_string(), "why".to_string())])
            .await
            .unwrap();

        let body = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(body, "[gateway]\n# why\nport = 4242\n");
        let after = std::fs::metadata(&path).unwrap();
        assert_ne!(
            before,
            after.ino(),
            "config.toml was truncated and rewritten in place"
        );
        assert_eq!(after.permissions().mode() & 0o777, 0o600);
        let mut leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        leftovers.sort();
        assert_eq!(leftovers, vec!["config.toml".to_string()]);
    }
}

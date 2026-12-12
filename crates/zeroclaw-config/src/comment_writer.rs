//! Shared TOML comment-writing helpers used by the gateway HTTP CRUD handlers,
//! the RPC `config/set` handler and, through
//! `Config::save_dirty_with_comments`, the CLI `zeroclaw config set --comment`
//! flow. Walks a `toml_edit::DocumentMut` to a leaf key by dotted path and
//! decorates its leading whitespace with `# {comment}\n`. Empty comment string

use std::path::{Path, PathBuf};

/// Read config.toml, decorate `annotations`, and write it back.
///
/// This is a read-modify-write of its own: a save another writer makes
/// between its read and its write is overwritten. Call it only under the
/// lock that serializes the save it follows (the gateway and RPC callers run
/// it inside their config commit). A caller without such a lock writes the
/// comment with its value through `Config::save_dirty_with_comments`.
///
/// When config.toml is a symbolic link, the file it points at is annotated
/// and the link stays. When no byte would change, nothing is written.
/// `config.toml.bak`, a recovery copy other writers leave, is never touched.
pub async fn apply_comments(
    config_path: &Path,
    annotations: &[(String, String)],
) -> Result<(), std::io::Error> {
    if annotations.is_empty() {
        return Ok(());
    }
    let target = annotation_target(config_path).await?;
    let raw = tokio::fs::read_to_string(&target).await?;
    #[cfg(any(test, feature = "test-helpers"))]
    test_post_read_pause::pause(config_path).await;
    let mut doc: toml_edit::DocumentMut = match raw.parse() {
        Ok(d) => d,
        Err(_) => return Ok(()), // unparseable; bail without touching file
    };
    decorate_keys(doc.as_table_mut(), annotations);
    let decorated = doc.to_string();
    if decorated == raw {
        // No key to annotate, or the comment is already there: leave the
        // file and everything beside it as they are.
        return Ok(());
    }
    // Replace the file as every save does, never truncate and rewrite it in
    // place: a crash between the two would leave it empty or partial. The
    // replacement keeps its own rollback copy, so `config.toml.bak`, which
    // the gateway migrator and an earlier save leave as a recovery copy, is
    // neither replaced nor removed by a comment.
    crate::schema::write_config_atomically_keeping_bak(&target, &decorated)
        .await
        .map_err(|err| std::io::Error::other(format!("{err:#}")))
}

/// The file an annotation of `config_path` replaces: `config_path` itself, or,
/// when it is a symbolic link (a config kept in a dotfiles repository), the
/// file the link resolves to. Replacing the link itself would leave a
/// separate regular file in its place and the file it pointed at without the
/// comment, so the two would silently diverge. A link that resolves to
/// nothing is an error, and nothing is written.
async fn annotation_target(config_path: &Path) -> std::io::Result<PathBuf> {
    let metadata = tokio::fs::symlink_metadata(config_path).await?;
    if !metadata.file_type().is_symlink() {
        return Ok(config_path.to_path_buf());
    }
    tokio::fs::canonicalize(config_path).await.map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!(
                "{} is a symbolic link that does not resolve to a file: {err}",
                config_path.display()
            ),
        )
    })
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

/// [`decorate_key`] for each `(dotted path, comment)` of `annotations`.
pub(crate) fn decorate_keys(root: &mut toml_edit::Table, annotations: &[(String, String)]) {
    for (path, comment) in annotations {
        decorate_key(root, path, comment);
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

    const PLAIN: &str = "[gateway]\nport = 4242\n";
    const ANNOTATED: &str = "[gateway]\n# why\nport = 4242\n";
    const RECOVERY_COPY: &str = "previous recovery copy";

    fn why() -> Vec<(String, String)> {
        annotation("gateway.port", "why")
    }

    /// The names in `dir`, sorted.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A config.toml kept elsewhere (a dotfiles repository) and linked into
    /// place is annotated where it points: the link stays a link to the same
    /// file, and that file carries the comment. Replacing the path itself
    /// turned the link into a separate regular file and left the file it
    /// pointed at without the comment, so the two silently diverged.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_comment_on_a_linked_config_annotates_the_file_it_points_at() {
        let root = tempfile::TempDir::new().unwrap();
        let home = root.path().join("home");
        let dotfiles = root.path().join("dotfiles");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::write(dotfiles.join("zeroclaw.toml"), PLAIN).unwrap();
        let link = home.join("config.toml");
        std::os::unix::fs::symlink("../dotfiles/zeroclaw.toml", &link).unwrap();

        apply_comments(&link, &why()).await.unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "config.toml is still the link"
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            Path::new("../dotfiles/zeroclaw.toml")
        );
        assert_eq!(
            std::fs::read_to_string(dotfiles.join("zeroclaw.toml")).unwrap(),
            ANNOTATED,
            "the file the link points at carries the comment"
        );
        assert_eq!(names_in(&home), vec!["config.toml"]);
        assert_eq!(names_in(&dotfiles), vec!["zeroclaw.toml"]);
    }

    /// A link that points at nothing is an error, and nothing is written: no
    /// file appears where it points or beside it, and the link stays as it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_comment_through_a_dangling_link_fails_and_writes_nothing() {
        let dir = tempfile::TempDir::new().unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink("missing/zeroclaw.toml", &link).unwrap();

        apply_comments(&link, &why())
            .await
            .expect_err("a link to nothing has nothing to annotate");

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            Path::new("missing/zeroclaw.toml")
        );
        assert_eq!(names_in(dir.path()), vec!["config.toml"]);
    }

    /// The temporary file goes beside the file the link points at. When that
    /// directory cannot take one, the annotation fails and leaves the link,
    /// the file and both directories as they were.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_comment_through_a_link_into_a_read_only_directory_fails_and_writes_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::TempDir::new().unwrap();
        let home = root.path().join("home");
        let dotfiles = root.path().join("dotfiles");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        std::fs::write(dotfiles.join("zeroclaw.toml"), PLAIN).unwrap();
        let link = home.join("config.toml");
        std::os::unix::fs::symlink("../dotfiles/zeroclaw.toml", &link).unwrap();
        std::fs::set_permissions(&dotfiles, std::fs::Permissions::from_mode(0o555)).unwrap();
        // A process that may write anyway (root) cannot show this failure.
        let probe = dotfiles.join("probe");
        let writable = std::fs::write(&probe, "").is_ok();
        let _ = std::fs::remove_file(&probe);

        let result = apply_comments(&link, &why()).await;
        std::fs::set_permissions(&dotfiles, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable {
            eprintln!("skipped: this process can write into a mode-0555 directory");
            return;
        }

        result.expect_err("the target's directory cannot take a temporary file");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "config.toml is still the link"
        );
        assert_eq!(
            std::fs::read_to_string(dotfiles.join("zeroclaw.toml")).unwrap(),
            PLAIN
        );
        assert_eq!(names_in(&home), vec!["config.toml"]);
        assert_eq!(names_in(&dotfiles), vec!["zeroclaw.toml"]);
    }

    /// `config.toml.bak` is also the recovery copy the gateway migrator and an
    /// earlier save leave behind. An annotation leaves it exactly as it is,
    /// even when a directory holds that name and no copy could replace it.
    #[tokio::test]
    async fn a_comment_leaves_an_existing_recovery_copy_as_it_is() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let bak = dir.path().join("config.toml.bak");
        std::fs::write(&path, PLAIN).unwrap();
        std::fs::write(&bak, RECOVERY_COPY).unwrap();

        apply_comments(&path, &why()).await.unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), ANNOTATED);
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), RECOVERY_COPY);
        assert_eq!(names_in(dir.path()), vec!["config.toml", "config.toml.bak"]);

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, PLAIN).unwrap();
        std::fs::create_dir(dir.path().join("config.toml.bak")).unwrap();

        apply_comments(&path, &why()).await.unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), ANNOTATED);
        assert!(dir.path().join("config.toml.bak").is_dir());
        assert_eq!(names_in(dir.path()), vec!["config.toml", "config.toml.bak"]);
    }

    /// An annotation that changes no byte (its key is not in the file) writes
    /// nothing: the file is not replaced, and nothing beside it is created,
    /// replaced or removed. A linked config stays linked.
    #[tokio::test]
    async fn a_comment_that_changes_nothing_writes_nothing() {
        let missing = annotation("gateway.no_such", "unused");
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let bak = dir.path().join("config.toml.bak");
        std::fs::write(&path, PLAIN).unwrap();
        std::fs::write(&bak, RECOVERY_COPY).unwrap();
        #[cfg(unix)]
        let before = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap());

        apply_comments(&path, &missing).await.unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), PLAIN);
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), RECOVERY_COPY);
        assert_eq!(names_in(dir.path()), vec!["config.toml", "config.toml.bak"]);
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path).unwrap()),
            before,
            "config.toml was replaced although no byte changed"
        );

        #[cfg(unix)]
        {
            let dir = tempfile::TempDir::new().unwrap();
            std::fs::write(dir.path().join("zeroclaw.toml"), PLAIN).unwrap();
            let link = dir.path().join("config.toml");
            std::os::unix::fs::symlink("zeroclaw.toml", &link).unwrap();
            std::fs::write(dir.path().join("config.toml.bak"), RECOVERY_COPY).unwrap();

            apply_comments(&link, &missing).await.unwrap();

            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("zeroclaw.toml")).unwrap(),
                PLAIN
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join("config.toml.bak")).unwrap(),
                RECOVERY_COPY
            );
            assert_eq!(
                names_in(dir.path()),
                vec!["config.toml", "config.toml.bak", "zeroclaw.toml"]
            );
        }
    }

    /// A write that fails after its temporary file is complete and before the
    /// rename removes that file: it is a whole copy of the config, secrets
    /// included, and every failed attempt used to leave one more. The failure
    /// is real: config.toml stops being readable between the annotation's
    /// read and the writer's copy of the file it is about to replace.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_comment_write_that_fails_before_the_rename_leaves_no_copy_behind() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let bak = dir.path().join("config.toml.bak");
        std::fs::write(&path, PLAIN).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&bak, RECOVERY_COPY).unwrap();

        let mut gate = test_post_read_pause::arm(path.clone());
        let task = {
            let path = path.clone();
            ::zeroclaw_spawn::spawn!(async move { apply_comments(&path, &why()).await })
        };
        gate.wait_paused().await;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
        let unreadable = std::fs::File::open(&path).is_err();
        gate.release();
        let result = task.await.unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        if !unreadable {
            eprintln!("skipped: this process can read a mode-0200 file");
            return;
        }

        result.expect_err("the file to replace could not be copied");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), PLAIN);
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), RECOVERY_COPY);
        assert_eq!(
            names_in(dir.path()),
            vec!["config.toml", "config.toml.bak"],
            "no copy of the config is left behind"
        );
    }

    fn current_config(body: &str) -> String {
        format!(
            "schema_version = {}\n\n{body}",
            crate::migration::CURRENT_SCHEMA_VERSION
        )
    }

    fn annotation(path: &str, comment: &str) -> Vec<(String, String)> {
        vec![(path.to_string(), comment.to_string())]
    }

    /// `zeroclaw config set <path> <value> --comment <text>` holds no lock a
    /// running daemon also takes. When the comment was a second
    /// read-modify-write after the value save, a save another writer
    /// committed after the comment's read was overwritten by the copy it
    /// read. The comment is now written by the value save itself, so a save
    /// that lands after the value save is kept.
    #[tokio::test]
    async fn a_comment_keeps_a_save_that_lands_after_the_value_save() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("config.toml");
        let raw = current_config("[gateway]\nport = 4242\n");
        tokio::fs::write(&path, &raw).await.unwrap();
        let mut cli = crate::migration::migrate_to_current_salvaged(&raw).config;
        cli.config_path = path.clone();
        let mut daemon = cli.clone();

        let mut gate = test_post_read_pause::arm(path.clone());
        cli.set_prop_persistent("gateway.port", "4243").unwrap();
        let mut cli_set = ::zeroclaw_spawn::spawn!(async move {
            cli.save_dirty_with_comments(&annotation("gateway.port", "why"))
                .await
        });
        // A comment written in a second read-modify-write stops here, after
        // its read of the file and before its write.
        let paused = tokio::select! {
            () = gate.wait_paused() => true,
            finished = &mut cli_set => {
                finished.unwrap().unwrap();
                false
            }
        };

        // Another writer (the daemon) saves a change to a different key.
        daemon
            .set_prop_persistent("gateway.host", "10.1.2.3")
            .unwrap();
        daemon.save_dirty().await.unwrap();

        gate.release();
        if paused {
            cli_set.await.unwrap().unwrap();
        }
        let body = tokio::fs::read_to_string(&path).await.unwrap();
        assert!(
            body.contains("host = \"10.1.2.3\""),
            "the comment write overwrote another writer's save:\n{body}"
        );
        assert!(
            body.contains("# why\nport = 4243\n"),
            "the value and its comment:\n{body}"
        );
    }

    /// Writing the comment inside the value save produces the same file as
    /// saving the value and then running `apply_comments` on the result.
    #[tokio::test]
    async fn an_annotated_save_writes_what_save_then_comment_wrote() {
        async fn both_ways(
            raw: Option<&str>,
            edit: fn(&mut crate::schema::Config),
            annotations: &[(String, String)],
        ) -> String {
            let mut written = Vec::new();
            for in_the_save in [false, true] {
                let dir = tempfile::TempDir::new().unwrap();
                let path = dir.path().join("config.toml");
                let mut config = match raw {
                    Some(raw) => {
                        std::fs::write(&path, raw).unwrap();
                        crate::migration::migrate_to_current_salvaged(raw).config
                    }
                    None => crate::schema::Config::default(),
                };
                config.config_path = path.clone();
                edit(&mut config);
                if in_the_save {
                    config.save_dirty_with_comments(annotations).await.unwrap();
                } else {
                    config.save_dirty().await.unwrap();
                    apply_comments(&path, annotations).await.unwrap();
                }
                written.push(std::fs::read_to_string(&path).unwrap());
            }
            assert_eq!(written[0], written[1], "raw: {raw:?}");
            written.remove(1)
        }

        let gateway = current_config("[gateway]\n# old\nport = 4242\n");
        // An existing key: its old comment is replaced, line by line.
        let out = both_ways(
            Some(&gateway),
            |c| c.set_prop_persistent("gateway.port", "4243").unwrap(),
            &annotation("gateway.port", "first\nsecond"),
        )
        .await;
        assert!(out.contains("# first\n# second\nport = 4243\n"), "{out}");
        assert!(!out.contains("# old"), "{out}");
        // A key the save adds to a table already in the file.
        let out = both_ways(
            Some(&gateway),
            |c| c.set_prop_persistent("gateway.host", "10.1.2.3").unwrap(),
            &annotation("gateway.host", "why"),
        )
        .await;
        assert!(out.contains("# why\nhost = \"10.1.2.3\"\n"), "{out}");
        // A key in a table the save adds to the file.
        let out = both_ways(
            Some(&gateway),
            |c| {
                c.set_prop_persistent("observability.backend", "log")
                    .unwrap()
            },
            &annotation("observability.backend", "why"),
        )
        .await;
        assert!(
            out.contains("[observability]\n# why\nbackend = \"log\"\n"),
            "{out}"
        );
        // A value set back to its default leaves the file, and its comment
        // with it.
        let out = both_ways(
            Some(&gateway),
            |c| c.set_prop_persistent("gateway.port", "42617").unwrap(),
            &annotation("gateway.port", "why"),
        )
        .await;
        assert!(!out.contains("port") && !out.contains("# why"), "{out}");
        // No file yet: the save creates it.
        let out = both_ways(
            None,
            |c| c.set_prop_persistent("gateway.port", "4243").unwrap(),
            &annotation("gateway.port", "why"),
        )
        .await;
        assert!(out.contains("# why\nport = 4243\n"), "{out}");
        // A comment with no value change.
        let out = both_ways(Some(&gateway), |_| {}, &annotation("gateway.port", "why")).await;
        assert!(out.contains("# why\nport = 4242\n"), "{out}");
    }
}

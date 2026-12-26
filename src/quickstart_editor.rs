use std::{collections::HashMap, io::Write, path::PathBuf, process::Command};

// Keep the resolved fallback path separate from a user-supplied command line:
// executable paths may themselves contain spaces.
fn resolve_editor(
    visual: Option<&str>,
    editor: Option<&str>,
    mut find: impl FnMut(&str) -> Option<PathBuf>,
) -> Option<Command> {
    if let Some(configured) = [visual, editor]
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
    {
        let args = shell_words::split(configured).unwrap_or_else(|_| vec![configured.to_owned()]);
        let (program, args) = args.split_first()?;
        let mut command = Command::new(program);
        command.args(args);
        return Some(command);
    }
    let candidates: &[&str] = if cfg!(windows) {
        &["notepad.exe"]
    } else {
        &["editor", "nano", "vi", "vim", "nvim"]
    };
    candidates
        .iter()
        .find_map(|name| find(name))
        .map(Command::new)
}

pub(super) fn edit_text(seed: &str) -> Option<String> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let command = resolve_editor(visual.as_deref(), editor.as_deref(), |name| {
        which::which(name).ok()
    });
    edit_with_editor(seed, command, |key, args| {
        eprintln!("{}", super::qta(key, args));
    })
}

fn edit_with_editor(
    seed: &str,
    command: Option<Command>,
    mut warn: impl FnMut(&str, &[(&str, &str)]),
) -> Option<String> {
    let Some(command) = command else {
        warn("cli-quickstart-editor-unavailable", &[]);
        return None;
    };
    match run_editor(seed, command) {
        Ok(edited) => edited,
        Err(error) => {
            warn(
                "cli-quickstart-editor-failed",
                &[("error", &error.to_string())],
            );
            None
        }
    }
}

// Unlike dialoguer 0.12, reject a nonzero exit rather than accepting the
// temporary file (which may still contain an unapproved template).
fn run_editor(seed: &str, mut command: Command) -> anyhow::Result<Option<String>> {
    let mut file = tempfile::Builder::new()
        .prefix("edit-")
        .suffix(".txt")
        .tempfile()?;
    file.write_all(seed.as_bytes())?;
    file.flush()?;
    let modified = std::fs::metadata(file.path())?.modified()?;
    let status = command.arg(file.path()).status()?;
    anyhow::ensure!(status.success(), "editor exited with {status}");
    let edited = std::fs::read_to_string(file.path())?;
    if edited == seed && std::fs::metadata(file.path())?.modified()? <= modified {
        return Ok(None);
    }
    Ok(Some(edited.trim_end_matches(['\r', '\n']).to_owned()))
}

pub(super) fn stage_personality(
    results: &mut HashMap<String, String>,
    filename: &str,
    staged: String,
    edited: Option<String>,
) {
    // Record an explicit empty save too, so stepping back cannot resurrect
    // prior content. The final submission omits empty personality files.
    results.insert(filename.to_owned(), edited.unwrap_or(staged));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quickstart_editor_prefers_visual_then_editor() {
        let no_lookup = |_: &str| panic!("configured editor must precede PATH lookup");
        let command = resolve_editor(Some("vim -f"), Some("nano"), no_lookup).unwrap();
        assert_eq!(command.get_program(), "vim");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["-f"]);
        let command = resolve_editor(Some(" \t"), Some("nano"), no_lookup).unwrap();
        assert_eq!(command.get_program(), "nano");
        let command =
            resolve_editor(None, Some("\"editor with spaces\" --wait"), no_lookup).unwrap();
        assert_eq!(command.get_program(), "editor with spaces");
        assert_eq!(command.get_args().collect::<Vec<_>>(), ["--wait"]);
    }

    #[test]
    fn quickstart_editor_fallback_order_and_empty_variables() {
        let expected: &[&str] = if cfg!(windows) {
            &["notepad.exe"]
        } else {
            &["editor", "nano", "vi", "vim", "nvim"]
        };
        for i in 0..expected.len() {
            let mut visited = Vec::new();
            let command = resolve_editor(Some(""), Some("  "), |name| {
                visited.push(name.to_owned());
                (name == expected[i]).then(|| PathBuf::from(name))
            })
            .unwrap();
            assert_eq!(visited, expected[..=i]);
            assert_eq!(command.get_program(), expected[i]);
        }
        let mut visited = Vec::new();
        assert!(
            resolve_editor(None, None, |name| {
                visited.push(name.to_owned());
                None
            })
            .is_none()
        );
        assert_eq!(visited, expected);
    }

    #[test]
    fn quickstart_editor_unavailable_and_spawn_failure_preserve_staged_text() {
        let temp = tempfile::tempdir().unwrap();
        let missing = Command::new(temp.path().join("missing-editor"));
        for (command, expected) in [
            (None, "cli-quickstart-editor-unavailable"),
            (Some(missing), "cli-quickstart-editor-failed"),
        ] {
            let mut warnings = Vec::new();
            let edited = edit_with_editor("template", command, |key, args| {
                assert_eq!(key, expected);
                warnings.push(super::super::qta(key, args));
            });
            assert!(edited.is_none());
            assert_eq!(warnings.len(), 1);
            // The caller can still stage the previous text and proceed.
            let mut results = HashMap::new();
            stage_personality(&mut results, "SOUL.md", "previous".into(), edited);
            assert_eq!(results["SOUL.md"], "previous");
        }
    }

    #[cfg(unix)]
    #[test]
    fn quickstart_editor_nonzero_exit_discards_partial_edit() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf partial > \"$1\"; exit 1", "fixture"]);
        let edited = edit_with_editor("template", Some(command), |key, _| {
            assert_eq!(key, "cli-quickstart-editor-failed");
        });
        assert!(edited.is_none());
        let mut results = HashMap::new();
        stage_personality(&mut results, "SOUL.md", "previous".into(), edited);
        assert_eq!(results["SOUL.md"], "previous");
    }

    #[cfg(unix)]
    #[test]
    fn quickstart_editor_cancel_and_explicit_empty_save_are_distinct() {
        let mut cancel = Command::new("/bin/sh");
        cancel.args(["-c", "exit 0"]);
        assert_eq!(run_editor("previous", cancel).unwrap(), None);
        let mut clear = Command::new("/bin/sh");
        clear.args(["-c", ": > \"$1\"", "fixture"]);
        assert_eq!(run_editor("previous", clear).unwrap(), Some(String::new()));
        let mut save = Command::new("/bin/sh");
        save.args(["-c", "printf 'replacement\\n' > \"$1\"", "fixture"]);
        assert_eq!(
            run_editor("previous", save).unwrap().as_deref(),
            Some("replacement")
        );
    }

    #[test]
    fn quickstart_editor_skip_preserves_and_empty_save_does_not_resurrect() {
        let mut results = HashMap::new();
        stage_personality(&mut results, "SOUL.md", "previous".into(), None);
        assert_eq!(results["SOUL.md"], "previous");
        stage_personality(
            &mut results,
            "SOUL.md",
            "previous".into(),
            Some("new".into()),
        );
        assert_eq!(results["SOUL.md"], "new");
        stage_personality(&mut results, "SOUL.md", "new".into(), Some(String::new()));
        let staged = results
            .get("SOUL.md")
            .cloned()
            .unwrap_or_else(|| "previous".into());
        stage_personality(&mut results, "SOUL.md", staged, None);
        assert_eq!(results["SOUL.md"], "");
    }
}

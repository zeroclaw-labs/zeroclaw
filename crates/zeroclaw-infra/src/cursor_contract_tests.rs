//! What a transcript cursor promises, checked on both built-in backends with
//! two handles over one directory: a view stays usable only while nothing it
//! saw has changed, a cursor only moves past the rows its owner names, and a
//! row is only removed while it can still be told apart.

use std::sync::Arc;

use zeroclaw_api::model_provider::ChatMessage;

use crate::session_backend::{
    ConversationReconciliation, RowRemoval, SessionBackend, TranscriptCursor, ViewWrite,
};
use crate::session_sqlite::SqliteSessionBackend;
use crate::session_store::SessionStore;

const KEY: &str = "cursor_contract";

/// The one place that knows how `advance_cursor` is told what was written.
fn advance(
    store: &dyn SessionBackend,
    seen: &TranscriptCursor,
    written: &[ChatMessage],
) -> Option<TranscriptCursor> {
    store.advance_cursor(KEY, seen, written).unwrap()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Jsonl,
    Sqlite,
}

struct Fixture {
    _dir: tempfile::TempDir,
    /// The handle whose cursors are under test.
    mine: Arc<dyn SessionBackend>,
    /// A second handle over the same directory.
    other: Arc<dyn SessionBackend>,
}

fn fixture(kind: Kind) -> Fixture {
    let dir = tempfile::TempDir::new().unwrap();
    let open = || -> Arc<dyn SessionBackend> {
        match kind {
            Kind::Jsonl => Arc::new(SessionStore::new(dir.path()).unwrap()),
            Kind::Sqlite => Arc::new(SqliteSessionBackend::new(dir.path()).unwrap()),
        }
    };
    let (mine, other) = (open(), open());
    Fixture {
        _dir: dir,
        mine,
        other,
    }
}

fn first() -> ChatMessage {
    ChatMessage::user("first")
}

fn second() -> ChatMessage {
    ChatMessage::assistant("second")
}

fn later() -> ChatMessage {
    ChatMessage::user("later")
}

fn rows(store: &dyn SessionBackend) -> Vec<(String, String)> {
    pairs(&store.try_load(KEY).unwrap())
}

fn pairs(messages: &[ChatMessage]) -> Vec<(String, String)> {
    messages
        .iter()
        .map(|row| (row.role.clone(), row.content.clone()))
        .collect()
}

fn identified(store: &dyn SessionBackend, message: &ChatMessage) -> TranscriptCursor {
    store
        .append_identified(KEY, message)
        .unwrap()
        .expect("both built-in backends name their rows")
}

fn append(store: &dyn SessionBackend, message: &ChatMessage) {
    store.append(KEY, message).unwrap();
}

fn remove(store: &dyn SessionBackend, row: &TranscriptCursor, message: &ChatMessage) {
    let outcome = store.remove_identified(KEY, row, message).unwrap();
    assert!(
        matches!(outcome, RowRemoval::Removed { .. }),
        "the setup could not remove {}: {outcome:?}",
        message.content
    );
}

/// Rewrites the whole transcript as a second reader that has just viewed it.
fn view_write(store: &dyn SessionBackend, messages: &[ChatMessage]) {
    let view = store.read_conversation(KEY).unwrap();
    let outcome = store
        .write_conversation_view(KEY, &view.cursor, messages, false)
        .unwrap();
    assert!(
        matches!(outcome, ViewWrite::Written { .. }),
        "the setup could not rewrite: {outcome:?}"
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    /// Nothing the view saw changed.
    Holds,
    /// Something it saw changed.
    Broken,
    /// The backend may give the view up, but must not misuse it.
    Either,
}

struct Change {
    name: &'static str,
    sqlite: Expect,
    jsonl: Expect,
    apply: fn(&dyn SessionBackend, &TranscriptCursor, &TranscriptCursor),
}

fn changes() -> Vec<Change> {
    use Expect::{Broken, Either, Holds};
    let change = |name, sqlite, jsonl, apply| Change {
        name,
        sqlite,
        jsonl,
        apply,
    };
    vec![
        change("nothing", Holds, Holds, |_, _, _| {}),
        change("another row appended", Holds, Holds, |other, _, _| {
            append(other, &later());
        }),
        change(
            "a copy of the last seen row appended",
            Holds,
            Holds,
            |other, _, _| append(other, &second()),
        ),
        change(
            "a rewrite that only extends",
            Holds,
            Holds,
            |other, _, _| {
                other
                    .rewrite_messages(KEY, &[first(), second(), later()])
                    .unwrap();
            },
        ),
        change(
            "the first seen row removed",
            Broken,
            Broken,
            |other, a, _| remove(other, a, &first()),
        ),
        change(
            "the last seen row removed",
            Broken,
            Broken,
            |other, _, b| {
                remove(other, b, &second());
            },
        ),
        change(
            "the first seen row removed, another appended",
            Broken,
            Broken,
            |other, a, _| {
                remove(other, a, &first());
                append(other, &later());
            },
        ),
        change(
            "the first seen row removed, a copy of it appended",
            Broken,
            Broken,
            |other, a, _| {
                remove(other, a, &first());
                append(other, &first());
            },
        ),
        change(
            "the last seen row removed by id, a copy of it appended",
            Broken,
            Broken,
            |other, _, b| {
                remove(other, b, &second());
                append(other, &second());
            },
        ),
        change(
            "the last row dropped, a copy of it appended",
            Broken,
            Broken,
            |other, _, _| {
                assert!(other.remove_last(KEY).unwrap());
                append(other, &second());
            },
        ),
        change(
            "the last seen row updated",
            Broken,
            Broken,
            |other, _, _| {
                let edited = ChatMessage::assistant("edited");
                assert!(other.update_last(KEY, &edited).unwrap());
            },
        ),
        change(
            "a rewrite without the first row",
            Broken,
            Broken,
            |other, _, _| other.rewrite_messages(KEY, &[second()]).unwrap(),
        ),
        change(
            "a rewrite without the last row, then a copy appended",
            Broken,
            Broken,
            |other, _, _| {
                other.rewrite_messages(KEY, &[first()]).unwrap();
                append(other, &second());
            },
        ),
        change(
            "the conversation replaced",
            Broken,
            Broken,
            |other, _, _| {
                other
                    .replace_conversation_state(KEY, &[later()], false)
                    .unwrap();
            },
        ),
        change(
            "a reset, then copies appended",
            Broken,
            Broken,
            |other, _, _| {
                other.clear_messages(KEY).unwrap();
                append(other, &first());
                append(other, &second());
            },
        ),
        change(
            "a deletion, then copies appended",
            Broken,
            Broken,
            |other, _, _| {
                other.delete_session(KEY).unwrap();
                append(other, &first());
                append(other, &second());
            },
        ),
        change(
            "a soft reset, then copies appended",
            Broken,
            Broken,
            |other, _, _| {
                other.reset_session(KEY).unwrap();
                append(other, &first());
                append(other, &second());
            },
        ),
        change(
            "another view write without the first row",
            Broken,
            Broken,
            |other, _, _| view_write(other, &[second()]),
        ),
        change(
            "another view write that only extends",
            Holds,
            Holds,
            |other, _, _| view_write(other, &[first(), second(), later()]),
        ),
        change(
            "a reconciliation that replaces",
            Broken,
            Broken,
            |other, _, _| {
                other
                    .reconcile_conversation_state(KEY, &mut |_, _| {
                        ConversationReconciliation::Replace {
                            messages: vec![second()],
                            breadcrumb_present: false,
                        }
                    })
                    .unwrap();
            },
        ),
        change(
            "a reconciliation that appends",
            Holds,
            Holds,
            |other, _, _| {
                other
                    .reconcile_conversation_state(KEY, &mut |_, _| {
                        ConversationReconciliation::Amend {
                            append: Some(later()),
                            breadcrumb_present: None,
                        }
                    })
                    .unwrap();
            },
        ),
        change("an exchange appended", Holds, Holds, |other, _, _| {
            other
                .append_exchange(KEY, &[later(), ChatMessage::assistant("reply")])
                .unwrap();
        }),
        change(
            "an authorized deletion, then copies appended",
            Broken,
            Broken,
            |other, _, _| {
                assert!(
                    other
                        .delete_session_authorized(KEY, None, &|_| Ok(Box::new(())))
                        .unwrap()
                );
                append(other, &first());
                append(other, &second());
            },
        ),
        change(
            "a guarded replacement without the first row",
            Broken,
            Broken,
            |other, _, _| {
                assert!(
                    other
                        .replace_conversation_state_if_exists(KEY, &[second()], false)
                        .unwrap()
                );
            },
        ),
        change("a compaction", Holds, Either, |other, _, _| {
            other.compact(KEY).unwrap();
        }),
        change(
            "a later row appended, then removed",
            Holds,
            Either,
            |other, _, _| {
                let row = identified(other, &later());
                remove(other, &row, &later());
            },
        ),
        change(
            "a later row appended, then updated",
            Holds,
            Either,
            |other, _, _| {
                append(other, &later());
                let edited = ChatMessage::user("edited");
                assert!(other.update_last(KEY, &edited).unwrap());
            },
        ),
    ]
}

/// Takes a view of `first, second`, applies `change` through the other handle
/// and returns what the view holder then has.
fn viewed_then_changed(kind: Kind, change: &Change) -> (Fixture, TranscriptCursor) {
    let fixture = fixture(kind);
    let a = identified(fixture.mine.as_ref(), &first());
    let b = identified(fixture.mine.as_ref(), &second());
    let view = fixture.mine.read_conversation(KEY).unwrap();
    (change.apply)(fixture.other.as_ref(), &a, &b);
    (fixture, view.cursor)
}

fn check_rewrite(kind: Kind, change: &Change, expect: Expect) -> Option<String> {
    let (fixture, seen) = viewed_then_changed(kind, change);
    let mine = fixture.mine.as_ref();
    let before = mine.try_load(KEY).unwrap();
    let rewritten = [ChatMessage::user("rewritten")];
    let outcome = mine
        .write_conversation_view(KEY, &seen, &rewritten, false)
        .unwrap();
    let fail = |what: &str| Some(format!("{kind:?}, {}: {what}", change.name));
    match outcome {
        ViewWrite::Written { cursor, kept } => {
            if expect == Expect::Broken {
                return fail("rewrote from a view that no longer holds");
            }
            let expected: Vec<ChatMessage> = rewritten
                .iter()
                .chain(before.iter().skip(2))
                .cloned()
                .collect();
            if pairs(&before).get(..2) != Some(&pairs(&[first(), second()])[..])
                || rows(mine) != pairs(&expected)
                || pairs(&kept) != pairs(&before[2..])
            {
                return fail("the rewrite did not keep exactly the rows that followed");
            }
            if advance(mine, &cursor, &kept).is_none() {
                return fail("the cursor the rewrite returned does not work");
            }
            None
        }
        ViewWrite::Stale | ViewWrite::Missing => {
            if expect == Expect::Holds {
                return fail("refused to rewrite from a view that holds");
            }
            if rows(mine) != pairs(&before) {
                return fail("refused, but changed the transcript");
            }
            None
        }
    }
}

fn check_advance(kind: Kind, change: &Change, expect: Expect) -> Option<String> {
    let (fixture, seen) = viewed_then_changed(kind, change);
    let mine = fixture.mine.as_ref();
    let stored = mine.try_load(KEY).unwrap();
    let fail = |what: &str| Some(format!("{kind:?}, {}: {what}", change.name));
    match expect {
        Expect::Holds => match advance(mine, &seen, &stored[2..]) {
            Some(next) if advance(mine, &next, &[]).is_some() => None,
            Some(_) => fail("the advanced cursor does not work"),
            None => fail("did not advance past the rows that followed"),
        },
        Expect::Broken => (0..=stored.len())
            .any(|from| advance(mine, &seen, &stored[from..]).is_some())
            .then(|| fail("advanced a cursor whose view no longer holds"))
            .flatten(),
        Expect::Either => None,
    }
}

#[test]
fn a_view_is_usable_only_while_nothing_it_saw_changed() {
    let mut failures = Vec::new();
    for change in changes() {
        for kind in [Kind::Jsonl, Kind::Sqlite] {
            let expect = match kind {
                Kind::Jsonl => change.jsonl,
                Kind::Sqlite => change.sqlite,
            };
            failures.extend(check_rewrite(kind, &change, expect));
            failures.extend(check_advance(kind, &change, expect));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn a_cursor_only_moves_past_the_rows_its_owner_names() {
    let ours = ChatMessage::user("ours");
    let theirs = ChatMessage::user("theirs");
    let mut failures = Vec::new();
    for kind in [Kind::Jsonl, Kind::Sqlite] {
        let cases: [(&str, Vec<ChatMessage>, Vec<ChatMessage>); 4] = [
            (
                "another writer's row",
                vec![theirs.clone()],
                vec![ours.clone()],
            ),
            (
                "the same text under another role",
                vec![ChatMessage::assistant("ours")],
                vec![ours.clone()],
            ),
            (
                "the same rows in another order",
                vec![theirs.clone(), ours.clone()],
                vec![ours.clone(), theirs.clone()],
            ),
            (
                "one row of two replaced",
                vec![ours.clone(), theirs.clone()],
                vec![ours.clone(), later()],
            ),
        ];
        for (name, stored, written) in cases {
            let fixture = fixture(kind);
            append(fixture.mine.as_ref(), &first());
            let view = fixture.mine.read_conversation(KEY).unwrap();
            for row in &stored {
                append(fixture.other.as_ref(), row);
            }
            let mine = fixture.mine.as_ref();
            if advance(mine, &view.cursor, &written).is_some() {
                failures.push(format!("{kind:?}, {name}: advanced over it"));
            }
            if advance(mine, &view.cursor, &stored).is_none() {
                failures.push(format!("{kind:?}, {name}: did not advance over itself"));
            }
        }

        let fixture = fixture(kind);
        let mine = fixture.mine.as_ref();
        append(mine, &first());
        let view = mine.read_conversation(KEY).unwrap();
        let row = identified(mine, &ours);
        remove(fixture.other.as_ref(), &row, &ours);
        append(fixture.other.as_ref(), &theirs);
        if advance(mine, &view.cursor, std::slice::from_ref(&ours)).is_some() {
            failures.push(format!(
                "{kind:?}, our row removed and another appended: advanced over it"
            ));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn the_default_cursor_only_moves_past_the_rows_its_owner_names() {
    #[derive(Default)]
    struct Plain(std::sync::Mutex<Vec<ChatMessage>>);

    impl SessionBackend for Plain {
        fn load(&self, _key: &str) -> Vec<ChatMessage> {
            self.0.lock().unwrap().clone()
        }
        fn append(&self, _key: &str, message: &ChatMessage) -> std::io::Result<()> {
            self.0.lock().unwrap().push(message.clone());
            Ok(())
        }
        fn remove_last(&self, _key: &str) -> std::io::Result<bool> {
            Ok(self.0.lock().unwrap().pop().is_some())
        }
        fn list_sessions(&self) -> Vec<String> {
            Vec::new()
        }
    }

    let store = Plain::default();
    append(&store, &first());
    let view = store.read_conversation(KEY).unwrap();
    append(&store, &later());

    assert!(advance(&store, &view.cursor, &[second()]).is_none());
    assert!(advance(&store, &view.cursor, &[later()]).is_some());
}

struct RowChange {
    name: &'static str,
    sqlite_removes: bool,
    jsonl_removes: bool,
    apply: fn(&dyn SessionBackend, &TranscriptCursor, &TranscriptCursor),
}

#[test]
fn a_row_is_removed_only_while_it_can_be_told_apart() {
    let pending = || ChatMessage::user("pending");
    let change = |name, sqlite_removes, jsonl_removes, apply| RowChange {
        name,
        sqlite_removes,
        jsonl_removes,
        apply,
    };
    let changes: Vec<RowChange> = vec![
        change("nothing", true, true, |_, _, _| {}),
        change("another row appended", true, true, |other, _, _| {
            append(other, &later());
        }),
        change(
            "removed by id, a copy appended",
            false,
            false,
            |other, _, row| {
                remove(other, row, &ChatMessage::user("pending"));
                append(other, &ChatMessage::user("pending"));
            },
        ),
        change(
            "dropped as last, a copy appended",
            false,
            false,
            |other, _, _| {
                assert!(other.remove_last(KEY).unwrap());
                append(other, &ChatMessage::user("pending"));
            },
        ),
        change(
            "rewritten away, a copy appended",
            false,
            false,
            |other, _, _| {
                other.rewrite_messages(KEY, &[first()]).unwrap();
                append(other, &ChatMessage::user("pending"));
            },
        ),
        change("updated", false, false, |other, _, _| {
            let edited = ChatMessage::user("edited");
            assert!(other.update_last(KEY, &edited).unwrap());
        }),
        change("reset, a copy appended", false, false, |other, _, _| {
            other.clear_messages(KEY).unwrap();
            append(other, &ChatMessage::user("pending"));
        }),
        change("deleted, a copy appended", false, false, |other, _, _| {
            other.delete_session(KEY).unwrap();
            append(other, &ChatMessage::user("pending"));
        }),
    ];

    let mut failures = Vec::new();
    for change in &changes {
        for kind in [Kind::Jsonl, Kind::Sqlite] {
            let fixture = fixture(kind);
            let mine = fixture.mine.as_ref();
            let earlier = identified(mine, &first());
            let row = identified(mine, &pending());
            (change.apply)(fixture.other.as_ref(), &earlier, &row);
            let before = rows(mine);
            let outcome = mine.remove_identified(KEY, &row, &pending()).unwrap();
            let removes = match kind {
                Kind::Jsonl => change.jsonl_removes,
                Kind::Sqlite => change.sqlite_removes,
            };
            let held = match &outcome {
                RowRemoval::Removed { .. } => removes && rows(mine).len() + 1 == before.len(),
                RowRemoval::Unidentified => !removes && rows(mine) == before,
            };
            if !held {
                failures.push(format!("{kind:?}, {}: {outcome:?}", change.name));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

#[test]
fn an_identical_copy_appended_after_the_row_was_removed_before_it_is_not_taken_for_it() {
    let pending = ChatMessage::user("pending");
    for kind in [Kind::Jsonl, Kind::Sqlite] {
        let fixture = fixture(kind);
        let mine = fixture.mine.as_ref();
        let earlier = identified(mine, &pending);
        let row = identified(mine, &pending);
        remove(fixture.other.as_ref(), &earlier, &pending);
        append(fixture.other.as_ref(), &pending);

        let outcome = mine.remove_identified(KEY, &row, &pending).unwrap();

        // SQLite still knows the row by its id and leaves the newer copy. JSONL
        // cannot tell the two apart and must leave both.
        let kept = match kind {
            Kind::Sqlite => {
                assert!(
                    matches!(outcome, RowRemoval::Removed { cursor: None }),
                    "{kind:?}: {outcome:?}"
                );
                1
            }
            Kind::Jsonl => {
                assert!(
                    matches!(outcome, RowRemoval::Unidentified),
                    "{kind:?}: {outcome:?}"
                );
                2
            }
        };
        assert_eq!(rows(mine).len(), kept, "{kind:?}");
    }
}

#[test]
fn a_removal_returns_a_cursor_only_for_a_view_that_held() {
    let pending = ChatMessage::user("pending");
    let mut failures = Vec::new();
    for kind in [Kind::Jsonl, Kind::Sqlite] {
        for earlier_removed in [false, true] {
            let fixture = fixture(kind);
            let mine = fixture.mine.as_ref();
            let earlier = identified(mine, &first());
            let row = identified(mine, &pending);
            if earlier_removed {
                remove(fixture.other.as_ref(), &earlier, &first());
            }
            let outcome = mine.remove_identified(KEY, &row, &pending).unwrap();
            let held = match &outcome {
                RowRemoval::Removed {
                    cursor: Some(cursor),
                } => !earlier_removed && advance(mine, cursor, &[]).is_some(),
                RowRemoval::Removed { cursor: None } => earlier_removed,
                RowRemoval::Unidentified => earlier_removed && kind == Kind::Jsonl,
            };
            if !held {
                failures.push(format!(
                    "{kind:?}, earlier row removed = {earlier_removed}: {outcome:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

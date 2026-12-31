use super::*;
use crate::session_events::catalog::SessionCatalog;
use crate::session_events::scoped::EventStorePool;
use crate::session_events::upgrade::fixtures::session_backend::SessionBackend;

#[test]
fn sqlite_publication_supports_fresh_reopen_and_legacy_upgrade() {
    use crate::session_events::upgrade::fixtures::session_backend::SessionBackend;
    for legacy in [false, true] {
        let directory = tempfile::tempdir().expect("directory");
        if legacy {
            let old = crate::session_events::upgrade::fixtures::sqlite::SqliteSessionBackend::new(
                directory.path(),
            )
            .expect("legacy");
            old.append(
                "gw_legacy",
                &zeroclaw_api::model_provider::ChatMessage::user("retained input"),
            )
            .expect("append");
        }
        upgrade_installation(directory.path(), NativeBackend::Sqlite, |_| {
            "fixture".into()
        })
        .expect("publish");
        upgrade_installation(directory.path(), NativeBackend::Sqlite, |_| {
            "fixture".into()
        })
        .expect("reopen");
        let guard =
            InstallationGuard::acquire(&directory.path().join("sessions")).expect("manifest");
        assert_eq!(guard.active().expect("ready").0, NativeBackend::Sqlite);
        if legacy {
            assert!(
                directory
                    .path()
                    .join("sessions/sessions.db.backup")
                    .is_file()
            );
            assert_eq!(
                installation::root_streams(directory.path(), NativeBackend::Sqlite)
                    .expect("families")
                    .len(),
                1
            );
        }
    }
}

#[test]
fn transcript_wrappers_migrate_to_public_ids_and_creation_sources() {
    for sqlite in [false, true] {
        for target in NativeBackend::supported() {
            let directory = tempfile::tempdir().unwrap();
            let source = old_source(directory.path(), sqlite, 1);
            let cases = [
                ("gw_fixture", "fixture", "gateway"),
                ("rpc_client", "client", "rpc"),
                ("gw_rpc_literal", "rpc_literal", "gateway"),
                ("unprefixed", "unprefixed", "legacy"),
            ];
            for (key, _, _) in cases {
                source
                    .rewrite_messages(key, &[ChatMessage::user(key)])
                    .unwrap();
            }
            drop(source);

            upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
            let pool = EventStorePool::default();
            let catalog = SessionCatalog::open(directory.path(), &pool)
                .unwrap()
                .unwrap();
            let rows = catalog.query().index_records().unwrap();
            assert_eq!(rows.len(), cases.len());
            let store = open_event_store(directory.path(), target.name()).unwrap();
            for (old_key, id, source) in cases {
                let row = rows
                    .iter()
                    .find(|row| row.session_id.as_str() == id)
                    .unwrap();
                assert_eq!(row.creation_source.as_deref(), Some(source));
                assert_eq!(row.first_user_preview.as_deref(), Some(old_key));
                let head = store.head(&row.stream_id).unwrap();
                assert!(head.sequence > 0);
                if old_key != id {
                    assert_eq!(
                        store
                            .head(&SessionStreamId::from_key(old_key).unwrap())
                            .unwrap()
                            .sequence,
                        0
                    );
                }
            }
            drop(catalog);
            upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
            let catalog = SessionCatalog::open(directory.path(), &pool)
                .unwrap()
                .unwrap();
            assert_eq!(catalog.query().index_records().unwrap().len(), cases.len());
        }
    }
}

#[test]
fn normalized_transcript_id_collisions_preserve_sources() {
    for sqlite in [false, true] {
        for target in NativeBackend::supported() {
            for keys in [["gw_shared", "rpc_shared"], ["shared", "gw_shared"]] {
                let directory = tempfile::tempdir().unwrap();
                let source: Box<dyn SessionBackend> = if sqlite {
                    Box::new(SqliteSessionBackend::new(directory.path()).unwrap())
                } else {
                    Box::new(SessionStore::new(directory.path()).unwrap())
                };
                // Identical content and owner must not hide an ID collision.
                for key in keys {
                    source
                        .append(key, &ChatMessage::user("same content"))
                        .unwrap();
                }
                drop(source);
                let result = upgrade_installation(directory.path(), target, |_| "fixture".into());
                let expected = if sqlite {
                    "conflicting SQLite legacy keys normalize to one session ID"
                } else {
                    "frozen legacy source or import scope changed"
                };
                assert!(
                    matches!(&result, Err(AppendError::Corrupt(message)) if message == expected),
                    "{target:?}/{keys:?}: {result:?}"
                );
                let sessions = directory.path().join("sessions");
                if sqlite {
                    assert!(sessions.join("sessions.db").is_file());
                    assert!(!sessions.join("sessions.db.backup").exists());
                } else {
                    for key in keys {
                        assert!(sessions.join(format!("{key}.jsonl")).is_file());
                        assert!(!sessions.join(format!("{key}.jsonl.backup")).exists());
                    }
                }
            }
        }
    }
}

#[test]
fn legacy_channel_metadata_supplies_the_creation_protocol() {
    for target in NativeBackend::supported() {
        let directory = tempfile::tempdir().unwrap();
        let source = SqliteSessionBackend::new(directory.path()).unwrap();
        source
            .append(
                "telegram_bot_room_sender",
                &ChatMessage::user("channel history"),
            )
            .unwrap();
        drop(source);
        let conn =
            rusqlite::Connection::open(directory.path().join("sessions/sessions.db")).unwrap();
        conn.execute(
            "UPDATE session_metadata SET channel_id='telegram.bot' WHERE session_key='telegram_bot_room_sender'",
            [],
        )
        .unwrap();
        drop(conn);
        upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
        let pool = EventStorePool::default();
        let catalog = SessionCatalog::open(directory.path(), &pool)
            .unwrap()
            .unwrap();
        let rows = catalog.query().index_records().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].creation_source.as_deref(), Some("telegram"));
        assert_eq!(rows[0].session_id.as_str(), "telegram_bot_room_sender");
    }
}

#[test]
fn acp_public_ids_are_opaque_even_when_they_look_like_transcript_wrappers() {
    for target in NativeBackend::supported() {
        let directory = tempfile::tempdir().unwrap();
        drop(old_source(directory.path(), true, 1));
        let acp = super::legacy_acp::LegacyAcpStore::new(directory.path()).unwrap();
        for id in ["gw_fixture", "rpc_client"] {
            acp.create_session(id, "fixture", "/workspace", None)
                .unwrap();
        }
        drop(acp);
        upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
        let pool = EventStorePool::default();
        let catalog = SessionCatalog::open(directory.path(), &pool)
            .unwrap()
            .unwrap();
        let rows = catalog.query().index_records().unwrap();
        for id in ["gw_fixture", "rpc_client"] {
            let row = rows
                .iter()
                .find(|row| row.session_id.as_str() == id)
                .unwrap();
            assert_eq!(row.creation_source.as_deref(), Some("acp"));
        }
        assert!(rows.iter().any(|row| row.session_id.as_str() == "fixture"));
    }
}

#[test]
fn master_acp_gateway_cutover_preserves_newer_history_and_deletion() {
    use crate::session_repository::{SessionRepository, SessionRestore};
    use zeroclaw_api::model_provider::ConversationMessage;

    for sqlite in [false, true] {
        for target in NativeBackend::supported() {
            let directory = tempfile::tempdir().unwrap();
            let old = old_source(directory.path(), sqlite, 1);
            for id in ["gw_closed", "gw_removed"] {
                old.rewrite_messages(id, &[ChatMessage::user("stale gateway history")])
                    .unwrap();
            }
            drop(old);
            let acp = super::legacy_acp::LegacyAcpStore::new(directory.path()).unwrap();
            for id in ["fixture", "closed"] {
                acp.create_session(id, "fixture", "/workspace", None)
                    .unwrap();
                acp.append_turn(
                    id,
                    &[ConversationMessage::Chat(ChatMessage::user(
                        "newer ACP history",
                    ))],
                )
                .unwrap();
            }
            acp.mark_session_killed("closed").unwrap();
            drop(acp);
            let conn =
                rusqlite::Connection::open(directory.path().join("sessions/acp-sessions.db"))
                    .unwrap();
            conn.execute_batch(
                "CREATE TABLE acp_legacy_gateway_imports (legacy_key TEXT PRIMARY KEY NOT NULL);
                 INSERT INTO acp_legacy_gateway_imports VALUES
                     ('gw_fixture'), ('gw_closed'), ('gw_removed');
                 ALTER TABLE acp_sessions ADD COLUMN name TEXT;
                 UPDATE acp_sessions SET name='renamed session' WHERE session_uuid='fixture';",
            )
            .unwrap();
            drop(conn);

            upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
            let repo = SessionRepository::new(directory.path()).unwrap();
            let transcript = repo.load_session("fixture").unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(transcript.messages).unwrap(),
                serde_json::to_value(vec![ConversationMessage::Chat(ChatMessage::user(
                    "newer ACP history"
                ))])
                .unwrap()
            );
            assert!(matches!(
                repo.load_session_for_restore("closed").unwrap(),
                SessionRestore::Killed
            ));
            assert!(!repo.contains_session("removed").unwrap());
            assert_eq!(repo.list_sessions().unwrap().len(), 1);
            assert_eq!(
                repo.catalog()
                    .unwrap()
                    .query()
                    .index_records()
                    .unwrap()
                    .into_iter()
                    .find(|row| row.session_id.as_str() == "fixture")
                    .unwrap()
                    .title
                    .as_deref(),
                Some("renamed session")
            );
            assert!(
                directory
                    .path()
                    .join("sessions/acp-sessions.db.backup")
                    .is_file()
            );
            upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
            assert!(!repo.contains_session("removed").unwrap());
        }
    }
}
use crate::{
    session_events::upgrade::fixtures::session_store::SessionStore,
    session_events::upgrade::fixtures::sqlite::SqliteSessionBackend,
};
use zeroclaw_api::{
    model_provider::ChatMessage,
    session_events::{EventData, StoredPayloadRef},
};

#[test]
fn sqlite_message_timestamps_survive_upgrade_to_each_native_backend() {
    for target in NativeBackend::supported() {
        let directory = tempfile::tempdir().expect("directory");
        let source = SqliteSessionBackend::new(directory.path()).expect("source");
        source
            .append("gw_clocks", &ChatMessage::user("first"))
            .expect("first");
        source
            .append("gw_clocks", &ChatMessage::assistant("second"))
            .expect("second");
        let conn =
            rusqlite::Connection::open(directory.path().join("sessions/sessions.db")).expect("db");
        conn.execute("UPDATE sessions SET created_at=CASE role WHEN 'user' THEN '2020-01-02T03:04:05Z' ELSE '2021-02-03T04:05:06Z' END", []).expect("clocks");
        drop(conn);
        drop(source);
        upgrade_installation(directory.path(), target, |_| "fixture".into()).expect("upgrade");
        let store = open_event_store(directory.path(), target.name()).expect("store");
        let stream = stream_id("gw_clocks").expect("stream");
        let page = store
            .read_page(&stream, &EventCursor::beginning(stream), None, 100)
            .expect("events");
        let times = page
            .events
            .iter()
            .filter_map(|event| match &event.body.data {
                EventData::ContextProjectionCreated {
                    reason_key,
                    result_ref,
                    ..
                } if reason_key == "legacy_import" => {
                    let PayloadRead::Present(payload) =
                        store.read_payload(&result_ref.payload_id).expect("payload")
                    else {
                        panic!("context missing")
                    };
                    let value: serde_json::Value =
                        serde_json::from_slice(&payload.body).expect("context");
                    Some(
                        value["legacy_messages"]
                            .as_array()
                            .expect("messages")
                            .iter()
                            .map(|entry| entry["created_at"].as_i64().expect("time"))
                            .collect::<Vec<_>>(),
                    )
                }
                _ => None,
            })
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(times, vec![1_577_934_245_000, 1_612_325_106_000]);
    }
}

#[test]
fn legacy_timestamp_prefixes_stay_literal_during_sqlite_and_jsonl_upgrade() {
    use zeroclaw_api::session_events::context_read;
    let body =
        "[CURRENT DATE & TIME: 2001-02-03 04:05:06 UTC]\n\n[2020-01-01 00:00:00 UTC] literal";
    for sqlite in [false, true] {
        for target in NativeBackend::supported() {
            let directory = tempfile::tempdir().unwrap();
            let source = old_source(directory.path(), sqlite, 1);
            source
                .rewrite_messages("gw_fixture", &[ChatMessage::user(body)])
                .unwrap();
            drop(source);
            upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
            let store = open_event_store(directory.path(), target.name()).unwrap();
            let stream = stream_id("gw_fixture").unwrap();
            let page = store
                .read_page(&stream, &EventCursor::beginning(stream), None, 100)
                .unwrap();
            let context = page.events.iter().rev().find(|event| {
                matches!(&event.body.data, EventData::ContextProjectionCreated { reason_key, .. } if reason_key == "legacy_import")
            }).unwrap();
            let restored: Vec<_> = context_read::context_refs(store.as_ref(), context)
                .unwrap()
                .iter()
                .filter_map(|reference| {
                    context_read::resolve_message(store.as_ref(), &stream, reference).unwrap()
                })
                .collect();
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].chat_messages()[0].content, body);
            if !sqlite {
                assert!(restored[0].chat_messages()[0].timestamp.is_none());
            }
        }
    }
}

#[test]
fn legacy_tool_metadata_survives_storage_upgrade_and_context_reconstruction() {
    use zeroclaw_api::session_events::context_read;
    for sqlite in [false, true] {
        for target in NativeBackend::supported() {
            let directory = tempfile::tempdir().unwrap();
            let source = old_source(directory.path(), sqlite, 1);
            let reasoning = r#"{"thinking":"literal [IMAGE:/reason]","signature":"opaque"}"#;
            let arguments = r#"{"text":"[IMAGE:/argument]"}"#;
            let output = r#"{"content":"literal tool JSON","tool_call_id":"not-identity"}"#;
            source
                .append(
                    "gw_fixture",
                    &ChatMessage::assistant(
                        serde_json::json!({
                            "content":"checking",
                            "tool_calls":[{"id":"call-1","name":"shell","arguments":arguments}],
                            "reasoning_content":reasoning,
                        })
                        .to_string(),
                    ),
                )
                .unwrap();
            source
                .append(
                    "gw_fixture",
                    &ChatMessage {
                        timestamp: None,
                        role: "tool".into(),
                        content: serde_json::json!({
                            "tool_call_id":"call-1","name":"shell","success":false,"content":output,
                        })
                        .to_string(),
                        attachments: Vec::new(),
                        tool_calls: Vec::new(),
                        tool_result: None,
                        reasoning_content: None,
                    },
                )
                .unwrap();
            drop(source);
            upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
            let store = open_event_store(directory.path(), target.name()).unwrap();
            let stream = stream_id("gw_fixture").unwrap();
            let page = store
                .read_page(&stream, &EventCursor::beginning(stream), None, 100)
                .unwrap();
            let projection = page.events.iter().find(|event| matches!(
                &event.body.data,
                EventData::ContextProjectionCreated { reason_key, .. } if reason_key == "legacy_import"
            )).unwrap();
            let messages: Vec<_> = context_read::context_refs(store.as_ref(), projection)
                .unwrap()
                .iter()
                .filter_map(|reference| {
                    context_read::resolve_message(store.as_ref(), &stream, reference).unwrap()
                })
                .collect();
            assert_eq!(messages.len(), 3);
            // Timestamped messages retain the Chat variant because grouped
            // exchanges cannot represent their clocks. Check the typed fields
            // through the lossless projection rather than require a variant.
            let assistant = messages[1].chat_messages();
            assert_eq!(assistant.len(), 1);
            assert_eq!(assistant[0].role, "assistant");
            assert_eq!(assistant[0].content, "checking");
            assert_eq!(assistant[0].tool_calls.len(), 1);
            assert_eq!(assistant[0].tool_calls[0].id, "call-1");
            assert_eq!(assistant[0].tool_calls[0].arguments, arguments);
            assert_eq!(assistant[0].reasoning_content.as_deref(), Some(reasoning));
            assert_eq!(assistant[0].timestamp.is_some(), sqlite);
            let results = messages[2].chat_messages();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].role, "tool");
            let identity = results[0]
                .tool_result
                .as_ref()
                .expect("typed tool identity");
            assert_eq!(identity.tool_call_id, "call-1");
            assert_eq!(identity.tool_name, "shell");
            assert_eq!(identity.success, Some(false));
            assert_eq!(results[0].content, output);
            assert_eq!(results[0].timestamp.is_some(), sqlite);
        }
    }
}

fn old_source(directory: &Path, sqlite: bool, count: usize) -> Box<dyn SessionBackend> {
    let source: Box<dyn SessionBackend> = if sqlite {
        Box::new(SqliteSessionBackend::new(directory).expect("SQLite source"))
    } else {
        Box::new(SessionStore::new(directory).expect("JSONL source"))
    };
    let messages = (0..count)
        .map(|index| ChatMessage::user(format!("legacy message {index}")))
        .collect::<Vec<_>>();
    source
        .rewrite_messages("gw_fixture", &messages)
        .expect("source history");
    source
        .set_session_trim_breadcrumb("gw_fixture", true)
        .expect("trim provenance");
    if sqlite {
        source
            .set_session_agent_alias("gw_fixture", "fixture")
            .expect("attribution");
    }
    source
}

#[test]
fn acp_sessions_migrate_metadata_typed_history_context_and_checkpoints_to_standard_store() {
    use crate::session_repository::{SessionKillTransition, SessionRepository, SessionRestore};
    use zeroclaw_api::model_provider::{ConversationMessage, ToolCall, ToolResultMessage};
    use zeroclaw_api::session_events::context_read;
    for target in NativeBackend::supported() {
        let directory = tempfile::tempdir().unwrap();
        let old = super::legacy_acp::LegacyAcpStore::new(directory.path()).unwrap();
        old.create_session_with_interaction_surface(
            "live",
            "fixture",
            "/workspace",
            Some("cli"),
            Some("owner"),
        )
        .unwrap();
        let mut history: Vec<_> = (0..130)
            .map(|index| ConversationMessage::Chat(ChatMessage::user(format!("message {index}"))))
            .collect();
        history.push(ConversationMessage::AssistantToolCalls {
            text: Some("call".into()),
            tool_calls: vec![ToolCall {
                id: "call-1".into(),
                name: "read".into(),
                arguments: r#"{"token":"fixture-secret"}"#.into(),
                extra_content: None,
            }],
            reasoning_content: Some("retained reasoning token=fixture-secret".into()),
        });
        history.push(ConversationMessage::ToolResults(vec![ToolResultMessage {
            success: None,
            attachments: Vec::new(),
            session_prompt_tool_result: false,
            tool_call_id: "call-1".into(),
            content: "result api_key=fixture-secret".into(),
            tool_name: "read".into(),
        }]));
        old.append_turn("live", &history).unwrap();
        let retained = history[128..].to_vec();
        old.persist_retained_context_seed("live", &retained, true)
            .unwrap();
        old.set_token_count("live", 123).unwrap();
        let plan: Vec<zeroclaw_api::plan::PlanEntry> =
            serde_json::from_value(serde_json::json!([{"content":"audit","status":"in_progress"}]))
                .unwrap();
        old.set_plan("live", &plan).unwrap();
        old.append_event(
            "live",
            zeroclaw_log::Action::Start,
            zeroclaw_log::EventOutcome::Success,
            Some("protocol event"),
        )
        .unwrap();
        let pending = ConversationMessage::Chat(ChatMessage::assistant("partial checkpoint"));
        old.begin_turn_checkpoint("live", "interrupted-turn", std::slice::from_ref(&pending))
            .unwrap();
        let before = old.load_session("live").unwrap().unwrap();
        old.create_session("closed", "fixture", "/closed", None)
            .unwrap();
        old.mark_session_killed("closed").unwrap();
        // SQLite's Windows handle prevents renaming an open source database.
        #[cfg(windows)]
        drop(old);
        upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
        let sessions = directory.path().join("sessions");
        assert!(!sessions.join("acp-sessions.db").exists());
        assert!(sessions.join("acp-sessions.db.backup").is_file());
        let backup = fs::read(sessions.join("acp-sessions.db.backup")).unwrap();
        let current = SessionRepository::new(directory.path()).unwrap();
        let after = current.load_session("live").unwrap().unwrap();
        assert_eq!(after.principal_id, before.principal_id);
        assert_eq!(after.workspace_dir, "/workspace");
        assert_eq!(after.interaction_surface.as_deref(), Some("cli"));
        assert_eq!(after.latest_context_input_tokens, 123);
        assert_eq!(
            after.created_at.timestamp_millis(),
            before.created_at.timestamp_millis()
        );
        assert_eq!(
            after.last_activity.timestamp_millis(),
            before.last_activity.timestamp_millis()
        );
        assert_eq!(
            serde_json::to_value(after.messages).unwrap(),
            serde_json::to_value(before.retained_context.as_ref().unwrap()).unwrap()
        );
        assert_eq!(
            serde_json::to_value(current.get_plan("live").unwrap()).unwrap(),
            serde_json::to_value(plan).unwrap()
        );
        assert!(matches!(
            current.load_session_for_restore("closed").unwrap(),
            SessionRestore::Killed
        ));
        assert_eq!(current.list_sessions().unwrap().len(), 1);
        let stream = stream_id("live").unwrap();
        let store = open_event_store(directory.path(), target.name()).unwrap();
        let root = store
            .read_page(&stream, &EventCursor::beginning(stream), None, 100)
            .unwrap();
        let mut recovered = Vec::new();
        let mut checkpoint_found = false;
        for event in &root.events {
            match &event.body.data {
                EventData::ContextProjectionCreated {
                    reason_key,
                    result_ref,
                    ..
                } if reason_key == "host_seed" => {
                    let PayloadRead::Present(body) =
                        store.read_payload(&result_ref.payload_id).unwrap()
                    else {
                        panic!("context");
                    };
                    let body: serde_json::Value = serde_json::from_slice(&body.body).unwrap();
                    let current: StoredPayloadRef =
                        serde_json::from_value(body["messages_ref"].clone()).unwrap();
                    for item in context_read::context_refs(store.as_ref(), event).unwrap() {
                        if matches!(&item.source, zeroclaw_api::session_events::ContextMessageSource::Conversation {payload_ref,..} if payload_ref == &current)
                        {
                            recovered.push(
                                context_read::resolve_message(store.as_ref(), &stream, &item)
                                    .unwrap()
                                    .unwrap(),
                            );
                        }
                    }
                }
                EventData::LegacyHistoryImported {
                    source_kind,
                    import_receipt_ref,
                    ..
                } if source_kind == "legacy-acp-checkpoint" => {
                    let PayloadRead::Present(body) =
                        store.read_payload(&import_receipt_ref.payload_id).unwrap()
                    else {
                        panic!("checkpoint");
                    };
                    let body: serde_json::Value = serde_json::from_slice(&body.body).unwrap();
                    assert_eq!(body["turn_id"], "interrupted-turn");
                    let refs: Vec<zeroclaw_api::session_events::MessageRef> =
                        serde_json::from_value(body["message_refs"].clone()).unwrap();
                    let recovered =
                        context_read::resolve_message(store.as_ref(), &stream, &refs[0])
                            .unwrap()
                            .unwrap();
                    assert_eq!(
                        serde_json::to_value(recovered).unwrap(),
                        serde_json::to_value(&pending).unwrap()
                    );
                    checkpoint_found = true;
                }
                _ => {}
            }
        }
        assert!(checkpoint_found);
        assert_eq!(
            serde_json::to_value(recovered).unwrap(),
            serde_json::to_value(&history).unwrap()
        );
        let head = store.head(&stream).unwrap();
        upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
        assert_eq!(store.head(&stream).unwrap(), head);
        current.touch_session("live").unwrap();
        current
            .set_latest_context_input_tokens("live", 456)
            .unwrap();
        assert_eq!(
            current
                .load_session("live")
                .unwrap()
                .unwrap()
                .latest_context_input_tokens,
            456
        );
        #[cfg(not(windows))]
        assert!(old.append_turn("live", &[pending]).is_err());
        assert!(super::legacy_acp::LegacyAcpStore::new(directory.path()).is_err());
        assert_eq!(
            fs::read(sessions.join("acp-sessions.db.backup")).unwrap(),
            backup
        );
        assert!(!sessions.join("acp-sessions.db").exists());
        assert_eq!(
            current
                .mark_session_killed_atomic_for_owner("live", Some("other"))
                .unwrap(),
            SessionKillTransition::Missing
        );
        assert_eq!(
            current
                .mark_session_killed_atomic_for_owner("live", Some("owner"))
                .unwrap(),
            SessionKillTransition::Marked
        );
        assert!(!current.delete_session_owned("live", "other").unwrap());
        assert!(current.delete_session_owned("live", "owner").unwrap());
        assert!(!current.contains_session("live").unwrap());
    }
}

fn imported_count(directory: &Path, target: NativeBackend) -> usize {
    let catalog = installation::root_streams(directory, target).expect("catalog");
    let stream = catalog
        .get(&stream_id("fixture").expect("root stream").to_string())
        .expect("read-visible imported family");
    let store = open_event_store(directory, target.name()).expect("native store");
    let receipt = store
        .lookup_receipt(stream, &format!("legacy-family-import:{stream}"))
        .expect("receipt")
        .expect("complete import");
    let event = store
        .read_event(&receipt.event_ids[0])
        .expect("event")
        .expect("projection");
    let EventData::ContextProjectionCreated { result_ref, .. } = event.body.data else {
        panic!("projection kind");
    };
    let PayloadRead::Present(context) =
        store.read_payload(&result_ref.payload_id).expect("payload")
    else {
        panic!("context present");
    };
    assert_eq!(StoredPayloadRef::from(&context), result_ref);
    let value: serde_json::Value = serde_json::from_slice(&context.body).expect("context");
    assert_eq!(value["history_has_trim_breadcrumb"], true);
    value["legacy_messages"].as_array().expect("messages").len()
}

#[test]
fn all_legacy_sessions_upgrade_in_bounded_batches_and_only_new_format_remains() {
    for sqlite in [false, true] {
        for target in NativeBackend::supported() {
            let directory = tempfile::tempdir().expect("directory");
            let old = old_source(directory.path(), sqlite, 5001);
            #[cfg(windows)]
            drop(old);
            upgrade_installation(directory.path(), target, |_| "fixture".into())
                .expect("upgrade beyond old batch limit");
            assert_eq!(imported_count(directory.path(), target), 5001);
            #[cfg(not(windows))]
            assert!(
                old.append("gw_fixture", &ChatMessage::user("late old writer"))
                    .is_err()
            );
            #[cfg(not(windows))]
            assert!(
                old.append("another", &ChatMessage::user("new legacy family"))
                    .is_err()
            );
            let sessions = directory.path().join("sessions");
            assert!(!sessions.join("sessions.db").exists());
            assert!(!sessions.join("gw_fixture.jsonl").exists());
            assert!(!sessions.join("gw_fixture.trim_breadcrumb").exists());
            assert!(
                sessions
                    .join(if sqlite {
                        "sessions.db.backup"
                    } else {
                        "gw_fixture.jsonl.backup"
                    })
                    .is_file()
            );
            assert!(
                SqliteSessionBackend::new(directory.path()).is_err(),
                "old constructors cannot recreate an archived database"
            );
            assert!(!sessions.join("sessions.db").exists());
            let manifest = fs::read(sessions.join("session-format.json")).expect("manifest");
            assert!(manifest.len() < 1024);
            assert!(!String::from_utf8_lossy(&manifest).contains("gw_fixture"));
            upgrade_installation(directory.path(), target, |_| "fixture".into())
                .expect("idempotent startup");
            assert_eq!(imported_count(directory.path(), target), 5001);
        }
    }
}

#[test]
fn installation_upgrade_crash_worker() {
    let Ok(directory) = std::env::var("ZEROCLAW_UPGRADE_DIRECTORY") else {
        return;
    };
    let target = NativeBackend::parse(&std::env::var("ZEROCLAW_UPGRADE_TARGET").expect("target"))
        .expect("backend");
    upgrade_installation(Path::new(&directory), target, |_| "fixture".into())
        .expect("worker upgrade");
    panic!("requested interruption was not reached");
}

#[test]
fn acp_upgrade_resumes_metadata_history_chunks_and_archived_source() {
    use crate::session_repository::SessionRepository;
    use zeroclaw_api::model_provider::ConversationMessage;
    for target in NativeBackend::supported() {
        for point in [
            "legacy_acp_metadata",
            "legacy_acp_chunk",
            "installation_archived",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let old = super::legacy_acp::LegacyAcpStore::new(directory.path()).unwrap();
            old.create_session("interrupted", "fixture", "/workspace", Some("owner"))
                .unwrap();
            let messages: Vec<_> = (0..130)
                .map(|index| ConversationMessage::Chat(ChatMessage::user(format!("row {index}"))))
                .collect();
            old.append_turn("interrupted", &messages).unwrap();
            #[cfg(windows)]
            drop(old);
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "session_events::upgrade::tests::installation_upgrade_crash_worker",
                    "--nocapture",
                ])
                .env("ZEROCLAW_UPGRADE_DIRECTORY", directory.path())
                .env("ZEROCLAW_UPGRADE_TARGET", target.name())
                .env("ZEROCLAW_SESSION_CRASH_POINT", point)
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(86),
                "{target:?}/{point}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            #[cfg(not(windows))]
            assert!(old.append_turn("interrupted", &messages[..1]).is_err());
            assert!(super::legacy_acp::LegacyAcpStore::new(directory.path()).is_err());
            upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
            let restored = SessionRepository::new(directory.path())
                .unwrap()
                .load_session("interrupted")
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::to_value(restored.messages).unwrap(),
                serde_json::to_value(&messages).unwrap()
            );
            assert_eq!(restored.principal_id.as_deref(), Some("owner"));
            assert_eq!(restored.workspace_dir, "/workspace");
            assert!(!directory.path().join("sessions/acp-sessions.db").exists());
            assert!(
                directory
                    .path()
                    .join("sessions/acp-sessions.db.backup")
                    .is_file()
            );
        }
    }
}

#[test]
fn colliding_acp_and_transcript_ids_leave_both_sources_available() {
    for target in NativeBackend::supported() {
        let directory = tempfile::tempdir().expect("directory");
        let old = old_source(directory.path(), true, 1);
        drop(old);
        let acp = super::legacy_acp::LegacyAcpStore::new(directory.path()).expect("ACP source");
        acp.create_session("fixture", "fixture", "/workspace", None)
            .expect("colliding source");
        drop(acp);
        assert!(matches!(
            upgrade_installation(directory.path(), target, |_| "fixture".into()),
            Err(AppendError::InvalidReference(message))
                if message == "ACP session ID collides with another imported session"
        ));
        let sessions = directory.path().join("sessions");
        assert!(sessions.join("sessions.db").is_file());
        assert!(sessions.join("acp-sessions.db").is_file());
        assert!(!sessions.join("sessions.db.backup").exists());
        assert!(!sessions.join("acp-sessions.db.backup").exists());
        let guard = InstallationGuard::acquire(&sessions).expect("installation");
        assert!(matches!(guard.phase(), Some(FormatPhase::Upgrading { .. })));
    }
}

#[test]
fn acp_registration_completes_an_existing_native_root_with_exact_owner_once() {
    use crate::session_repository::SessionRepository;
    use zeroclaw_api::session_events::{CaptureMode, EventActor};
    for target in NativeBackend::supported() {
        let directory = tempfile::tempdir().unwrap();
        upgrade_installation(directory.path(), target, |_| "fixture".into()).unwrap();
        let stream = stream_id("registration").unwrap();
        let mut root = SessionEvent::typed(
            stream,
            EventData::SessionStarted {
                session_id: zeroclaw_api::session_events::SessionId::from("registration"),
                owning_agent: "fixture".into(),
                capture_mode: CaptureMode::Native,
                owner_principal_id: Some(zeroclaw_api::principal::PrincipalId("owner".into())),
            },
            EventActor::Principal {
                principal_id: "owner".into(),
            },
        )
        .unwrap();
        root.branch_id = Some(BranchId::parse(format!("branch-{stream}")).unwrap());
        let store = open_event_store(directory.path(), target.name()).unwrap();
        store
            .append_batch(AppendRequest {
                stream_id: stream,
                expected_head: EventCursor::beginning(stream),
                idempotency_key: "root".into(),
                events: vec![root],
                payloads: vec![],
                erasure_reference_commitment: None,
            })
            .unwrap();
        let protocol = SessionRepository::new(directory.path()).unwrap();
        let root = protocol.load_session("registration").unwrap().unwrap();
        assert_eq!(root.agent_alias, "fixture");
        assert_eq!(root.principal_id.as_deref(), Some("owner"));
        assert!(root.workspace_dir.is_empty());
        assert!(
            protocol
                .create_session(
                    "registration",
                    "acp",
                    "fixture",
                    "/workspace",
                    Some("other")
                )
                .is_err()
        );
        assert!(
            protocol
                .create_session(
                    "registration",
                    "acp",
                    "other-agent",
                    "/workspace",
                    Some("owner")
                )
                .is_err()
        );
        protocol
            .create_session_with_interaction_surface(
                "registration",
                "acp",
                "fixture",
                "/workspace",
                Some("cli"),
                Some("owner"),
            )
            .unwrap();
        let data = protocol.load_session("registration").unwrap().unwrap();
        assert_eq!(data.principal_id.as_deref(), Some("owner"));
        assert_eq!(data.workspace_dir, "/workspace");
        assert_eq!(data.interaction_surface.as_deref(), Some("cli"));
        protocol
            .create_session(
                "registration",
                "acp",
                "fixture",
                "/workspace",
                Some("owner"),
            )
            .expect("idempotent reopen");
        assert!(!directory.path().join("sessions/acp-sessions.db").exists());
    }
}

#[test]
fn interrupted_upgrade_resumes_chunks_and_partial_backup_renames() {
    for target in NativeBackend::supported() {
        for point in [
            "legacy_import_root",
            "legacy_import_chunk",
            "installation_imported",
            "installation_source_archived",
            "installation_archived",
        ] {
            let directory = tempfile::tempdir().expect("directory");
            let old = old_source(directory.path(), false, 5);
            let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
                .args([
                    "--exact",
                    "session_events::upgrade::tests::installation_upgrade_crash_worker",
                    "--nocapture",
                ])
                .env("ZEROCLAW_UPGRADE_DIRECTORY", directory.path())
                .env("ZEROCLAW_UPGRADE_TARGET", target.name())
                .env("ZEROCLAW_SESSION_CRASH_POINT", point)
                .output()
                .expect("worker");
            assert_eq!(
                output.status.code(),
                Some(86),
                "{target:?}/{point}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                old.append("gw_fixture", &ChatMessage::user("late"))
                    .is_err()
            );
            upgrade_installation(directory.path(), target, |_| "fixture".into()).expect("resume");
            assert_eq!(imported_count(directory.path(), target), 5);
            assert!(
                directory
                    .path()
                    .join("sessions/gw_fixture.jsonl.backup")
                    .exists()
            );
        }
    }
}

#[test]
fn native_sqlite_reopens_without_rewriting_events_and_future_schema_is_refused() {
    let directory = tempfile::tempdir().expect("directory");
    let store = SqliteEventStore::open(directory.path()).expect("store");
    let stream = SessionStreamId::new();
    store
        .append_batch(super::super::tests::request(&stream, "root", 0))
        .expect("root");
    let before = store
        .read_page(&stream, &EventCursor::beginning(stream), None, 10)
        .expect("before")
        .raw_events;
    drop(store);
    let path = directory.path().join("sessions/session-events.db");
    let store = SqliteEventStore::open(directory.path()).expect("reopened store");
    assert_eq!(
        before,
        store
            .read_page(&stream, &EventCursor::beginning(stream), None, 10)
            .expect("after")
            .raw_events
    );
    let conn = Connection::open(path).expect("schema");
    assert_eq!(
        conn.pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .expect("version"),
        1
    );
    conn.pragma_update(None, "user_version", 2)
        .expect("future version");
    drop(store);
    assert!(matches!(
        SqliteEventStore::open(directory.path()),
        Err(AppendError::UnsupportedSchema(_))
    ));
}

#[test]
fn legacy_history_larger_than_a_commit_and_a_single_fragment_is_preserved() {
    for target in NativeBackend::supported() {
        let directory = tempfile::tempdir().expect("directory");
        let source = SessionStore::new(directory.path()).expect("source");
        let text = "a".repeat(65 * 1024 * 1024);
        source
            .append("large", &ChatMessage::user(text.clone()))
            .expect("large source");
        upgrade_installation(directory.path(), target, |_| "fixture".into())
            .expect("bounded upgrade");
        let store = open_event_store(directory.path(), target.name()).expect("store");
        let stream = stream_id("large").expect("stream");
        let receipt = store
            .lookup_receipt(&stream, &format!("legacy-family-import:{stream}"))
            .expect("receipt")
            .expect("complete");
        let event = store
            .read_event(&receipt.event_ids[0])
            .expect("event")
            .expect("projection");
        let EventData::ContextProjectionCreated { result_ref, .. } = event.body.data else {
            panic!("projection");
        };
        let PayloadRead::Present(context) =
            store.read_payload(&result_ref.payload_id).expect("context")
        else {
            panic!("context");
        };
        let context: serde_json::Value = serde_json::from_slice(&context.body).expect("structure");
        let content_ref: StoredPayloadRef =
            serde_json::from_value(context["legacy_messages"][0]["content_ref"].clone())
                .expect("content reference");
        let PayloadRead::Present(content) = store
            .read_payload(&content_ref.payload_id)
            .expect("content")
        else {
            panic!("content");
        };
        let content: zeroclaw_api::session_events::ContentPayload =
            serde_json::from_slice(&content.body).expect("content structure");
        let mut restored = Vec::new();
        for part in content.parts {
            let zeroclaw_api::session_events::RecordedContentPart::Text { text_ref } = part else {
                panic!("text fragment");
            };
            let PayloadRead::Present(fragment) =
                store.read_payload(&text_ref.payload_id).expect("fragment")
            else {
                panic!("fragment");
            };
            restored.extend(fragment.body);
        }
        assert_eq!(restored, text.as_bytes());
        assert!(!directory.path().join("sessions/large.jsonl").exists());
        assert!(
            directory
                .path()
                .join("sessions/large.jsonl.backup")
                .exists()
        );
    }
}

#[test]
fn conflicting_sources_and_backup_collisions_leave_the_installation_fenced() {
    let directory = tempfile::tempdir().expect("directory");
    let jsonl = SessionStore::new(directory.path()).expect("JSONL");
    jsonl
        .append("conflict", &ChatMessage::user("JSONL history"))
        .expect("source");
    let sqlite = SqliteSessionBackend::new(directory.path()).expect("SQLite");
    sqlite
        .append("conflict", &ChatMessage::user("different SQLite history"))
        .expect("source");
    assert!(
        upgrade_installation(directory.path(), NativeBackend::Sqlite, |_| "fixture"
            .into())
        .is_err()
    );
    assert!(directory.path().join("sessions/conflict.jsonl").exists());
    assert!(directory.path().join("sessions/sessions.db").exists());
    assert!(
        InstallationGuard::acquire(&directory.path().join("sessions"))
            .expect("guard")
            .active()
            .is_err()
    );
    let directory = tempfile::tempdir().expect("directory");
    old_source(directory.path(), false, 3);
    let target = if cfg!(unix) {
        NativeBackend::Jsonl
    } else {
        NativeBackend::Sqlite
    };
    let backup = directory.path().join("sessions/gw_fixture.jsonl.backup");
    fs::write(&backup, b"existing backup").expect("backup");
    assert!(upgrade_installation(directory.path(), target, |_| "fixture".into()).is_err());
    assert_eq!(
        fs::read(&backup).expect("untouched backup"),
        b"existing backup"
    );
    fs::rename(backup, directory.path().join("saved.backup")).expect("resolve collision");
    upgrade_installation(directory.path(), target, |_| "fixture".into()).expect("resume");
    assert_eq!(imported_count(directory.path(), target), 3);
}

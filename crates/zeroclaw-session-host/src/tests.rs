use super::*;
use std::sync::atomic::{AtomicBool, Ordering};
use zeroclaw_api::model_provider::{ChatMessage, ConversationMessage, ToolCall, ToolResultMessage};
use zeroclaw_kernel::session::query::{PayloadSelector, SessionAccess, SessionAccessPolicy};
use zeroclaw_kernel::session::{EffectIntent, PermissionResolver, SessionError};

struct Authority(AtomicBool);

#[tokio::test]
async fn abandoned_execution_worker() {
    use zeroclaw_api::session_events::capture::*;
    let Some(path) = std::env::var_os("ZEROCLAW_SESSION_RECOVERY_FIXTURE") else {
        return;
    };
    let mut config = zeroclaw_config::schema::Config {
        data_dir: std::path::PathBuf::from(path),
        ..Default::default()
    };
    config.channels.session_backend = std::env::var("ZEROCLAW_SESSION_RECOVERY_BACKEND").unwrap();
    let live = zeroclaw_config::live::LiveConfig::new(config);
    let hub = NativeSessionHub::new(live.handle());
    let port = hub
        .open(
            "abandoned".into(),
            "rpc",
            "fixture".into(),
            PrincipalId::shared_operator(),
            Arc::new(Authority(AtomicBool::new(true))),
            ContextSnapshot {
                messages: vec![],
                history_has_trim_breadcrumb: Some(false),
            },
        )
        .await
        .unwrap();
    async fn crash_in_tool() -> anyhow::Result<String> {
        let observer = current_provider_admission()
            .unwrap()
            .admit(ProviderDispatchIntent {
                requested_route: None,
                previous_attempt_event_id: None,
                provider_ref: "fixture".into(),
                model: "fixture".into(),
                messages: vec![ChatMessage::user("run tool")],
                tools: None,
                temperature: None,
                thinking: None,
                tool_round_policy: Default::default(),
            })
            .await?;
        let arguments = PayloadRecord::json(
            "session.tool-arguments/v1",
            &serde_json::json!({"command":"fixture"}),
        )?;
        let call = PayloadRecord::json(
            "session.tool-call/v1",
            &serde_json::json!({
                "name":"shell", "provider_call_id":"call-1", "arguments_ref":StoredPayloadRef::from(&arguments),
            }),
        )?;
        let response = PayloadRecord::json(
            "session.response/v1",
            &ProviderResponsePayload {
                blocks: vec![ResponseBlock::ToolCall {
                    tool_call_ref: StoredPayloadRef::from(&call),
                }],
                completion: ContentCompletion::Complete,
                finish_evidence_ref: None,
                usage_ref: None,
                reasoning_absence: Some("not_returned".into()),
            },
        )?;
        observer
            .observe(
                EventData::ProviderAttemptCompleted {
                    response_ref: StoredPayloadRef::from(&response),
                    served_attribution_ref: None,
                    last_progress_event_id: None,
                },
                vec![arguments, call, response],
            )
            .await?;
        let tool = current_tool_admission()
            .unwrap()
            .prepare(ToolPreparationIntent {
                proposed_name: "shell".into(),
                tool_call_id: "call-1".into(),
                proposal_index: 0,
                name: "shell".into(),
                arguments: serde_json::json!({"command":"fixture"}),
                approval_requirement: "not_required".into(),
                trusted_route: serde_json::json!({}),
            })
            .await?;
        let _running = tool.start().await?;
        // Bypass Drop to exercise real process loss after the start commit.
        std::process::exit(86);
    }
    port.execute(
        EngineTurnInput {
            execution_workspace: None,
            reply_route: None,
            turn_id: TurnId::new().to_string(),
            agent_alias: Some("fixture".into()),
            ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
            parts: vec![EngineInputPart::Text("crash fixture".into())],
            provider_ref: "fixture".into(),
            model: "fixture".into(),
        },
        Box::pin(async {
            if std::env::var_os("ZEROCLAW_SESSION_RECOVERY_CHILD").is_some() {
                current_provider_admission()
                    .unwrap()
                    .begin_child(ChildDispatchIntent {
                        relation: "delegate".into(),
                        target_agent: "child".into(),
                        prompt: "child input".into(),
                        execution_mode: ChildExecutionMode::Sync,
                        task_id: None,
                    })
                    .await?
                    .execute(Box::pin(crash_in_tool()))
                    .await
            } else {
                crash_in_tool().await
            }
        }),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn discovery_recovers_crashed_root_and_child_tools_before_any_continuation() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        for child in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().to_owned();
            let output = tokio::task::spawn_blocking(move || {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                command
                    .args([
                        "--exact",
                        "tests::abandoned_execution_worker",
                        "--nocapture",
                    ])
                    .env("ZEROCLAW_SESSION_RECOVERY_FIXTURE", path)
                    .env("ZEROCLAW_SESSION_RECOVERY_BACKEND", backend);
                if child {
                    command.env("ZEROCLAW_SESSION_RECOVERY_CHILD", "1");
                }
                command.output().unwrap()
            })
            .await
            .unwrap();
            assert_eq!(
                output.status.code(),
                Some(86),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut config = zeroclaw_config::schema::Config {
                data_dir: directory.path().into(),
                ..Default::default()
            };
            config.channels.session_backend = backend.into();
            let live = zeroclaw_config::live::LiveConfig::new(config);
            let hub = NativeSessionHub::new(live.handle());
            let actor = EventActor::Principal {
                principal_id: PrincipalId::shared_operator().0,
            };
            if !child {
                let history = hub
                    .query(
                        "abandoned".into(),
                        PrincipalId::shared_operator(),
                        Arc::new(Authority(AtomicBool::new(true))),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!history.query.summary(history.stream).await.unwrap().running);
            }
            let summaries = hub
                .list(
                    actor.clone(),
                    Arc::new(Authority(AtomicBool::new(true))),
                    usize::MAX,
                )
                .await
                .unwrap();
            assert_eq!(summaries.len(), 1);
            assert!(summaries.iter().all(|summary| !summary.running));
            let catalog = SessionCatalog::open(directory.path(), &hub.stores)
                .unwrap()
                .unwrap();
            let mut unknown_tools = 0;
            let streams = catalog.query().index_records().unwrap();
            assert_eq!(streams.len(), if child { 2 } else { 1 });
            assert!(
                streams
                    .iter()
                    .all(|record| record.session_id.as_str() == "abandoned")
            );
            for record in &streams {
                let page = catalog
                    .store()
                    .read_page(
                        &record.stream_id,
                        &EventCursor::beginning(record.stream_id),
                        None,
                        256,
                    )
                    .unwrap();
                for event in &page.events {
                    if let EventData::InvocationOutcomeUnknown {
                        last_observed_event_id,
                        ..
                    } = &event.body.data
                    {
                        let observed = catalog
                            .store()
                            .read_event(last_observed_event_id)
                            .unwrap()
                            .unwrap();
                        if matches!(observed.body.data, EventData::ToolEffectStarted { .. }) {
                            unknown_tools += 1;
                        }
                    }
                }
                assert!(
                    !page.events.iter().any(|event| matches!(
                        event.body.data,
                        EventData::ToolEffectCompleted { .. }
                    ))
                );
            }
            assert_eq!(unknown_tools, 1);
            drop(catalog);
            let again = hub
                .list(
                    actor,
                    Arc::new(Authority(AtomicBool::new(true))),
                    usize::MAX,
                )
                .await
                .unwrap();
            assert_eq!(
                summaries
                    .iter()
                    .map(|summary| &summary.head)
                    .collect::<Vec<_>>(),
                again
                    .iter()
                    .map(|summary| &summary.head)
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[tokio::test]
async fn discovery_does_not_recover_an_execution_owned_by_another_host() {
    use zeroclaw_api::session_events::capture::{EngineInputPart, EngineTurnInput};
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let hub = NativeSessionHub::new(live.handle());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let port = hub
            .open(
                "live-execution".into(),
                "rpc",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .unwrap();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let turn = port.execute(
            EngineTurnInput {
                execution_workspace: None,
                reply_route: None,
                turn_id: TurnId::new().to_string(),
                agent_alias: Some("fixture".into()),
                ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
                parts: vec![EngineInputPart::Text("live input".into())],
                provider_ref: "fixture".into(),
                model: "fixture".into(),
            },
            Box::pin(async {
                started.send(()).unwrap();
                released.await.unwrap();
                Ok("completed once".into())
            }),
        );
        tokio::pin!(turn);
        tokio::select! {
            result = &mut turn => panic!("execution finished before release: {result:?}"),
            signal = ready => signal.unwrap(),
        }
        let reader = NativeSessionHub::new(live.handle());
        let actor = EventActor::Principal {
            principal_id: PrincipalId::shared_operator().0,
        };
        let summaries = reader.list(actor, authority, usize::MAX).await.unwrap();
        assert_eq!(summaries.len(), 1);
        assert!(summaries[0].running);
        release.send(()).unwrap();
        assert_eq!(turn.await.unwrap(), "completed once");
        let catalog = SessionCatalog::open(directory.path(), &hub.stores)
            .unwrap()
            .unwrap();
        let page = catalog
            .store()
            .read_page(
                &summaries[0].head.stream_id,
                &EventCursor::beginning(summaries[0].head.stream_id),
                None,
                256,
            )
            .unwrap();
        assert!(
            !page
                .events
                .iter()
                .any(|event| matches!(event.body.data, EventData::RecoveryObserved { .. }))
        );
    }
}

#[tokio::test]
async fn index_listing_filters_authority_before_limit_and_preserves_source_metadata() {
    struct OnlyVisible;
    impl SessionAccessPolicy for OnlyVisible {
        fn authorize(
            &self,
            _: &PrincipalId,
            id: &SessionStreamId,
            _: SessionAccess,
        ) -> Result<(), SessionError> {
            if *id == SessionStreamId::from("visible") {
                Ok(())
            } else {
                Err(SessionError::PermissionDenied("fixture_scope".into()))
            }
        }
    }
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let hub = NativeSessionHub::new(live.handle());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        for id in ["visible", "hidden"] {
            hub.open(
                id.into(),
                "rpc",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .unwrap();
        }
        let actor = EventActor::Principal {
            principal_id: PrincipalId::shared_operator().0,
        };
        let found = hub
            .list(actor.clone(), Arc::new(OnlyVisible), 1)
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0]
                .session_id
                .as_ref()
                .expect("logical session")
                .as_str(),
            "visible"
        );
        assert_eq!(found[0].creation_source(), Some("rpc"));
        assert!(
            hub.list(actor.clone(), authority.clone(), 0)
                .await
                .unwrap()
                .is_empty()
        );
        authority.0.store(false, Ordering::SeqCst);
        assert!(hub.list(actor, authority, 10).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn temporary_copy_restores_shared_context_hides_children_and_disappears_on_close() {
    use zeroclaw_api::session_events::capture::{
        ChildDispatchIntent, EngineInputPart, EngineTurnInput, current_provider_admission,
    };
    use zeroclaw_api::session_events::{ChildExecutionMode, context_read::CopySource};
    use zeroclaw_infra::session_events::catalog::SessionCopy;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().expect("directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let hub = NativeSessionHub::new(live.handle());
        let source_port = hub
            .open(
                "source".into(),
                "rpc",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![ConversationMessage::Chat(ChatMessage::user(
                        "shared source history",
                    ))],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("source");
        let source = CopySource {
            cursor: source_port
                .history_reader()
                .expect("reader")
                .current()
                .await
                .expect("summary")
                .head,
            branch_id: BranchId::parse(format!(
                "branch-{}",
                SessionStreamId::from_key("source").expect("source stream")
            ))
            .expect("branch"),
        };
        let id = SessionStreamId::from_key("temporary").expect("id");
        {
            let catalog = SessionCatalog::open(directory.path(), &hub.stores)
                .expect("catalog")
                .expect("native");
            catalog
                .commands()
                .create_temporary(SessionCopy {
                    session_id: &SessionId::from("temporary"),
                    source: &source,
                    creation_source: "rpc",
                    owning_agent: "fixture",
                })
                .expect("temporary copy");
        }
        let port = hub
            .open(
                "temporary".into(),
                "rpc",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority,
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("open temporary");
        let context = port
            .restore_context()
            .await
            .expect("restore")
            .expect("context");
        assert!(
            matches!(&context.messages[0], ConversationMessage::Chat(chat) if chat.content == "shared source history")
        );
        port.execute(
            EngineTurnInput {
                execution_workspace: None,
                turn_id: TurnId::new().to_string(),
                agent_alias: Some("fixture".into()),
                ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
                reply_route: None,
                parts: vec![EngineInputPart::Text("temporary prompt".into())],
                provider_ref: "fixture".into(),
                model: "fixture".into(),
            },
            Box::pin(async {
                let child = current_provider_admission()
                    .expect("admission")
                    .begin_child(ChildDispatchIntent {
                        relation: "delegate".into(),
                        target_agent: "child".into(),
                        prompt: "private child".into(),
                        execution_mode: ChildExecutionMode::Sync,
                        task_id: None,
                    })
                    .await?;
                child
                    .execute(Box::pin(async {
                        let visible =
                            zeroclaw_api::session_events::capture::current_session_execution()
                                .expect("child execution")
                                .history_reader()
                                .expect("child history reader")
                                .list(20)
                                .await?;
                        assert_eq!(visible.len(), 1);
                        assert_eq!(
                            visible[0]
                                .session_id
                                .as_ref()
                                .expect("logical session")
                                .as_str(),
                            "source"
                        );
                        Ok("temporary child result".into())
                    }))
                    .await?;
                Ok("temporary output".into())
            }),
        )
        .await
        .expect("temporary turn");
        assert_eq!(hub.sessions().await.expect("visible sessions"), ["source"]);
        let visible = port
            .history_reader()
            .expect("temporary history reader")
            .list(20)
            .await
            .expect("visible history sessions");
        assert_eq!(visible.len(), 1);
        assert_eq!(
            visible[0]
                .session_id
                .as_ref()
                .expect("logical session")
                .as_str(),
            "source"
        );
        let catalog = SessionCatalog::open(directory.path(), &hub.stores)
            .expect("catalog")
            .expect("native");
        let events = catalog
            .store()
            .read_page(&id, &EventCursor::beginning(id), None, 256)
            .expect("history")
            .events;
        let child = events
            .iter()
            .find_map(|event| match &event.body.data {
                EventData::ChildInvocationCompleted {
                    child_terminal_cursor,
                    ..
                } => Some(child_terminal_cursor.stream_id),
                _ => None,
            })
            .expect("child");
        drop(catalog);
        port.close("temporary_closed").await.expect("close");
        assert!(port.append_assistant("late output").await.is_err());
        let catalog = SessionCatalog::open(directory.path(), &hub.stores)
            .expect("catalog")
            .expect("native");
        for id in [&id, &child] {
            assert_eq!(catalog.store().head(id).expect("head").sequence, 0);
        }
        drop(catalog);
        assert!(
            hub.describe(id.to_string())
                .await
                .expect("describe")
                .is_none()
        );
        let context = source_port
            .restore_context()
            .await
            .expect("source retained")
            .expect("source context");
        assert!(
            matches!(&context.messages[0], ConversationMessage::Chat(chat) if chat.content == "shared source history")
        );
    }
}

#[tokio::test]
async fn existing_fork_resumes_after_host_restart_without_copying_history() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().expect("directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let hub = NativeSessionHub::new(live.handle());
        let port = hub
            .open(
                "branch-session".into(),
                "rpc",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![ConversationMessage::Chat(ChatMessage::user("shared input"))],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("create");
        let cursor = port
            .history_reader()
            .expect("reader")
            .current()
            .await
            .expect("summary")
            .head;
        let branch_id = BranchId::new();
        let branch = port
            .fork_branch(branch_id.clone(), cursor)
            .await
            .expect("fork");
        branch
            .append_assistant("fork output")
            .await
            .expect("branch output");
        port.append_assistant("default output")
            .await
            .expect("default output");
        drop(branch);
        drop(port);
        drop(hub);
        let hub = NativeSessionHub::new(live.handle());
        let port = hub
            .open(
                "branch-session".into(),
                "rpc",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("reopen");
        assert!(
            port.branches()
                .await
                .expect("branches")
                .contains(&branch_id)
        );
        let fork = port.resume_branch(branch_id).await.expect("resume fork");
        let restored = fork
            .restore_context()
            .await
            .expect("restore")
            .expect("context");
        let text = restored
            .messages
            .iter()
            .filter_map(|message| match message {
                ConversationMessage::Chat(chat) => Some(chat.content.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(text, ["shared input", "fork output"]);
        let reader = fork.history_reader().expect("fork reader");
        let history = reader
            .history("branch-session", 20)
            .await
            .expect("fork history")
            .expect("visible fork");
        assert_eq!(
            history
                .messages
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            ["shared input", "fork output"]
        );
        assert!(port.resume_branch(BranchId::new()).await.is_err());
        authority.0.store(false, Ordering::SeqCst);
        assert!(port.branches().await.is_err());
        assert!(fork.restore_context().await.is_err());
        assert!(reader.history("branch-session", 20).await.is_err());
    }
}

#[tokio::test]
async fn creation_source_is_preserved_on_reopen() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().expect("directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let key = "project-discussion-会话-Алиса";
        let initial = ContextSnapshot {
            messages: vec![ConversationMessage::Chat(ChatMessage::user(
                "retained context",
            ))],
            history_has_trim_breadcrumb: Some(false),
        };
        let hub = NativeSessionHub::new(live.handle());
        let port = hub
            .open(
                key.into(),
                "cron",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                initial,
            )
            .await
            .expect("create without protocol prefix");
        let stream = SessionStreamId::from_key(key.to_owned()).expect("stream");
        drop(port);
        drop(hub);

        let hub = NativeSessionHub::new(live.handle());
        let port = hub
            .open(
                key.into(),
                "rpc",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority,
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("reopen through another entrance");
        assert_eq!(
            SessionStreamId::from_key(key.to_owned()).expect("same stream"),
            stream
        );
        assert_eq!(
            hub.sessions().await.expect("sessions"),
            vec![key.to_owned()]
        );
        let restored = port
            .restore_context()
            .await
            .expect("restore")
            .expect("context");
        assert!(
            matches!(&restored.messages[0], ConversationMessage::Chat(chat) if chat.content == "retained context")
        );
        let catalog = SessionCatalog::open(directory.path(), &Default::default())
            .expect("catalog")
            .expect("native store");
        let records = catalog.query().index_records().expect("index");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].stream_id, stream);
        assert_eq!(records[0].creation_source.as_deref(), Some("cron"));
        let summaries = catalog
            .query()
            .indexed_summaries()
            .expect("indexed summaries");
        assert_eq!(summaries[0].1.creation_source(), Some("cron"));
        let store = catalog.store();
        let head = store.head(&stream).expect("head");
        let (event, payload) =
            zeroclaw_infra::session_events::installation::creation_source(stream, "rpc")
                .expect("replacement source");
        assert!(matches!(
            store.append_batch(AppendRequest {
                stream_id: stream,
                expected_head: head,
                idempotency_key: format!("replace-{}", event.event_id),
                events: vec![event],
                payloads: vec![payload],
                erasure_reference_commitment: None,
            }),
            Err(AppendError::InvalidReference(_))
        ));
        assert_eq!(store.head(&stream).expect("unchanged head"), head);
    }
}

#[tokio::test]
async fn ttl_expiry_reopens_same_family_with_history() {
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().expect("directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let hub = NativeSessionHub::new(live.handle());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let port = hub
            .open(
                "gw_expired".into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![ConversationMessage::Chat(ChatMessage::user("old history"))],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("old session");
        drop(port);
        assert_eq!(
            hub.archive_stale("test", i64::MAX).await.expect("expire"),
            1
        );
        let resumed = hub
            .open(
                "gw_expired".into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("resume session");
        let restored = resumed
            .restore_context()
            .await
            .expect("context")
            .expect("history");
        assert!(
            matches!(&restored.messages[0], ConversationMessage::Chat(chat) if chat.content == "old history")
        );
        assert_eq!(
            hub.sessions().await.expect("one logical family"),
            vec!["gw_expired"]
        );
        drop(resumed);
        drop(hub);
        let reopened = NativeSessionHub::new(live.handle());
        let empty = ContextSnapshot {
            messages: vec![],
            history_has_trim_breadcrumb: Some(false),
        };
        let resumed = reopened
            .open(
                "gw_expired".into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                empty.clone(),
            )
            .await
            .expect("resume after restart");
        assert!(
            matches!(&resumed.restore_context().await.expect("restored").expect("context").messages[0], ConversationMessage::Chat(chat) if chat.content == "old history")
        );
        resumed
            .close("explicit_close")
            .await
            .expect("explicit close");
        drop(resumed);
        assert!(
            reopened
                .open(
                    "gw_expired".into(),
                    "test",
                    "fixture".into(),
                    PrincipalId::shared_operator(),
                    authority.clone(),
                    empty.clone()
                )
                .await
                .is_err()
        );
        let ordinary = reopened
            .open(
                "gw_resume-project".into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                empty,
            )
            .await
            .expect("client chosen id is ordinary");
        drop(ordinary);
    }
}

#[test]
fn historical_owner_resolution_uses_routing_and_preserves_ambiguity() {
    let mut config = zeroclaw_config::schema::Config::default();
    assert_eq!(legacy_session_owner(&config, None), "legacy-unattributed");
    config.agents.insert("alpha".into(), Default::default());
    assert_eq!(legacy_session_owner(&config, None), "alpha");
    config.agents.insert(
        "beta".into(),
        zeroclaw_config::schema::AliasedAgentConfig {
            channels: vec!["matrix.fixture".into()],
            ..Default::default()
        },
    );
    assert_eq!(legacy_session_owner(&config, None), "legacy-unattributed");
    assert_eq!(
        legacy_session_owner(&config, Some("matrix.fixture")),
        "beta"
    );
    config.agents.get_mut("beta").expect("beta").enabled = false;
    assert_eq!(
        legacy_session_owner(&config, Some("matrix.fixture")),
        "alpha"
    );
}

#[tokio::test]
async fn session_listing_waits_for_installation_without_blocking_reactor() {
    let directory = tempfile::tempdir().expect("directory");
    let config = zeroclaw_config::schema::Config {
        data_dir: directory.path().into(),
        ..Default::default()
    };
    let live = zeroclaw_config::live::LiveConfig::new(config);
    let hub = NativeSessionHub::new(live.handle());
    hub.sessions().await.expect("ready installation");
    let sessions = directory.path().join("sessions");
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = InstallationGuard::acquire(&sessions).expect("installation lock");
        locked_tx.send(()).expect("announce lock");
        // A regression must release the lock even if the sole reactor blocks.
        let _ = release_rx.recv_timeout(std::time::Duration::from_secs(2));
    });
    locked_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("lock acquired");
    let resolution = hub.sessions();
    tokio::pin!(resolution);
    let started = std::time::Instant::now();
    tokio::select! {
        result = &mut resolution => panic!("resolution bypassed the held installation lock: {result:?}"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(30)) => {}
    }
    let reactor_delay = started.elapsed();
    let _ = release_tx.send(());
    holder.join().expect("lock holder");
    assert!(resolution.await.expect("session listing").is_empty());
    assert!(
        reactor_delay < std::time::Duration::from_secs(1),
        "installation wait blocked the reactor for {reactor_delay:?}"
    );
}

#[tokio::test]
async fn waiting_for_one_family_does_not_block_another_family() {
    let directory = tempfile::tempdir().expect("directory");
    let config = zeroclaw_config::schema::Config {
        data_dir: directory.path().into(),
        ..Default::default()
    };
    let live = zeroclaw_config::live::LiveConfig::new(config);
    let hub = NativeSessionHub::new(live.handle());
    let authority = Arc::new(Authority(AtomicBool::new(true)));
    let initial = ContextSnapshot {
        messages: vec![],
        history_has_trim_breadcrumb: Some(false),
    };
    let first = hub
        .open(
            "first".into(),
            "test",
            "fixture".into(),
            PrincipalId::shared_operator(),
            authority.clone(),
            initial.clone(),
        )
        .await
        .expect("first");
    let slot = hub
        .owners
        .lock()
        .await
        .get(&(directory.path().into(), "first".into()))
        .cloned()
        .expect("slot");
    let held = slot.lock().await;
    let waiting = hub.open(
        "first".into(),
        "test",
        "fixture".into(),
        PrincipalId::shared_operator(),
        authority.clone(),
        initial.clone(),
    );
    tokio::pin!(waiting);
    let other = tokio::select! {
        _ = &mut waiting => panic!("same-family initialization must wait"),
        result = tokio::time::timeout(std::time::Duration::from_secs(5), hub.open("second".into(), "test", "fixture".into(), PrincipalId::shared_operator(), authority, initial)) => result.expect("independent family is not blocked").expect("second"),
    };
    drop(held);
    let resumed = waiting.await.expect("same owner reused");
    drop((first, other, resumed));
}

#[tokio::test]
async fn upgrade_is_read_visible_and_retention_preserves_history_and_imported_activity() {
    use zeroclaw_infra::session_events::upgrade::fixtures::session_backend::SessionBackend;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().expect("directory");
        let legacy =
            zeroclaw_infra::session_events::upgrade::fixtures::sqlite::SqliteSessionBackend::new(
                directory.path(),
            )
            .expect("legacy");
        for family in ["gw_expired", "channel_retained"] {
            legacy
                .append(family, &ChatMessage::user("historical input"))
                .expect("history");
            legacy
                .set_session_agent_alias(family, "fixture")
                .expect("alias");
        }
        let original = legacy.get_session_metadata("gw_expired").expect("metadata");
        std::thread::sleep(std::time::Duration::from_millis(5));
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let hub = NativeSessionHub::new(live.handle());
        assert_eq!(
            hub.sessions().await.expect("upgrade and enumerate").len(),
            2
        );
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let query = hub
            .query(
                "expired".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
            )
            .await
            .expect("query")
            .expect("imported family");
        let summary = query.query.summary(query.stream).await.expect("summary");
        assert_eq!(summary.created_at, original.created_at.timestamp_millis());
        assert_eq!(
            summary.last_activity,
            original.last_activity.timestamp_millis()
        );
        assert_eq!(
            hub.archive_stale("gateway", summary.last_activity + 1)
                .await
                .expect("retention"),
            1
        );
        let successor = "expired".to_owned();
        let continuation = hub
            .open(
                successor.clone(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("open migrated TTL continuation");
        drop(continuation);
        let query = hub
            .query(
                "expired".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
            )
            .await
            .expect("query")
            .expect("archived family");
        assert!(
            !query
                .query
                .summary(query.stream)
                .await
                .expect("TTL keeps session open")
                .closed
        );
        assert_eq!(
            query
                .query
                .message_page(query.stream, None, 20)
                .await
                .expect("preserved history")
                .messages[0]
                .text,
            "historical input"
        );
        let retained = hub
            .query(
                "channel_retained".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
            )
            .await
            .expect("query")
            .expect("retained");
        assert!(
            !retained
                .query
                .summary(retained.stream)
                .await
                .expect("summary")
                .closed
        );
        let port = hub
            .open(
                "gw_active".into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority,
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("active owner");
        assert_eq!(
            hub.archive_stale("test", i64::MAX)
                .await
                .expect("active owner skipped"),
            0
        );
        drop(port);
        assert_eq!(
            hub.archive_stale("test", i64::MAX)
                .await
                .expect("idle owner released"),
            1
        );
        assert!(
            legacy
                .append("new_legacy", &ChatMessage::user("late"))
                .is_err()
        );
        assert!(!directory.path().join("sessions/sessions.db").exists());
    }
}

#[tokio::test]
async fn imported_message_identities_survive_first_context_replacement_and_reader_revocation() {
    use zeroclaw_infra::session_events::upgrade::fixtures::session_backend::SessionBackend;
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().expect("directory");
        let legacy =
            zeroclaw_infra::session_events::upgrade::fixtures::sqlite::SqliteSessionBackend::new(
                directory.path(),
            )
            .expect("legacy");
        for index in 0..8 {
            legacy
                .append("imported", &ChatMessage::user(format!("message {index}")))
                .expect("history");
        }
        legacy
            .set_session_agent_alias("imported", "fixture")
            .expect("alias");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().into(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let hub = NativeSessionHub::new(live.handle());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let port = hub
            .open(
                "imported".into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("open imported");
        let reader = port.history_reader().expect("native reader");
        let before = reader
            .history("imported", 20)
            .await
            .expect("history")
            .expect("visible");
        let snapshot = port
            .restore_context()
            .await
            .expect("imported context")
            .expect("persisted context");
        assert_eq!(snapshot.messages.len(), 8);
        port.replace_context(snapshot, "imported_context_roundtrip")
            .await
            .expect("replace context");
        let after = reader
            .history("imported", 20)
            .await
            .expect("history")
            .expect("visible");
        assert_eq!(
            before
                .messages
                .iter()
                .map(|message| &message.message_id)
                .collect::<Vec<_>>(),
            after
                .messages
                .iter()
                .map(|message| &message.message_id)
                .collect::<Vec<_>>()
        );
        assert_eq!(reader.current().await.expect("current").message_count, 8);
        authority.0.store(false, Ordering::SeqCst);
        assert!(reader.current().await.is_err());
        assert!(reader.list(20).await.is_err());
        assert!(reader.history("imported", 20).await.is_err());
    }
}
impl SessionAccessPolicy for Authority {
    fn authorize(
        &self,
        _: &PrincipalId,
        _: &SessionStreamId,
        _: SessionAccess,
    ) -> Result<(), SessionError> {
        if self.0.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(SessionError::PermissionDenied("fixture_revoked".into()))
        }
    }
}
impl PermissionResolver for Authority {
    fn child_authority(
        &self,
        _: &str,
        _: &SessionStreamId,
    ) -> Result<Arc<dyn EngineSessionAuthority>, SessionError> {
        Ok(Arc::new(Authority(AtomicBool::new(
            self.0.load(Ordering::SeqCst),
        ))))
    }
    fn authorize(&self, intent: &EffectIntent) -> Result<(), SessionError> {
        SessionAccessPolicy::authorize(
            self,
            &PrincipalId::shared_operator(),
            &intent.stream_id,
            SessionAccess::Write,
        )
    }
    fn authorize_context(
        &self,
        stream: &SessionStreamId,
        _: &BranchId,
    ) -> Result<(), SessionError> {
        SessionAccessPolicy::authorize(
            self,
            &PrincipalId::shared_operator(),
            stream,
            SessionAccess::Write,
        )
    }
}

#[cfg(unix)]
#[tokio::test]
async fn drained_family_migration_preserves_derived_streams_and_receipts_in_both_directions() {
    use zeroclaw_api::session_events::capture::{
        ChildDispatchIntent, EngineInputPart, EngineTurnInput, current_provider_admission,
    };
    use zeroclaw_infra::session_events::{
        migration::migrate_installation, scoped::ScopedEventStore,
    };
    for (backend, target) in [
        ("sqlite", NativeBackend::Jsonl),
        ("jsonl", NativeBackend::Sqlite),
    ] {
        let directory = tempfile::tempdir().expect("directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let hub = NativeSessionHub::new(live.handle());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let port = hub
            .open(
                "child-fixture".into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority,
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("open");
        let input = EngineTurnInput {
            execution_workspace: None,
            turn_id: TurnId::new().to_string(),
            agent_alias: Some("fixture".into()),
            ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
            reply_route: None,
            parts: vec![EngineInputPart::Text("parent".into())],
            provider_ref: "fixture".into(),
            model: "fixture".into(),
        };
        port.execute(
            input,
            Box::pin(async {
                let child = current_provider_admission()
                    .expect("capture")
                    .begin_child(ChildDispatchIntent {
                        relation: "delegate".into(),
                        target_agent: "child".into(),
                        prompt: "child input".into(),
                        execution_mode: ChildExecutionMode::Sync,
                        task_id: Some("fixture-task".into()),
                    })
                    .await?;
                child
                    .execute(Box::pin(async { Ok("child answer".into()) }))
                    .await?;
                Ok("parent answer".into())
            }),
        )
        .await
        .expect("turn");
        drop(port);
        drop(hub);
        let stream =
            zeroclaw_api::session_events::SessionStreamId::from_key(("child-fixture").to_owned())
                .expect("root");
        let source = ScopedEventStore::open(directory.path(), "child-fixture").expect("source");
        let parent = source
            .read_page(&stream, &EventCursor::beginning(stream), None, 256)
            .expect("parent");
        let terminal = parent
            .events
            .iter()
            .find_map(|event| match &event.body.data {
                EventData::ChildInvocationCompleted {
                    child_terminal_cursor,
                    ..
                } => Some(*child_terminal_cursor),
                _ => None,
            })
            .expect("child terminal");
        let child = source
            .read_page(
                &terminal.stream_id,
                &EventCursor::beginning(terminal.stream_id),
                None,
                256,
            )
            .expect("child");
        let root_receipt = source
            .lookup_receipt(&stream, &format!("native-session-create:{stream}"))
            .expect("receipt");
        let child_start = child.events.first().expect("derived start");
        let hub = NativeSessionHub::new(live.handle());
        let descriptor = hub
            .describe(terminal.stream_id.to_string())
            .await
            .expect("describe derived session")
            .expect("child descriptor");
        assert_eq!(descriptor.owning_agent, "fixture");
        assert_eq!(descriptor.owner, Some(PrincipalId::shared_operator().0));
        assert!(
            hub.sessions()
                .await
                .expect("session list")
                .contains(&"child-fixture".to_owned())
        );
        drop(hub);
        assert_eq!(child_start.body.kind(), EventKind::DerivedSessionStarted);
        assert!(
            parent
                .events
                .iter()
                .any(|event| Some(&event.event_id) == child_start.causation_id.as_ref())
        );
        drop(source);
        migrate_installation(directory.path(), target).expect("migration");
        let migrated = ScopedEventStore::open(directory.path(), "child-fixture").expect("target");
        let after = migrated
            .read_page(&stream, &EventCursor::beginning(stream), None, 256)
            .expect("parent after");
        let child_after = migrated
            .read_page(
                &terminal.stream_id,
                &EventCursor::beginning(terminal.stream_id),
                None,
                256,
            )
            .expect("child after");
        assert_eq!(parent.raw_events, after.raw_events);
        assert_eq!(child.raw_events, child_after.raw_events);
        assert_eq!(
            root_receipt,
            migrated
                .lookup_receipt(&stream, &format!("native-session-create:{stream}"))
                .expect("target receipt")
        );
    }
}
impl EngineSessionAuthority for Authority {
    fn execution_binding(
        &self,
        _: &zeroclaw_api::session_events::capture::EngineTurnInput,
    ) -> Result<PayloadRecord, SessionError> {
        self.maintenance_binding()
    }
    fn maintenance_binding(&self) -> Result<PayloadRecord, SessionError> {
        PayloadRecord::json(
            "session.execution-binding/v1",
            &serde_json::json!({"source":"fixture"}),
        )
        .map_err(|error| AppendError::from(error).into())
    }
    fn diagnostic(&self, error: &anyhow::Error) -> Option<String> {
        Some(error.to_string())
    }
}

#[tokio::test]
async fn family_startup_resumes_root_and_derived_erasure_without_reexecuting_work() {
    use zeroclaw_api::session_events::capture::{
        ChildDispatchIntent, EngineInputPart, EngineTurnInput, current_provider_admission,
    };
    use zeroclaw_infra::session_events::scoped::ScopedEventStore;

    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::tempdir().expect("directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let live = zeroclaw_config::live::LiveConfig::new(config);
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let hub = NativeSessionHub::new(live.handle());
        let family = "erasure-family-fixture";
        let port = hub
            .open(
                family.into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: Some(false),
                },
            )
            .await
            .expect("open family");
        port.execute(
            EngineTurnInput {
                execution_workspace: None,
                turn_id: TurnId::new().to_string(),
                agent_alias: Some("fixture".into()),
                ingress: zeroclaw_api::ingress::IngressContext::agent_direct(),
                reply_route: None,
                parts: vec![EngineInputPart::Text("parent".into())],
                provider_ref: "fixture".into(),
                model: "fixture".into(),
            },
            Box::pin(async {
                let child = current_provider_admission()
                    .expect("capture")
                    .begin_child(ChildDispatchIntent {
                        relation: "delegate".into(),
                        target_agent: "child".into(),
                        prompt: "child input".into(),
                        execution_mode: ChildExecutionMode::Sync,
                        task_id: None,
                    })
                    .await?;
                child
                    .execute(Box::pin(async { Ok("child answer".into()) }))
                    .await?;
                Ok("parent answer".into())
            }),
        )
        .await
        .expect("complete parent and child");
        drop(port);
        drop(hub);
        let store: Arc<dyn SessionEventStore> =
            Arc::new(ScopedEventStore::open(directory.path(), family).expect("family store"));
        let root = zeroclaw_api::session_events::SessionStreamId::from_key((family).to_owned())
            .expect("root stream");
        let before = store
            .read_page(&root, &EventCursor::beginning(root), None, 256)
            .expect("parent history");
        let child = before
            .events
            .iter()
            .find_map(|event| match &event.body.data {
                EventData::ChildInvocationCompleted {
                    child_terminal_cursor,
                    ..
                } => Some(child_terminal_cursor.stream_id),
                _ => None,
            })
            .expect("derived stream");
        let owner = SessionCoordinator::new(store.clone());
        let mut pending = Vec::new();
        for stream in [root, child] {
            let text = PayloadRecord::new(
                PayloadId::new(),
                "session.text/v1".into(),
                b"erasable metadata".to_vec(),
            )
            .expect("text");
            let target = StoredPayloadRef::from(&text);
            let metadata = SessionEvent::typed(
                stream,
                EventData::SessionMetadataChanged {
                    field: "title".into(),
                    new_value_ref: target.clone(),
                },
                EventActor::default(),
            )
            .expect("metadata");
            let metadata_id = metadata.event_id.clone();
            owner
                .append(AppendRequest {
                    stream_id: stream,
                    expected_head: store.head(&stream).expect("head"),
                    idempotency_key: format!("erasure-fixture-metadata:{stream}"),
                    events: vec![metadata],
                    payloads: vec![text],
                    erasure_reference_commitment: None,
                })
                .expect("metadata append");
            let (_, commitment) = store
                .erasure_scope(std::slice::from_ref(&target))
                .expect("authorized fixture scope");
            let intent = SessionEvent::typed(
                stream,
                EventData::PayloadErasureRequested {
                    targets: vec![target.clone()],
                    reason_category: "operator_requested".into(),
                },
                EventActor::Principal {
                    principal_id: PrincipalId::shared_operator().0,
                },
            )
            .expect("intent");
            owner
                .append(AppendRequest {
                    stream_id: stream,
                    expected_head: store.head(&stream).expect("head"),
                    idempotency_key: format!("erasure-fixture-intent:{stream}"),
                    events: vec![intent],
                    payloads: vec![],
                    erasure_reference_commitment: Some(commitment),
                })
                .expect("durable intent before process loss");
            pending.push((
                stream,
                metadata_id,
                target,
                store.head(&stream).expect("pending head"),
            ));
        }
        drop(owner);
        let hub = NativeSessionHub::new(live.handle());
        authority.0.store(false, Ordering::SeqCst);
        assert!(
            hub.open(
                family.into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: None
                }
            )
            .await
            .is_err()
        );
        for (stream, _, target, head) in &pending {
            assert_eq!(
                store.head(stream).expect("unauthorized unchanged head"),
                *head
            );
            assert!(matches!(
                store
                    .read_payload(&target.payload_id)
                    .expect("still pending"),
                PayloadRead::ErasurePending
            ));
        }
        authority.0.store(true, Ordering::SeqCst);
        let port = hub
            .open(
                family.into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority.clone(),
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: None,
                },
            )
            .await
            .expect("production startup cleanup");
        for (stream, metadata_id, target, head) in pending {
            assert_eq!(
                store.head(&stream).expect("one confirmation").sequence,
                head.sequence + 1
            );
            assert!(
                store
                    .read_event(&metadata_id)
                    .expect("identity read")
                    .is_some()
            );
            assert!(matches!(
                store.read_payload(&target.payload_id).expect("cleaned"),
                PayloadRead::Redacted
            ));
            if backend == "jsonl" {
                assert!(
                    !directory
                        .path()
                        .join("sessions/session-events-jsonl/payloads")
                        .join(format!("{}.bin", target.payload_id))
                        .exists()
                );
            }
        }
        let after = store
            .read_page(&root, &EventCursor::beginning(root), None, 256)
            .expect("after cleanup");
        assert_eq!(
            before
                .events
                .iter()
                .filter(|event| event.body.kind() == EventKind::ChildInvocationRequested)
                .count(),
            after
                .events
                .iter()
                .filter(|event| event.body.kind() == EventKind::ChildInvocationRequested)
                .count()
        );
        let head = store.head(&root).expect("completed root head");
        let repeated = hub
            .open(
                family.into(),
                "test",
                "fixture".into(),
                PrincipalId::shared_operator(),
                authority,
                ContextSnapshot {
                    messages: vec![],
                    history_has_trim_breadcrumb: None,
                },
            )
            .await
            .expect("repeat open");
        assert_eq!(store.head(&root).expect("stable head"), head);
        drop(repeated);
        drop(port);
    }
}

#[tokio::test]
async fn host_seed_preserves_canonical_context_and_stable_public_ids_without_reasoning_disclosure()
{
    for backend in zeroclaw_infra::session_events::installation::NativeBackend::supported_names() {
        let directory = tempfile::TempDir::new().expect("directory");
        let mut config = zeroclaw_config::schema::Config {
            data_dir: directory.path().to_owned(),
            ..Default::default()
        };
        config.channels.session_backend = backend.into();
        let config = zeroclaw_config::live::LiveConfig::new(config);
        let hub = NativeSessionHub::new(config.handle());
        let authority = Arc::new(Authority(AtomicBool::new(true)));
        let principal = PrincipalId::shared_operator();
        let snapshot = ContextSnapshot {
            messages: vec![
                ConversationMessage::Chat(ChatMessage::system("private system")),
                ConversationMessage::Chat(ChatMessage::user("read")),
                ConversationMessage::AssistantToolCalls {
                    text: Some("checking".into()),
                    tool_calls: vec![ToolCall {
                        id: "call-1".into(),
                        name: "file_read".into(),
                        arguments: "{}".into(),
                        extra_content: Some(
                            serde_json::json!({"thought_signature":"private signature"}),
                        ),
                    }],
                    reasoning_content: Some("private reasoning".into()),
                },
                ConversationMessage::ToolResults(vec![ToolResultMessage {
                    success: None,
                    attachments: Vec::new(),
                    session_prompt_tool_result: false,
                    tool_call_id: "call-1".into(),
                    tool_name: "file_read".into(),
                    content: "bytes".into(),
                }]),
                ConversationMessage::Chat(ChatMessage::assistant("done")),
            ],
            history_has_trim_breadcrumb: Some(true),
        };
        let port = hub
            .open(
                "seed-fixture".into(),
                "test",
                "fixture".into(),
                principal.clone(),
                authority.clone(),
                snapshot.clone(),
            )
            .await
            .expect("open");
        let restored = port
            .restore_context()
            .await
            .expect("restore")
            .expect("context");
        assert_eq!(
            canonical_json(&restored).expect("json"),
            canonical_json(&snapshot).expect("json")
        );
        let native = hub
            .query("seed-fixture".into(), principal.clone(), authority.clone())
            .await
            .expect("query")
            .expect("family");
        let first = native
            .query
            .messages(native.stream)
            .await
            .expect("messages");
        assert_eq!(
            first
                .iter()
                .map(|message| message.text.as_str())
                .collect::<Vec<_>>(),
            vec!["read", "done"]
        );
        let last = native
            .query
            .message_page(native.stream, None, 1)
            .await
            .expect("page");
        assert_eq!(last.messages[0].message_id, first[1].message_id);
        let prior = native
            .query
            .message_page(native.stream, last.next_cursor, 1)
            .await
            .expect("prior");
        assert_eq!(prior.messages[0].message_id, first[0].message_id);
        let page = native
            .query
            .read_page(
                native.stream,
                EventCursor::beginning(native.stream),
                None,
                20,
            )
            .await
            .expect("events");
        let context = page
            .events
            .iter()
            .find(|event| matches!(event.body.data, EventData::ContextProjectionCreated { .. }))
            .expect("projection");
        assert!(
            native
                .query
                .read_payload(
                    native.stream,
                    PayloadSelector {
                        event_sequence: context.sequence,
                        reference_path: vec![0, 0]
                    }
                )
                .await
                .is_err()
        );
        drop(port);
        drop(native);
        drop(hub);
        let hub = NativeSessionHub::new(config.handle());
        let native = hub
            .query("seed-fixture".into(), principal, authority.clone())
            .await
            .expect("cold query")
            .expect("family");
        let second = native
            .query
            .messages(native.stream)
            .await
            .expect("cold messages");
        assert_eq!(
            first
                .iter()
                .map(|message| &message.message_id)
                .collect::<Vec<_>>(),
            second
                .iter()
                .map(|message| &message.message_id)
                .collect::<Vec<_>>()
        );
        let store: Arc<dyn SessionEventStore> = Arc::new(
            zeroclaw_infra::session_events::scoped::ScopedEventStore::open(
                directory.path(),
                "seed-fixture",
            )
            .expect("store"),
        );
        let owner = Arc::new(SessionCoordinator::new(store.clone()));
        let events = native
            .query
            .read_page(
                native.stream,
                EventCursor::beginning(native.stream),
                None,
                100,
            )
            .await
            .expect("events");
        let context = events
            .events
            .iter()
            .find_map(|event| match &event.body.data {
                EventData::ContextProjectionCreated { result_ref, .. } => Some(result_ref),
                _ => None,
            })
            .expect("context");
        let PayloadRead::Present(context) = store.read_payload(&context.payload_id).expect("read")
        else {
            panic!("present")
        };
        let value: serde_json::Value = serde_json::from_slice(&context.body).expect("context");
        let target: StoredPayloadRef =
            serde_json::from_value(value["messages_ref"].clone()).expect("ref");
        let intent = SessionEvent::typed(
            native.stream,
            EventData::PayloadErasureRequested {
                targets: vec![target],
                reason_category: "operator_requested".into(),
            },
            EventActor::Principal {
                principal_id: PrincipalId::shared_operator().0,
            },
        )
        .expect("intent");
        owner
            .request_erasure(
                PrincipalId::shared_operator(),
                authority.clone(),
                AppendRequest {
                    stream_id: native.stream,
                    expected_head: store.head(&native.stream).expect("head"),
                    idempotency_key: "erase-host-seed".into(),
                    events: vec![intent],
                    payloads: vec![],
                    erasure_reference_commitment: None,
                },
            )
            .await
            .expect("erase");
        let descriptor = hub
            .describe("seed-fixture".into())
            .await
            .expect("metadata survives seed erasure")
            .expect("retained family");
        assert_eq!(descriptor.stream, native.stream);
        let catalog = zeroclaw_infra::session_events::catalog::SessionCatalog::open(
            directory.path(),
            &Default::default(),
        )
        .expect("catalog")
        .expect("native installation");
        assert_eq!(
            catalog
                .query()
                .summary(&native.stream)
                .expect("metadata and count survive erasure")
                .expect("session")
                .message_count,
            2
        );
        drop(catalog);
        let erased = native
            .query
            .messages(native.stream)
            .await
            .expect("erased seed history");
        assert_eq!(erased.len(), 2);
        for (original, erased) in first.iter().zip(&erased) {
            assert_eq!(erased.message_id, original.message_id);
            assert_eq!(erased.role, original.role);
            assert!(erased.text.is_empty());
            assert_eq!(
                erased.unavailable_parts[0].disposition,
                payloads::PayloadDisposition::Redacted
            );
        }
        let old_page = native
            .query
            .message_page(native.stream, prior.next_cursor, 1)
            .await
            .expect("erased seed page");
        assert!(old_page.messages[0].text.is_empty());
        authority.0.store(false, Ordering::SeqCst);
        assert!(native.query.messages(native.stream).await.is_err());
    }
}

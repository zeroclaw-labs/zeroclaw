use anyhow::Result;
use tempfile::{TempDir, tempdir};
use zeroclaw_config::{
    multi_agent::{AgentMemoryConfig, MemoryBackendKind},
    schema::{AliasedAgentConfig, Config},
};
use zeroclaw_memory::{create_memory_for_agent, create_memory_from_config};

fn fixture(dir: &TempDir) -> Config {
    let mut cfg = Config {
        data_dir: dir.path().join("data"),
        config_path: dir.path().join("config.toml"),
        ..Config::default()
    };
    cfg.memory.backend = "turso".into();
    for alias in ["alpha", "beta"] {
        cfg.agents.insert(
            alias.into(),
            AliasedAgentConfig {
                memory: AgentMemoryConfig {
                    backend: MemoryBackendKind::Turso,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    }
    cfg
}

/// Follow one note through the production factory, across a closed and reopened store.
#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn owner_recalls_stored_note_after_reopen_but_neighbor_does_not() -> Result<()> {
    use zeroclaw_memory::MemoryCategory::Core;
    let dir = tempdir()?;
    let cfg = fixture(&dir);
    let owner = create_memory_for_agent(&cfg, "alpha", None).await?;
    owner.store("shelf", "copper lantern", Core, None).await?;
    let id = owner.get("shelf").await?.expect("stored note").id;
    drop(owner);

    let owner = create_memory_for_agent(&cfg, "alpha", None).await?;
    let neighbor = create_memory_for_agent(&cfg, "beta", None).await?;
    let hits = owner.recall("lantern", 1, None, None, None).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(
        (hits[0].id.as_str(), hits[0].content.as_str()),
        (id.as_str(), "copper lantern")
    );
    assert!(
        neighbor
            .recall("lantern", 1, None, None, None)
            .await?
            .is_empty()
    );
    assert!(cfg.data_dir.join("turso-memory/memory.db").is_file());
    assert!(!cfg.data_dir.join("memory/brain.db").exists());
    Ok(())
}

#[test]
fn journal_mode_defaults_to_mvcc_and_rejects_unknown_values() -> Result<()> {
    use zeroclaw_config::schema::{MemoryConfig, TursoJournalMode};
    assert_eq!(
        MemoryConfig::default().turso_journal_mode,
        TursoJournalMode::Mvcc
    );
    assert_eq!(
        toml::from_str::<MemoryConfig>("")?.turso_journal_mode,
        TursoJournalMode::Mvcc
    );
    assert!(toml::from_str::<MemoryConfig>(r#"turso_journal_mode = "off""#).is_err());
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn configured_journal_is_used_for_writes_and_checked_on_reopen() -> Result<()> {
    use zeroclaw_config::schema::MemoryConfig;
    use zeroclaw_memory::MemoryCategory::Core;
    for (mode, other) in [("wal", "mvcc"), ("mvcc", "wal")] {
        let dir = tempdir()?;
        let mut cfg = fixture(&dir);
        let memory_config = |journal: &str| {
            toml::from_str::<MemoryConfig>(&format!(
                "backend = 'turso'\nturso_journal_mode = '{journal}'"
            ))
        };
        cfg.memory = memory_config(mode)?;
        let owner = create_memory_for_agent(&cfg, "alpha", None).await?;
        owner.store("shelf", "blue spruce", Core, None).await?;
        let id = owner.get("shelf").await?.unwrap().id;
        owner.store("shelf", "copper lantern", Core, None).await?;
        drop(owner);

        cfg.memory = memory_config(other)?;
        let err = zeroclaw_memory::open_required_service_memory(&cfg)
            .await
            .err()
            .expect("mismatch");
        assert!(format!("{err:#}").contains(&format!(
            "store uses journal_mode={mode}, but memory.turso_journal_mode={other}"
        )));
        {
            // Check the engine itself, not the configured or requested value.
            let path = cfg.data_dir.join("turso-memory/memory.db");
            let engine = turso::Builder::new_local(path.to_str().unwrap())
                .experimental_index_method(true)
                .build()
                .await?;
            let actual: String = engine
                .connect()?
                .prepare("PRAGMA journal_mode")
                .await?
                .query_row(())
                .await?
                .get(0)?;
            assert!(actual.eq_ignore_ascii_case(mode));
        }
        cfg.memory = memory_config(mode)?;
        let owner = create_memory_for_agent(&cfg, "alpha", None).await?;
        let neighbor = create_memory_for_agent(&cfg, "beta", None).await?;
        assert_eq!(
            owner.recall("lantern", 1, None, None, None).await?[0].id,
            id
        );
        assert!(
            owner
                .recall("spruce", 1, None, None, None)
                .await?
                .is_empty()
        );
        assert!(
            neighbor
                .recall("lantern", 1, None, None, None)
                .await?
                .is_empty()
        );
    }
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn markdown_is_search_text_and_a_bare_token_can_still_request_a_prefix() -> Result<()> {
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    use zeroclaw_config::schema::SearchMode;
    use zeroclaw_memory::MemoryCategory::Core;

    // A zero vector cannot produce a semantic hit: hybrid must actually use the FTS index.
    let server = MockServer::start().await;
    Mock::given(path("/v1/embeddings"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"data": [{"embedding": [0.0, 0.0]}]})),
        )
        .mount(&server)
        .await;
    for hybrid in [false, true] {
        let dir = tempdir()?;
        let mut cfg = fixture(&dir);
        if hybrid {
            cfg.memory.embedding_provider = format!("custom:{}", server.uri());
            cfg.memory.embedding_model = "fixture".into();
            cfg.memory.embedding_dimensions = 2;
            cfg.memory.search_mode = SearchMode::Hybrid;
        }
        let owner = create_memory_for_agent(&cfg, "alpha", None).await?;
        for (key, text) in [
            ("task", "urgent task"),
            ("tree", "redwood"),
            ("decoy", "urgently revised infraredwood"),
        ] {
            owner.store(key, text, Core, None).await?;
        }
        for (query, key) in [
            ("**urgent**", "task"),
            ("*urgent*", "task"),
            ("redw*", "tree"),
        ] {
            let hits = owner.recall(query, 10, None, None, None).await?;
            assert_eq!(
                hits.iter().map(|hit| hit.key.as_str()).collect::<Vec<_>>(),
                [key],
                "{query}, hybrid={hybrid}"
            );
        }
    }
    Ok(())
}

#[cfg(not(feature = "memory-turso"))]
#[tokio::test]
async fn unavailable_build_refuses_before_creating_any_store() -> Result<()> {
    let dir = tempdir()?;
    let cfg = fixture(&dir);
    for err in [
        create_memory_from_config(&cfg, None).err(),
        create_memory_for_agent(&cfg, "alpha", None).await.err(),
        cfg.validate().err(),
        zeroclaw_memory::open_required_service_memory(&cfg)
            .await
            .err(),
    ] {
        assert!(
            err.expect("must refuse")
                .to_string()
                .contains("--features memory-turso")
        );
    }
    assert!(!cfg.data_dir.exists());
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn scoped_policy_and_audit_apply_to_real_factory_after_reopen() -> Result<()> {
    use zeroclaw_memory::{
        MemoryCategory::{Core, Daily},
        traits::PrincipalScope,
    };
    let dir = tempdir()?;
    let mut cfg = fixture(&dir);
    cfg.memory.audit_enabled = true;
    cfg.memory.policy.max_entries_per_category = 2;
    let a = create_memory_for_agent(&cfg, "alpha", None).await?;
    let b = create_memory_for_agent(&cfg, "beta", None).await?;
    a.store("same", "orchard redwood", Core, None).await?;
    b.store("same", "orchard redwing", Core, None).await?;
    assert!(b.store("extra", "over quota", Core, None).await.is_err());
    let owner = PrincipalScope::new("owner").with_agent(Some("alpha".into()));
    a.store_for_principal(&owner, "same", "private orchard", Daily, None)
        .await?;
    let id = a.get("same").await?.expect("written").id;
    drop(a);
    drop(b);
    let a = create_memory_for_agent(&cfg, "alpha", None).await?;
    assert_eq!(a.name(), "turso");
    let hits = a.recall("redw*", 1, None, None, None).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, id);
    assert_eq!(hits[0].content, "orchard redwood");
    assert_eq!(a.recall("orchard", 10, None, None, None).await?.len(), 1);
    assert_eq!(
        a.get_for_principal(&owner, "same")
            .await?
            .expect("private")
            .content,
        "private orchard"
    );
    assert!(
        a.get_for_principal(&owner.with_tenant(Some(String::new())), "same")
            .await?
            .is_none()
    );
    let audit = rusqlite::Connection::open(cfg.data_dir.join("memory/audit.db"))?;
    let n: i64 = audit.query_row(
        "SELECT count(*) FROM memory_audit WHERE operation='store'",
        [],
        |r| r.get(0),
    )?;
    assert!(n >= 2);
    assert!(!cfg.data_dir.join("memory/brain.db").exists());
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn refuses_ambiguous_selection_and_unavailable_search_before_writing() -> Result<()> {
    let dir = tempdir()?;
    let mut cfg = fixture(&dir);
    cfg.agents.remove("beta");
    for (install, agent) in [
        ("sqlite", MemoryBackendKind::Turso),
        ("turso", MemoryBackendKind::Sqlite),
        ("turso.other", MemoryBackendKind::Turso),
    ] {
        cfg.memory.backend = install.into();
        cfg.agents.get_mut("alpha").unwrap().memory.backend = agent;
        let expected = cfg.validate().expect_err("invalid selection").to_string();
        let factory = create_memory_for_agent(&cfg, "alpha", None)
            .await
            .err()
            .expect("agent must refuse");
        let service = zeroclaw_memory::open_required_service_memory(&cfg)
            .await
            .err()
            .expect("startup must refuse");
        assert_eq!(expected, factory.to_string());
        assert_eq!(expected, service.to_string());
        assert!(expected.contains(install));
        if !install.contains('.') {
            assert!(expected.contains("agents.alpha.memory.backend"));
            assert!(expected.contains(&format!("{agent:?}")));
        }
    }
    cfg.memory.backend = "turso".into();
    cfg.memory.embedding_provider = "openai".into();
    assert!(create_memory_from_config(&cfg, None).is_err());
    assert!(!cfg.data_dir.exists());
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn local_embedding_factory_checks_configuration_and_store_identity() -> Result<()> {
    let dir = tempdir()?;
    let mut cfg = fixture(&dir);
    cfg.memory.embedding_model = "test-encoder".into();
    cfg.memory.embedding_dimensions = 3;
    for invalid in [
        "custom:https://example.invalid",
        "custom:http://user:pass@127.0.0.1:8766",
        "custom:http://127.0.0.1:8766/?key=secret",
    ] {
        cfg.memory.embedding_provider = invalid.into();
        assert!(create_memory_from_config(&cfg, None).is_err());
    }
    assert!(!cfg.data_dir.exists());
    cfg.memory.embedding_provider = "custom:http://127.0.0.1:1".into();
    for (model, width) in [("   ", 3), ("test-encoder", 0)] {
        let mut invalid = cfg.clone();
        invalid.memory.embedding_model = model.into();
        invalid.memory.embedding_dimensions = width;
        assert!(create_memory_from_config(&invalid, None).is_err());
    }
    assert!(!cfg.data_dir.exists());
    let a = create_memory_for_agent(&cfg, "alpha", None).await?;
    assert_eq!(a.name(), "turso");
    // Scoped wrappers must not start an install-wide embedding repair, even on an empty store.
    assert!(
        a.reindex()
            .await
            .unwrap_err()
            .to_string()
            .contains("operator memory handle")
    );
    let operator = create_memory_from_config(&cfg, None)?;
    assert_eq!(operator.reindex().await?, 0);
    drop(operator);
    drop(a); // no inference during construction or empty repair
    for (model, width) in [("other-encoder", 3), ("test-encoder", 4)] {
        let mut changed = cfg.clone();
        changed.memory.embedding_model = model.into();
        changed.memory.embedding_dimensions = width;
        let err = create_memory_for_agent(&changed, "alpha", None)
            .await
            .err()
            .expect("incompatible model or width");
        assert!(format!("{err:#}").contains("identity differs"));
    }
    create_memory_for_agent(&cfg, "alpha", None).await?; // mismatch did not rewrite the stored identity
    cfg.memory.embedding_provider = "custom:http://127.0.0.1:2".into();
    assert!(create_memory_for_agent(&cfg, "alpha", None).await.is_err());
    assert!(!cfg.data_dir.join("memory/brain.db").exists());
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn configured_model_embeds_documents_and_prefixed_queries_after_reopen() -> Result<()> {
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{body_json, method, path},
    };
    use zeroclaw_config::schema::SearchMode;
    use zeroclaw_memory::MemoryCategory::Core;

    let server = MockServer::start().await;
    let model = "synthetic/harbor-encoder-v3";
    for (input, vector) in [
        ("pilot vessel", vec![1., 0., 0.]),
        ("query: mariner", vec![1., 0., 0.]),
        ("query: wrong width", vec![1., 0.]),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/embeddings"))
            .and(body_json(json!({"model": model, "input": [input]})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"data": [{"embedding": vector}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    let dir = tempdir()?;
    let mut cfg = fixture(&dir);
    cfg.memory.embedding_provider = format!("custom:{}", server.uri());
    cfg.memory.embedding_model = model.into();
    cfg.memory.embedding_dimensions = 3;
    cfg.memory.embedding_query_prefix = Some("query: ".into());
    cfg.memory.search_mode = SearchMode::Embedding; // a keyword match must not mask a broken provider request
    let owner = create_memory_for_agent(&cfg, "alpha", None).await?;
    owner.store("note", "pilot vessel", Core, None).await?;
    let id = owner.get("note").await?.expect("stored note").id;
    drop(owner);
    let owner = create_memory_for_agent(&cfg, "alpha", None).await?;
    let hits = owner.recall("mariner", 1, None, None, None).await?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, id);
    let err = owner
        .recall("wrong width", 1, None, None, None)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("invalid embedding vector"));
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn turso_housekeeping_prunes_audit_but_never_the_sqlite_memory_store() -> Result<()> {
    let dir = tempdir()?;
    let mut cfg = fixture(&dir);
    cfg.memory.audit_enabled = true;
    cfg.memory.hygiene_enabled = true;
    cfg.memory.archive_after_days = 1;
    cfg.memory.purge_after_days = 0;
    let local = cfg.data_dir.join("memory");
    std::fs::create_dir_all(&local)?;
    // A separate SQLite installation's would-be-expired note.
    let control = rusqlite::Connection::open(local.join("brain.db"))?;
    control.execute_batch("CREATE TABLE memories(category TEXT, pinned INTEGER, created_at TEXT, updated_at TEXT); INSERT INTO memories VALUES('conversation',0,'2000','2000');")?;
    let a = create_memory_for_agent(&cfg, "alpha", None).await?;
    a.store(
        "note",
        "orchard",
        zeroclaw_memory::MemoryCategory::Core,
        None,
    )
    .await?;
    drop(a);
    let audit = rusqlite::Connection::open(local.join("audit.db"))?;
    assert!(
        audit.execute(
            "UPDATE memory_audit SET timestamp='2000-01-01T00:00:00Z'",
            []
        )? > 0
    );
    std::fs::write(cfg.data_dir.join("state/memory_hygiene_state.json"), "{}")?;
    let daily = local.join("2000-01-01.md");
    std::fs::write(&daily, "daily note")?;
    let mut invalid = cfg.clone();
    invalid.memory.turso_journal_mode = zeroclaw_config::schema::TursoJournalMode::Wal;
    let err = zeroclaw_memory::open_required_service_memory(&invalid)
        .await
        .err()
        .expect("incompatible journal");
    assert!(format!("{err:#}").contains("journal_mode"));
    assert!(daily.is_file(), "failed startup archived a file");
    let audit_count = || {
        audit.query_row("SELECT count(*) FROM memory_audit", [], |r| {
            r.get::<_, i64>(0)
        })
    };
    assert!(audit_count()? > 0, "failed startup pruned audit entries");
    assert!(
        create_memory_for_agent(&invalid, "alpha", None)
            .await
            .is_err()
    );
    assert!(daily.is_file());
    assert!(audit_count()? > 0);

    zeroclaw_memory::open_required_service_memory(&cfg)
        .await?
        .expect("valid Turso store");
    assert!(local.join("archive/2000-01-01.md").is_file());
    assert_eq!(
        control.query_row("SELECT count(*) FROM memories", [], |r| r.get::<_, i64>(0))?,
        1
    );
    assert_eq!(audit_count()?, 0);
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn an_existing_preview_can_be_reopened_without_reserving_a_write() -> Result<()> {
    use zeroclaw_memory::MemoryCategory;
    let dir = tempdir()?;
    let cfg = fixture(&dir);
    let mem = create_memory_for_agent(&cfg, "alpha", None).await?;
    mem.store("oak", "cedar", MemoryCategory::Core, None)
        .await?;
    let id = mem.get("oak").await?.expect("committed note").id;
    drop(mem);

    let path = cfg.data_dir.join("turso-memory/memory.db");
    let engine = turso::Builder::new_local(path.to_str().expect("temp path"))
        .experimental_index_method(true)
        .build()
        .await?;
    let mut writer = engine.connect()?;
    let held = writer
        .transaction_with_behavior(turso::transaction::TransactionBehavior::Immediate)
        .await?;
    held.execute(
        "UPDATE shared SET content='birch' WHERE id=?",
        [id.as_str()],
    )
    .await?;
    let reopened = create_memory_for_agent(&cfg, "alpha", None).await?;
    assert_eq!(
        reopened
            .get("oak")
            .await?
            .expect("committed snapshot")
            .content,
        "cedar"
    );
    held.commit().await?;
    let hit = reopened.recall("birch", 1, None, None, None).await?;
    assert_eq!(hit.len(), 1);
    assert_eq!(hit[0].id, id);
    assert!(
        reopened
            .recall("cedar", 1, None, None, None)
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn service_startup_leaves_quickstart_and_non_turso_backends_alone() -> Result<()> {
    let dir = tempdir()?;
    let mut cfg = fixture(&dir);
    cfg.memory.backend = "sqlite".into();
    for agent in cfg.agents.values_mut() {
        agent.memory.backend = MemoryBackendKind::Sqlite;
    }
    assert!(
        zeroclaw_memory::open_required_service_memory(&cfg)
            .await?
            .is_none()
    );
    cfg.memory.backend = "turso".into();
    cfg.agents.clear();
    assert!(
        zeroclaw_memory::open_required_service_memory(&cfg)
            .await?
            .is_none()
    );
    assert!(!cfg.data_dir.exists());
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn service_opens_operator_store_even_when_no_agent_uses_it() -> Result<()> {
    use zeroclaw_memory::{
        MemoryCategory::Core, open_required_service_memory, traits::PrincipalScope,
    };
    let dir = tempdir()?;
    let mut cfg = fixture(&dir);
    cfg.agents.get_mut("alpha").unwrap().memory.backend = MemoryBackendKind::Markdown;
    cfg.agents.get_mut("beta").unwrap().memory.backend = MemoryBackendKind::None;
    let blocked = tempdir()?;
    let mut invalid = cfg.clone();
    invalid.data_dir = blocked.path().into();
    std::fs::write(invalid.data_dir.join("turso-memory"), "not a directory")?;
    assert!(open_required_service_memory(&invalid).await.is_err());

    let memory = open_required_service_memory(&cfg)
        .await?
        .expect("operator handle");
    assert!(cfg.data_dir.join("turso-memory/memory.db").is_file());
    assert_eq!(memory.count_agent("alpha").await?, 0);
    assert_eq!(memory.count_agent("beta").await?, 0);
    let owner = PrincipalScope::new("reader");
    memory
        .store_for_principal(&owner, "note", "operator note", Core, None)
        .await?;
    drop(memory);
    let reopened = open_required_service_memory(&cfg)
        .await?
        .expect("operator handle");
    assert_eq!(
        reopened
            .get_for_principal(&owner, "note")
            .await?
            .unwrap()
            .content,
        "operator note"
    );
    assert!(!cfg.data_dir.join("memory/brain.db").exists());
    Ok(())
}

#[cfg(feature = "memory-turso")]
#[tokio::test]
async fn startup_refuses_a_versioned_store_missing_its_identity_table() -> Result<()> {
    use zeroclaw_memory::open_required_service_memory;
    let dir = tempdir()?;
    let cfg = fixture(&dir);
    let path = cfg.data_dir.join("turso-memory/memory.db");
    drop(open_required_service_memory(&cfg).await?);
    {
        let engine = turso::Builder::new_local(path.to_str().expect("test path"))
            .experimental_index_method(true)
            .build()
            .await?;
        engine.connect()?.execute("DROP TABLE agents", ()).await?;
    }
    let err = open_required_service_memory(&cfg)
        .await
        .err()
        .expect("missing identity table");
    assert!(format!("{err:#}").contains("agents"));
    Ok(())
}

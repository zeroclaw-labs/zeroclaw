use super::*;
use crate::traits::StoreOptions;
use crate::{
    MemoryCategory::{Core, Daily},
    ScannedMemory,
};
use TursoJournalMode::{Mvcc, Wal};
use std::{sync::Arc, time::Duration};
use tokio::sync::Barrier;
use zeroclaw_config::schema::MemoryPolicyConfig;

tokio::task_local! {
    static PREFLIGHT: Arc<Barrier>;
}

// The category count is the scanner's last read, even for namespace-only
// limits. Neither caller can go on until both have seen the free slot.
pub(super) async fn after_count(namespace: Option<&str>, category: Option<&MemoryCategory>) {
    if namespace.is_none()
        && category.is_some()
        && let Ok(gate) = PREFLIGHT.try_with(Arc::clone)
    {
        gate.wait().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_slot_two_scanned_writers() -> Result<()> {
    for mode in [Wal, Mvcc] {
        for (ns, cat, reason) in [(1, 0, "namespace"), (0, 1, "category")] {
            // Compete on one dimension only: vary category for a namespace
            // limit, and namespace for a category limit.
            for (left, right) in [(false, false), (true, true), (false, true)] {
                let dir = tempfile::tempdir()?;
                let policy = MemoryPolicyConfig {
                    max_entries_per_namespace: ns,
                    max_entries_per_category: cat,
                    ..Default::default()
                };
                let barrier = Arc::new(Barrier::new(2));
                let namespace_for = |key: &str| {
                    if cat == 1 && key == "terrace" {
                        "work"
                    } else {
                        "default"
                    }
                };
                let launch = |db: TursoMemory, key: &'static str, private: bool| {
                    let mem = ScannedMemory::new(db, &policy);
                    let category = if ns == 1 && key == "terrace" {
                        Daily
                    } else {
                        Core
                    };
                    let namespace = namespace_for(key);
                    let write = async move {
                        if private {
                            mem.store_for_principal(
                                &PrincipalScope::new("reader")
                                    .with_namespace(Some(namespace.into())),
                                key,
                                key,
                                category,
                                None,
                            )
                            .await
                        } else {
                            mem.store_with_options_and_agent(
                                key,
                                key,
                                category,
                                None,
                                StoreOptions::default().with_namespace(namespace),
                                None,
                            )
                            .await
                        }
                    };
                    let guarded = PREFLIGHT.scope(Arc::clone(&barrier), write);
                    ::zeroclaw_spawn::spawn!(guarded)
                };
                // Distinct handles and connections; don't race schema or agent initialization.
                let a = TursoMemory::new(dir.path(), mode);
                let b = TursoMemory::new(dir.path(), mode);
                assert_eq!(
                    a.ensure_agent_uuid("default").await?,
                    b.ensure_agent_uuid("default").await?
                );
                let a = launch(a, "orchard", left);
                let b = launch(b, "terrace", right);
                let (a, b) =
                    tokio::time::timeout(Duration::from_secs(15), async { tokio::try_join!(a, b) })
                        .await??;
                let db = TursoMemory::new(dir.path(), mode);
                let count = if ns == 1 {
                    db.count_in_scope(Some("default"), None).await?
                } else {
                    db.count_in_scope(None, Some(&Core)).await?
                };
                assert_eq!(
                    count, 1,
                    "{mode:?} {reason} private=({left},{right}): {a:?}, {b:?}"
                );
                let expected =
                    format!("memory write denied by policy: {reason} quota exceeded: 1/1 entries");
                assert_ne!(a.is_ok(), b.is_ok(), "{mode:?} {reason}: {a:?}, {b:?}");
                for (key, private, result) in [("orchard", left, a), ("terrace", right, b)] {
                    let namespace = namespace_for(key);
                    let stored = db
                        .get_for_principal(
                            &PrincipalScope::new("reader").with_namespace(Some(namespace.into())),
                            key,
                        )
                        .await?;
                    assert_eq!(stored.is_some(), private && result.is_ok());
                    assert_eq!(db.get(key).await?.is_some(), !private && result.is_ok());
                    assert_eq!(
                        db.recall(key, 3, None, None, None).await?.len(),
                        usize::from(!private && result.is_ok())
                    );
                    if let Err(error) = result {
                        assert_eq!(error.to_string(), expected);
                    }
                }
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn private_policy_uses_actual_namespace() -> Result<()> {
    for mode in [Wal, Mvcc] {
        let dir = tempfile::tempdir()?;
        let policy = MemoryPolicyConfig {
            max_entries_per_namespace: 1,
            read_only_namespaces: vec!["archive".into()],
            ..Default::default()
        };
        let mem = ScannedMemory::new(TursoMemory::new(dir.path(), mode), &policy);
        let scope = PrincipalScope::new("reader").with_namespace(Some("work".into()));
        mem.store_for_principal(&scope, "a", "oak", Core, None)
            .await?;
        let err = mem
            .store_for_principal(&scope, "b", "birch", Daily, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("namespace quota exceeded: 1/1"));
        mem.store("a", "pine", Core, None).await?;
        let archive = scope.clone().with_namespace(Some("archive".into()));
        let err = mem
            .store_for_principal(&archive, "a", "elm", Core, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("read-only"));
        drop(mem);
        let db = TursoMemory::new(dir.path(), mode);
        assert_eq!(db.count_in_scope(Some("work"), None).await?, 1);
        assert_eq!(db.count_in_scope(Some("default"), None).await?, 1);
        assert_eq!(db.count_in_scope(Some("archive"), None).await?, 0);
    }
    Ok(())
}

#[tokio::test]
async fn quota_preserves_updates_scopes_and_retired_history() -> Result<()> {
    for mode in [Wal, Mvcc] {
        let dir = tempfile::tempdir()?;
        let db = TursoMemory::new(dir.path(), mode);
        let owner = db.ensure_agent_uuid("default").await?;
        let mem = ScannedMemory::new(
            db,
            &MemoryPolicyConfig {
                max_entries_per_namespace: 2,
                max_entries_per_category: 2,
                ..Default::default()
            },
        );
        mem.store("old", "amber", Core, None).await?;
        let id = mem.get("old").await?.context("missing original")?.id;
        mem.store("old", "ochre", Core, None).await?;
        assert_eq!(mem.get("old").await?.context("missing edit")?.id, id);
        mem.store("new", "cobalt", Core, None).await?;
        mem.supersede_for_agent(std::slice::from_ref(&id), "new", &owner)
            .await?;
        let err = mem.store("old", "violet", Core, None).await.unwrap_err();
        assert!(err.to_string().contains("superseded"));
        mem.store("third", "silver", Core, None).await?;
        mem.store_with_metadata("peer", "elm", Daily, None, Some("work"), None)
            .await?;
        drop(mem);
        let mem = ScannedMemory::new(
            TursoMemory::new(dir.path(), mode),
            &MemoryPolicyConfig::default(),
        );
        let retired = mem.get("old").await?.context("lost history")?;
        assert_eq!(retired.content, "ochre");
        assert_eq!(
            retired.superseded_by,
            Some(mem.get("new").await?.context("missing winner")?.id)
        );
        assert_eq!(mem.count_in_scope(Some("default"), Some(&Core)).await?, 2);
        let scope = PrincipalScope::new("owner");
        let empty = scope.clone().with_tenant(Some(String::new()));
        let other = PrincipalScope::new("other");
        for (s, text) in [
            (&scope, "x"),
            (&empty, "y"),
            (&other, "z"),
            (&scope, "updated"),
        ] {
            mem.store_for_principal(s, "third", text, Core, None)
                .await?;
        }
        for (s, text) in [(&scope, "updated"), (&empty, "y"), (&other, "z")] {
            assert_eq!(
                mem.get_for_principal(s, "third")
                    .await?
                    .context("missing private")?
                    .content,
                text
            );
        }
        assert_eq!(
            mem.get("third").await?.context("missing shared")?.content,
            "silver"
        );
        assert_eq!(mem.count_in_scope(Some("default"), Some(&Core)).await?, 5);
    }
    Ok(())
}

#[tokio::test]
async fn active_slot_belongs_to_one_owner_even_after_limits_drop() -> Result<()> {
    for mode in [Wal, Mvcc] {
        let dir = tempfile::tempdir()?;
        let mem = Arc::new(ScannedMemory::new(
            TursoMemory::new(dir.path(), mode),
            &MemoryPolicyConfig {
                max_entries_per_namespace: 1,
                max_entries_per_category: 1,
                ..Default::default()
            },
        ));
        let id = mem.ensure_agent_uuid("author").await?;
        let author = crate::AgentScopedMemory::new(mem.clone(), &id, []);
        let peer = crate::AgentScopedMemory::new(
            mem.clone(),
            mem.ensure_agent_uuid("peer").await?,
            [id.clone()],
        );
        author.store("plan", "original", Core, None).await?;
        let row = author.get("plan").await?.context("missing original")?;
        author.store("plan", "edited", Core, None).await?;
        let error = peer
            .store("plan", "peer copy", Core, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("namespace quota"));
        assert!(mem.store("plan", "default copy", Core, None).await.is_err());
        assert_eq!(
            author.get("plan").await?.context("missing edit")?.id,
            row.id
        );
        let scope = PrincipalScope::new("reader").with_namespace(Some("work".into()));
        mem.store_for_principal(&scope, "plan", "private", Daily, None)
            .await?;
        mem.store_for_principal(&scope, "plan", "revised", Daily, None)
            .await?;
        for other in [
            scope.clone().with_tenant(Some(String::new())),
            scope.clone().with_agent(Some("peer".into())),
            PrincipalScope::new("peer").with_namespace(Some("work".into())),
        ] {
            let denied = mem
                .store_for_principal(&other, "plan", "unrelated", Daily, None)
                .await
                .unwrap_err();
            assert!(denied.to_string().contains("namespace quota"));
        }
        assert!(
            mem.store_for_principal(&scope, "plan", "full category", Core, None)
                .await
                .unwrap_err()
                .to_string()
                .contains("category quota")
        );
        assert_eq!(
            mem.get_for_principal(&scope, "plan")
                .await?
                .context("missing private edit")?
                .content,
            "revised"
        );
        drop((author, peer, mem));
        let db = TursoMemory::new(dir.path(), mode);
        // Seed without limits, then reopen with a limit below the actual count.
        db.store("another", "second", Core, None).await?;
        db.store_for_principal(&scope, "another", "other private", Daily, None)
            .await?;
        drop(db);
        let mem = ScannedMemory::new(
            TursoMemory::new(dir.path(), mode),
            &MemoryPolicyConfig {
                max_entries_per_namespace: 1,
                max_entries_per_category: 1,
                ..Default::default()
            },
        );
        mem.store_with_agent("plan", "latest", Core, None, None, None, Some(&id))
            .await?;
        mem.store_for_principal(&scope, "plan", "latest private", Daily, None)
            .await?;
        assert_eq!(
            mem.get_for_agent("plan", &id)
                .await?
                .context("missing owner")?
                .content,
            "latest"
        );
        assert_eq!(
            mem.get_for_principal(&scope, "plan")
                .await?
                .context("missing owner")?
                .content,
            "latest private"
        );
        assert_eq!(mem.count_in_scope(Some("work"), Some(&Daily)).await?, 2);
        assert_eq!(mem.count_in_scope(Some("default"), Some(&Core)).await?, 2);
    }
    Ok(())
}

#[tokio::test]
async fn check_only_growing_quota_dimensions() -> Result<()> {
    for mode in [Wal, Mvcc] {
        let dir = tempfile::tempdir()?;
        let db = TursoMemory::new(dir.path(), mode);
        for key in ["plan", "extra"] {
            db.store_with_metadata(key, "first", Core, None, Some("left"), None)
                .await?;
        }
        let mem = ScannedMemory::new(
            db,
            &MemoryPolicyConfig {
                max_entries_per_namespace: 1,
                max_entries_per_category: 1,
                ..Default::default()
            },
        );
        mem.store_with_metadata("other", "second", Daily, None, Some("right"), None)
            .await?;
        for (ns, category, reason) in [("left", Daily, "category"), ("right", Core, "namespace")] {
            let err = mem
                .store_with_metadata("plan", "forbidden", category, None, Some(ns), None)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains(&format!("{reason} quota")),
                "{err}"
            );
        }
        let original = mem.get("plan").await?.context("missing original")?;
        assert_eq!(original.content, "first");
        mem.store_with_metadata("plan", "moved", Core, None, Some("free"), None)
            .await?;
        mem.store_with_metadata(
            "plan",
            "moved again",
            MemoryCategory::Conversation,
            None,
            Some("free"),
            None,
        )
        .await?;
        drop(mem);
        let db = TursoMemory::new(dir.path(), mode);
        let edited = db.get("plan").await?.context("missing moved row")?;
        assert_eq!(edited.id, original.id);
        assert_eq!(edited.content, "moved again");
        assert_eq!(
            db.count_in_scope(Some("free"), Some(&MemoryCategory::Conversation))
                .await?,
            1
        );
        assert_eq!(db.count_in_scope(None, None).await?, 3);
    }
    Ok(())
}

#[tokio::test]
async fn quota_count_failure_does_not_modify_the_existing_row() -> Result<()> {
    for mode in [Wal, Mvcc] {
        let dir = tempfile::tempdir()?;
        let db = TursoMemory::new(dir.path(), mode);
        db.store("plan", "first", Core, None).await?;
        // Simulate the private count failing after preflight in a disposable store.
        db.connection()
            .await?
            .execute("ALTER TABLE private RENAME TO unavailable", ())
            .await?;
        let policy = PolicyEnforcer::new(&MemoryPolicyConfig {
            max_entries_per_category: 1,
            ..Default::default()
        });
        let error = policy
            .run_store(db.store("plan", "other", Daily, None))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("private"), "{error}");
        let row = db.get("plan").await?.context("lost original")?;
        assert_eq!(row.content, "first");
        assert_eq!(row.category, Core);
        assert!(db.recall("other", 1, None, None, None).await?.is_empty());
    }
    Ok(())
}

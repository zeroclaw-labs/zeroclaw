//! Boot wiring for the control-plane — minted once per daemon run.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::goal_task::GoalTaskRegistry;
use super::reaper;
use super::task_registry::TaskRegistry;
use super::task_store_sqlite::SqliteTaskStore;
use zeroclaw_goal::control::GoalExecutionRestartCoordinator;

/// The live control-plane, shared (cheaply, via `Arc`/clone) across producers and
/// the reaper.
#[derive(Clone)]
pub struct ControlPlaneHandle {
    pub store: Arc<dyn TaskRegistry>,
    /// Goal-capable view of the same canonical task store.
    ///
    /// `TaskRegistry` intentionally stays generic, so erasing the SQLite
    /// store to that trait alone would make the Goal extension unavailable to
    /// a trusted ingress adapter.  This is a second trait-object handle to
    /// the same allocation, not a second database or source of truth.
    goal_store: Option<Arc<SqliteTaskStore>>,
    pub boot_id: String,
    /// Process-local Goal executor coordination for this daemon process.
    ///
    /// Registered supervisors remain owned until their exact execution and
    /// cleanup duties permit retirement. This process-local custody is separate
    /// from the durable store's authority over Goal identity and accounting.
    pub(crate) goal_execution_restart: Arc<GoalExecutionRestartCoordinator>,
}

impl ControlPlaneHandle {
    /// Open the durable task store for producers and observers without gaining
    /// startup-recovery or reaper authority.
    pub fn open(data_dir: &Path) -> Result<Self> {
        let sqlite_store = Arc::new(SqliteTaskStore::new(data_dir)?);
        Ok(Self {
            store: sqlite_store.clone(),
            goal_store: Some(sqlite_store),
            boot_id: process_identity().to_string(),
            goal_execution_restart: Arc::new(GoalExecutionRestartCoordinator::new()),
        })
    }

    /// Shared process-local coordinator for all transport-owned Goal workers.
    pub fn goal_execution_restart(&self) -> Arc<GoalExecutionRestartCoordinator> {
        Arc::clone(&self.goal_execution_restart)
    }

    /// Return the Goal-capable view when this handle originated from the
    /// canonical SQLite control-plane boot path.
    ///
    /// Test-only and legacy generic task producers may hold a task-only
    /// handle. They are deliberately not eligible to execute Goal Mode.
    pub fn goal_store(&self) -> Result<Arc<dyn GoalTaskRegistry>> {
        self.goal_store
            .as_ref()
            .map(|store| Arc::clone(store) as Arc<dyn GoalTaskRegistry>)
            .ok_or_else(|| anyhow::Error::msg("control-plane handle has no Goal registry"))
    }

    /// Private session-disposition view of the canonical task store.
    #[doc(hidden)]
    pub fn session_dispositions(&self) -> Result<Arc<SqliteTaskStore>> {
        self.goal_store
            .as_ref()
            .cloned()
            .ok_or_else(|| anyhow::Error::msg("control-plane handle has no disposition store"))
    }

    /// Build a task-only handle for internal producers and test fixtures that
    /// intentionally do not own Goal admission authority.
    #[cfg(any(test, feature = "test-util"))]
    #[doc(hidden)]
    pub fn task_only(store: Arc<dyn TaskRegistry>, boot_id: impl Into<String>) -> Self {
        Self {
            store,
            goal_store: None,
            boot_id: boot_id.into(),
            goal_execution_restart: Arc::new(GoalExecutionRestartCoordinator::new()),
        }
    }
}

/// Runtime-owned capability for startup recovery and the periodic reaper.
///
/// Bare producers receive [`ControlPlaneHandle`] instead, so opening the shared
/// store cannot accidentally reclaim work or start another supervisor. The daemon
/// and the isolated non-daemon fallback retain this owner for their process lifetime.
#[doc(hidden)]
pub struct ControlPlaneRecoveryOwner {
    handle: ControlPlaneHandle,
}

impl ControlPlaneRecoveryOwner {
    pub async fn start(data_dir: &Path) -> Result<Self> {
        Self::start_with_boot_id(data_dir, process_identity().to_string()).await
    }

    /// As [`Self::start`] but with a caller-supplied `boot_id` — lets `DaemonRegistry`
    /// reuse a process-stable run-id across reloads instead of a fresh UUID.
    pub(crate) async fn start_with_boot_id(data_dir: &Path, boot_id: String) -> Result<Self> {
        let sqlite_store = Arc::new(SqliteTaskStore::new(data_dir)?);
        let reconciled_goals = sqlite_store.reconcile_goal_boot_state(&boot_id)?;
        let store: Arc<dyn TaskRegistry> = sqlite_store.clone();
        let reclaimed = reaper::recovery_pass(store.as_ref(), &boot_id).await?;
        if reconciled_goals > 0 {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(
                        ::serde_json::json!({ "reconciled_goals": reconciled_goals, "boot_id": boot_id })
                    ),
                "control-plane: reconciled interrupted goals at startup"
            );
        }
        if reclaimed > 0 {
            ::zeroclaw_log::record!(
                INFO,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_attrs(
                        ::serde_json::json!({ "reconciled": reclaimed, "boot_id": boot_id })
                    ),
                "control-plane: reconciled prior-boot tasks at startup"
            );
        }
        Ok(Self {
            handle: ControlPlaneHandle {
                store,
                goal_store: Some(sqlite_store),
                boot_id,
                goal_execution_restart: Arc::new(GoalExecutionRestartCoordinator::new()),
            },
        })
    }

    #[cfg(feature = "test-util")]
    #[doc(hidden)]
    pub async fn test_start_with_boot_id(data_dir: &Path, boot_id: String) -> Result<Self> {
        Self::start_with_boot_id(data_dir, boot_id).await
    }

    #[doc(hidden)]
    pub fn handle(&self) -> &ControlPlaneHandle {
        &self.handle
    }

    #[cfg(feature = "test-util")]
    #[doc(hidden)]
    pub fn test_handle(&self) -> &ControlPlaneHandle {
        self.handle()
    }

    pub(crate) fn spawn_reaper(
        &self,
        max_runtime_secs: i64,
        cancel: CancellationToken,
    ) -> JoinHandle<()> {
        // Hoist owned clones to locals so the spawn! future captures them by value
        // (not `&self`, which the macro would otherwise hold across the 'static boundary).
        let store = Arc::clone(&self.handle.store);
        let boot_id = self.handle.boot_id.clone();
        zeroclaw_spawn::spawn!(reaper::reaper_loop(
            store,
            boot_id,
            max_runtime_secs,
            cancel
        ))
    }
}

fn process_identity() -> &'static str {
    static IDENTITY: OnceLock<String> = OnceLock::new();
    IDENTITY.get_or_init(|| {
        let pid = std::process::id();
        // The nonce makes this process identity unique in persisted records, but
        // recovery cannot observe it through OS process APIs. Authority therefore
        // uses PID plus OS start time and conservatively treats same-second reuse
        // as the same owner.
        let started_at = current_process_started_at()
            .map(|value| value.to_string())
            .unwrap_or_else(|| "unknown".into());
        format!("zc-process-v1:{pid}:{started_at}:{}", uuid::Uuid::new_v4())
    })
}

fn current_process_started_at() -> Option<u64> {
    let pid = sysinfo::get_current_pid().ok()?;
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        true,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    system
        .process(pid)
        .map(sysinfo::Process::start_time)
        .filter(|started_at| *started_at > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn start_in_tempdir_and_reap_handle() {
        let dir = tempfile::tempdir().unwrap();
        let owner = ControlPlaneRecoveryOwner::start(dir.path()).await.unwrap();
        assert!(!owner.handle().boot_id.is_empty());
        // a reaper spawns and stops cleanly on cancel
        let cancel = CancellationToken::new();
        let jh = owner.spawn_reaper(600, cancel.clone());
        cancel.cancel();
        jh.await.unwrap();
    }

    #[tokio::test]
    async fn boot_id_distinguishes_runs_over_the_same_db() {
        use crate::control_plane::task_registry::{TaskKind, TaskRecord, TaskStatus};
        let dir = tempfile::tempdir().unwrap();
        // First "boot" registers a running task, then the daemon "dies".
        let h1 = ControlPlaneRecoveryOwner::start_with_boot_id(dir.path(), "boot-1".into())
            .await
            .unwrap();
        h1.handle()
            .store
            .create(TaskRecord {
                id: "t".into(),
                kind: TaskKind::Delegate,
                agent: "main".into(),
                status: TaskStatus::Running,
                owner_pid: 999_999,
                owner_boot_id: "boot-1".into(),
                heartbeat_at: None,
                depth: 0,
                parent_id: None,
                originator_route: None,
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: None,
                session_id: None,
                execution_epoch: 0,
                started_at: "2026-06-18T00:00:00Z".into(),
                finished_at: None,
            })
            .await
            .unwrap();
        // Second boot recovers the orphan at startup.
        let h2 = ControlPlaneRecoveryOwner::start_with_boot_id(dir.path(), "boot-2".into())
            .await
            .unwrap();
        assert_eq!(
            h2.handle().store.get("t").await.unwrap().unwrap().status,
            TaskStatus::Lost
        );
    }

    #[tokio::test]
    async fn producer_open_does_not_run_recovery() {
        use crate::control_plane::task_registry::{TaskKind, TaskRecord, TaskStatus};
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::new(dir.path()).unwrap();
        store
            .create(TaskRecord {
                id: "producer-observer".into(),
                kind: TaskKind::Delegate,
                agent: "main".into(),
                status: TaskStatus::Running,
                owner_pid: 999_999,
                owner_boot_id: "legacy-dead-owner".into(),
                heartbeat_at: None,
                depth: 0,
                parent_id: None,
                originator_route: Some("main".into()),
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: None,
                session_id: None,
                execution_epoch: 0,
                started_at: "2026-06-18T00:00:00Z".into(),
                finished_at: None,
            })
            .await
            .unwrap();
        drop(store);

        let observer = ControlPlaneHandle::open(dir.path()).unwrap();
        assert_eq!(
            observer
                .store
                .get("producer-observer")
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Running
        );
        assert!(
            observer
                .goal_store()
                .unwrap()
                .current_goal_for_session("matrix_test_session")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn recovery_does_not_reclaim_a_live_observer_owner() {
        use crate::control_plane::task_registry::{TaskKind, TaskRecord, TaskStatus};
        let dir = tempfile::tempdir().unwrap();
        let observer = ControlPlaneHandle::open(dir.path()).unwrap();
        observer
            .store
            .create(TaskRecord {
                id: "live-observer".into(),
                kind: TaskKind::Delegate,
                agent: "main".into(),
                status: TaskStatus::Running,
                owner_pid: std::process::id(),
                owner_boot_id: observer.boot_id.clone(),
                heartbeat_at: None,
                depth: 0,
                parent_id: None,
                originator_route: Some("main".into()),
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: None,
                session_id: None,
                execution_epoch: 0,
                started_at: "2026-06-18T00:00:00Z".into(),
                finished_at: None,
            })
            .await
            .unwrap();

        let recovery =
            ControlPlaneRecoveryOwner::start_with_boot_id(dir.path(), "daemon-boot".into())
                .await
                .unwrap();
        assert_eq!(
            recovery
                .handle()
                .store
                .get("live-observer")
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Running
        );
    }

    #[test]
    fn producer_open_reuses_process_identity() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let first = ControlPlaneHandle::open(first.path()).unwrap();
        let second = ControlPlaneHandle::open(second.path()).unwrap();
        assert_eq!(first.boot_id, second.boot_id);
        assert!(first.boot_id.starts_with("zc-process-v1:"));
    }

    #[test]
    #[ignore]
    fn live_owner_process_helper() {
        if std::env::var_os("ZEROCLAW_LIVE_OWNER_TEST_HELPER").is_some() {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }

    #[tokio::test]
    async fn recovery_retains_live_foreign_process_then_reclaims_after_exit() {
        use crate::control_plane::task_registry::{TaskKind, TaskRecord, TaskStatus};

        struct ChildGuard(std::process::Child);

        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let current_exe = std::env::current_exe().unwrap();
        let mut child = ChildGuard(
            std::process::Command::new(current_exe)
                .args([
                    "--ignored",
                    "--exact",
                    "control_plane::boot::tests::live_owner_process_helper",
                ])
                .env("ZEROCLAW_LIVE_OWNER_TEST_HELPER", "1")
                .spawn()
                .unwrap(),
        );
        let child_pid = child.0.id();

        let pid = sysinfo::Pid::from_u32(child_pid);
        let mut started_at = None;
        for _ in 0..50 {
            let mut system = sysinfo::System::new();
            system.refresh_processes_specifics(
                sysinfo::ProcessesToUpdate::Some(&[pid]),
                true,
                sysinfo::ProcessRefreshKind::nothing(),
            );
            started_at = system
                .process(pid)
                .map(sysinfo::Process::start_time)
                .filter(|value| *value > 0);
            if started_at.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let started_at = started_at.expect("child process should become visible to sysinfo");

        let dir = tempfile::tempdir().unwrap();
        let observer = ControlPlaneHandle::open(dir.path()).unwrap();
        observer
            .store
            .create(TaskRecord {
                id: "foreign-process-owner".into(),
                kind: TaskKind::Delegate,
                agent: "main".into(),
                status: TaskStatus::Running,
                owner_pid: child_pid,
                owner_boot_id: format!("zc-process-v1:{child_pid}:{started_at}:test-owner"),
                heartbeat_at: None,
                depth: 0,
                parent_id: None,
                originator_route: Some("main".into()),
                originator_chain: Vec::new(),
                delivered: false,
                idem_key: None,
                principal_id: None,
                session_id: None,
                execution_epoch: 0,
                started_at: "2026-06-18T00:00:00Z".into(),
                finished_at: None,
            })
            .await
            .unwrap();

        let recovery =
            ControlPlaneRecoveryOwner::start_with_boot_id(dir.path(), "daemon-boot".into())
                .await
                .unwrap();
        assert_eq!(
            recovery
                .handle()
                .store
                .get("foreign-process-owner")
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Running
        );

        child.0.kill().unwrap();
        child.0.wait().unwrap();
        assert!(
            recovery
                .handle()
                .store
                .reconcile_lost("foreign-process-owner", "daemon-boot")
                .await
                .unwrap()
        );
        assert_eq!(
            recovery
                .handle()
                .store
                .get("foreign-process-owner")
                .await
                .unwrap()
                .unwrap()
                .status,
            TaskStatus::Lost
        );
    }
}

//! Channel infrastructure: session backends, debouncing, and stall watchdog.
//! These are cross-cutting utilities used by multiple channel implementations.

pub mod conversation_owners;
pub mod cost_ledger;
pub mod debounce;
pub mod net_guard;
pub mod session_events;
pub mod session_queue;
pub mod session_repository;
pub mod stall_watchdog;

/// Explicit bridge for pre-event-store protocol test harnesses. Shipped
/// entrances must use the admitted execution port for transcript mutations.
#[macro_export]
macro_rules! legacy_fixture_call {
    ($repository:expr, $method:ident($($argument:expr),* $(,)?)) => {
        $crate::legacy_fixture_call!($repository, $method($($argument),*) => ())
    };
    ($repository:expr, $method:ident($($argument:expr),* $(,)?) => $result:ty) => {{
        #[cfg(any(test, feature = "test-util"))]
        { $repository.$method($($argument),*) }
        #[cfg(not(any(test, feature = "test-util")))]
        {
            let _ = (&$repository, $(&$argument),*);
            Err::<$result, anyhow::Error>(anyhow::Error::msg("legacy transcript operations require the session execution port"))
        }
    }};
}

use std::net::SocketAddr;
#[cfg(any(test, feature = "test-util"))]
use std::path::Path;
#[cfg(any(test, feature = "test-util"))]
use std::sync::Arc;

#[cfg(any(test, feature = "test-util"))]
use crate::session_backend::SessionBackend;

pub fn effective_gateway_bind_socket_addr(host: &str, port: u16) -> SocketAddr {
    parse_gateway_bind_socket_addr(host, port)
        .unwrap_or_else(|_| fallback_gateway_bind_socket_addr(port))
}

pub fn parse_gateway_bind_socket_addr(
    host: &str,
    port: u16,
) -> Result<SocketAddr, std::net::AddrParseError> {
    format!("{host}:{port}").parse()
}

pub fn fallback_gateway_bind_socket_addr(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// Constructs pre-upgrade fixtures only. Production opens the installation's native event store.
#[cfg(any(test, feature = "test-util"))]
pub fn make_session_backend(
    workspace_dir: &Path,
    backend: &str,
) -> std::io::Result<Arc<dyn SessionBackend>> {
    let guard =
        session_events::installation::InstallationGuard::acquire(&workspace_dir.join("sessions"))
            .map_err(std::io::Error::other)?;
    if let Err(error) = guard.require_legacy() {
        if error.kind() != std::io::ErrorKind::PermissionDenied {
            return Err(error);
        }
        // Compatibility-only consumers cannot recreate an old SQLite file.
        // The directory reader shares the durable native writer fence; native
        // entrances and tools read through their authorized event query port.
        return Ok(Arc::new(session_store::SessionStore::new(workspace_dir)?));
    }
    match backend {
        "jsonl" => {
            let store = session_store::SessionStore::new(workspace_dir)?;
            Ok(Arc::new(store))
        }
        "sqlite" => Ok(Arc::new(open_sqlite_with_jsonl_import(
            workspace_dir,
            guard,
        )?)),
        other => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"other": other})),
                "Unknown session_backend ''; falling back to sqlite. \
                 Valid values: 'sqlite' (default), 'jsonl'."
            );
            Ok(Arc::new(open_sqlite_with_jsonl_import(
                workspace_dir,
                guard,
            )?))
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
fn open_sqlite_with_jsonl_import(
    workspace_dir: &Path,
    guard: session_events::installation::InstallationGuard,
) -> std::io::Result<session_sqlite::SqliteSessionBackend> {
    let backend = session_sqlite::SqliteSessionBackend::open_locked(&guard)
        .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
    drop(guard);
    match backend
        .migrate_from_jsonl(workspace_dir)
        .map_err(|e| std::io::Error::other(format!("{e:#}")))?
    {
        return Ok(0);
    }
    let recovered = session_events::upgrade::readers::recover_abandoned_turns_at(data_dir)?;
    if recovered > 0 {
        ::zeroclaw_log::record!(
            WARN,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                .with_attrs(::serde_json::json!({ "sessions": recovered })),
            "marked session turns left running by a previous process as failed"
        );
    }
    Ok(recovered)
}

#[cfg(test)]
mod tests {
    #[test]
    fn recovery_creates_no_store() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert_eq!(
            super::recover_abandoned_session_turns(tmp.path()).unwrap(),
            0
        );
        assert!(!tmp.path().join("sessions").exists());
    }
}

//! Channel infrastructure: session backends, debouncing, and stall watchdog.
//! These are cross-cutting utilities used by multiple channel implementations.

pub mod acp_session_store;
pub mod cli_input;
pub mod conversation_owners;
pub mod cost_ledger;
pub mod cron_expr;
pub mod debounce;
pub mod gateway_session;
pub mod health;
pub mod net_guard;
pub mod redact;
pub mod restart;
pub mod session_backend;
pub mod session_events;
pub mod session_prompts;
pub mod session_queue;
pub mod session_repository;
pub mod session_sqlite;
pub mod session_store;
pub mod shell_output;
pub mod stall_watchdog;
pub mod truncate;
pub mod util;

use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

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

pub fn make_session_backend(
    workspace_dir: &Path,
    backend: &str,
) -> std::io::Result<Arc<dyn SessionBackend>> {
    match backend {
        "jsonl" => {
            let store = session_store::SessionStore::new(workspace_dir)?;
            Ok(Arc::new(store))
        }
        "sqlite" => Ok(Arc::new(open_sqlite_with_jsonl_import(workspace_dir)?)),
        other => {
            ::zeroclaw_log::record!(
                WARN,
                ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note)
                    .with_outcome(::zeroclaw_log::EventOutcome::Unknown)
                    .with_attrs(::serde_json::json!({"other": other})),
                "Unknown session_backend ''; falling back to sqlite. \
                 Valid values: 'sqlite' (default), 'jsonl'."
            );
            Ok(Arc::new(open_sqlite_with_jsonl_import(workspace_dir)?))
        }
    }
}

/// Data directories whose startup recovery this process has already claimed,
/// by resolved location, so two spellings of one directory are one claim.
static STARTUP_RECOVERY_CLAIMED: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>,
> = std::sync::LazyLock::new(Default::default);

/// Settle the session turns a previous process left marked "running" under
/// `data_dir`, and return how many there were.
///
/// The caller must hold process ownership of `data_dir` and must not have
/// admitted a turn yet. The first time a process owns a data directory is
/// the one moment it knows no turn is running there: whoever marked them is
/// gone. Each such turn is recorded as "error" with its history kept, and
/// nothing is restarted.
///
/// It acts once per process for a directory. Every later call returns
/// `Ok(0)` without looking, because by then a running turn may be this
/// process's own. That holds after a failed attempt too: the error is
/// returned once, and the turns stay as they are until the next process
/// start.
///
/// Run state lives only in the SQLite store, so that store is settled
/// whenever it exists, whichever backend is configured now: a later reload
/// may switch to it. It is neither created nor migrated for this.
pub fn recover_abandoned_session_turns(data_dir: &Path) -> std::io::Result<usize> {
    let identity = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    if !STARTUP_RECOVERY_CLAIMED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(identity)
    {
        return Ok(0);
    }
    let recovered = session_sqlite::SqliteSessionBackend::recover_abandoned_turns_at(data_dir)?;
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

fn open_sqlite_with_jsonl_import(
    workspace_dir: &Path,
) -> std::io::Result<session_sqlite::SqliteSessionBackend> {
    let backend = session_sqlite::SqliteSessionBackend::new(workspace_dir)
        .map_err(|e| std::io::Error::other(format!("{e:#}")))?;
    match backend
        .migrate_from_jsonl(workspace_dir)
        .map_err(|e| std::io::Error::other(format!("{e:#}")))?
    {
        0 => {}
        n => ::zeroclaw_log::record!(
            INFO,
            ::zeroclaw_log::Event::new(module_path!(), ::zeroclaw_log::Action::Note),
            &format!(
                "session_backend=sqlite: completed {n} legacy JSONL session migration \
             handoff(s) from {}/sessions to *.jsonl.migrated.",
                workspace_dir.display()
            )
        ),
    }
    Ok(backend)
}

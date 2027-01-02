//! Memory store selection, shared by config validation and the runtime factories.
use crate::multi_agent::MemoryBackendKind as Backend;
use crate::schema::{Config, MemoryConfig};
use crate::validation_bail;
use anyhow::Result;

/// Extract the backend kind from a V3 dotted reference (`<kind>.<alias>`).
/// Bare names (`"sqlite"`) are returned as-is. Returned lowercase.
pub fn backend_kind_from_dotted(memory_backend: &str) -> String {
    let backend = memory_backend.trim();
    backend
        .split_once('.')
        .map_or(backend, |(kind, _)| kind)
        .to_ascii_lowercase()
}

/// Local Markdown and disabled agents bypass the install-wide backend.
pub enum AgentMemorySource {
    WorkspaceMarkdown,
    Disabled,
    InstallWide,
}

impl AgentMemorySource {
    pub fn for_backend(backend: Backend) -> Self {
        match backend {
            Backend::Markdown => Self::WorkspaceMarkdown,
            Backend::None => Self::Disabled,
            Backend::Sqlite
            | Backend::Turso
            | Backend::Postgres
            | Backend::Mariadb
            | Backend::Qdrant => Self::InstallWide,
        }
    }
}

impl MemoryConfig {
    /// Resolve the installation's backend before opening or maintaining a store.
    /// The caller supplies its build capability so a config-only feature cannot enable an engine.
    pub fn checked_backend_kind(&self, turso_available: bool) -> Result<String> {
        let kind = backend_kind_from_dotted(&self.backend);
        if kind == "turso" {
            if !turso_available {
                validation_bail!(
                    InvalidFormat,
                    "memory.backend",
                    "memory backend 'turso' requires a build with `--features memory-turso`"
                );
            }
            if self.backend.contains('.') {
                validation_bail!(
                    InvalidFormat,
                    "memory.backend",
                    "Turso uses a local store without a storage alias; use memory.backend = \"turso\" instead of {:?}",
                    self.backend
                );
            }
        }
        Ok(kind)
    }
}

impl Backend {
    /// Workspace Markdown and disabled memory do not use the installation's store.
    pub fn check_install_store(self, alias: &str, install_kind: &str) -> Result<()> {
        if matches!(
            AgentMemorySource::for_backend(self),
            AgentMemorySource::InstallWide
        ) && (self == Backend::Turso) != (install_kind == "turso")
        {
            validation_bail!(
                InvalidFormat,
                format!("agents.{alias}.memory.backend"),
                "agent {alias:?} selects {self:?}, but uses the installation's store (memory.backend = {install_kind:?}); the agent and installation must agree on whether to use Turso"
            );
        }
        Ok(())
    }
}

impl Config {
    /// Validate install-wide and named-agent selections without opening any stores.
    pub fn checked_memory_backend(&self, turso_available: bool) -> Result<String> {
        let kind = self.memory.checked_backend_kind(turso_available)?;
        for (alias, agent) in &self.agents {
            agent.memory.backend.check_install_store(alias, &kind)?;
        }
        Ok(kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_turso_requires_explicit_install_store_agreement() -> Result<()> {
        for backend in [Backend::None, Backend::Markdown] {
            backend.check_install_store("scribe", "turso")?;
        }
        Backend::Postgres.check_install_store("scribe", "sqlite")?;
        Backend::Mariadb.check_install_store("scribe", "mariadb")?;
        assert!(
            Backend::Mariadb
                .check_install_store("scribe", "turso")
                .is_err()
        );
        Backend::Turso.check_install_store("scribe", "turso")?;
        Ok(())
    }
}

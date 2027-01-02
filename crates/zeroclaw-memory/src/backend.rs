#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum MemoryBackendKind {
    Hindsight,
    Sqlite,
    Postgres,
    Mariadb,
    Mysql,
    Qdrant,
    Markdown,
    None,
    Unknown,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct MemoryBackendProfile {
    pub key: &'static str,
    pub label: &'static str,
    pub auto_save_default: bool,
    pub uses_sqlite_hygiene: bool,
    pub sqlite_based: bool,
    pub optional_dependency: bool,
}

const HINDSIGHT_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "hindsight",
    label: "Hindsight — long-term recall and reflection via a managed or external service",
    auto_save_default: true,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: true,
};

const SQLITE_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "sqlite",
    label: "SQLite with Vector Search (recommended) — fast, hybrid search, embeddings",
    auto_save_default: true,
    uses_sqlite_hygiene: true,
    sqlite_based: true,
    optional_dependency: false,
};

const MARKDOWN_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "markdown",
    label: "Markdown Files — simple, human-readable, no dependencies",
    auto_save_default: true,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: false,
};

const POSTGRES_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "postgres",
    label: "PostgreSQL — remote durable storage via [storage.postgres.<alias>]",
    auto_save_default: true,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: true,
};

const MARIADB_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "mariadb",
    label: "MariaDB — remote durable storage via [storage.mariadb.<alias>] (keyword recall, no vector search)",
    auto_save_default: true,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: true,
};

const MYSQL_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "mysql",
    label: "MySQL — remote durable storage via [storage.mysql.<alias>] (keyword recall, no vector search)",
    auto_save_default: true,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: true,
};

const QDRANT_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "qdrant",
    label: "Qdrant — vector database for semantic search via [storage.qdrant.<alias>]",
    auto_save_default: true,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: false,
};

const NONE_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "none",
    label: "None — disable persistent memory",
    auto_save_default: false,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: false,
};

const CUSTOM_PROFILE: MemoryBackendProfile = MemoryBackendProfile {
    key: "custom",
    label: "Custom backend — extension point",
    auto_save_default: true,
    uses_sqlite_hygiene: false,
    sqlite_based: false,
    optional_dependency: false,
};

const SELECTABLE_MEMORY_BACKENDS: [MemoryBackendProfile; 5] = [
    SQLITE_PROFILE,
    POSTGRES_PROFILE,
    MARKDOWN_PROFILE,
    HINDSIGHT_PROFILE,
    NONE_PROFILE,
];

pub fn selectable_memory_backends() -> &'static [MemoryBackendProfile] {
    &SELECTABLE_MEMORY_BACKENDS
}

pub fn default_memory_backend_key() -> &'static str {
    SQLITE_PROFILE.key
}

pub fn classify_memory_backend(backend: &str) -> MemoryBackendKind {
    // Only the explicit "none" disables memory. A blank value is not a
    // choice someone wrote down, so it classifies as unknown and fails
    // construction like any other unrecognised name.
    match backend {
        "hindsight" => MemoryBackendKind::Hindsight,
        "sqlite" => MemoryBackendKind::Sqlite,
        "postgres" => MemoryBackendKind::Postgres,
        "mariadb" => MemoryBackendKind::Mariadb,
        "mysql" => MemoryBackendKind::Mysql,
        "qdrant" => MemoryBackendKind::Qdrant,
        "markdown" => MemoryBackendKind::Markdown,
        "none" => MemoryBackendKind::None,
        _ => MemoryBackendKind::Unknown,
    }
}

pub fn memory_backend_profile(backend: &str) -> MemoryBackendProfile {
    match classify_memory_backend(backend) {
        MemoryBackendKind::Hindsight => HINDSIGHT_PROFILE,
        MemoryBackendKind::Sqlite => SQLITE_PROFILE,
        MemoryBackendKind::Postgres => POSTGRES_PROFILE,
        MemoryBackendKind::Mariadb => MARIADB_PROFILE,
        MemoryBackendKind::Mysql => MYSQL_PROFILE,
        MemoryBackendKind::Qdrant => QDRANT_PROFILE,
        MemoryBackendKind::Markdown => MARKDOWN_PROFILE,
        MemoryBackendKind::None => NONE_PROFILE,
        MemoryBackendKind::Unknown => CUSTOM_PROFILE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_known_backends() {
        assert_eq!(classify_memory_backend("sqlite"), MemoryBackendKind::Sqlite);
        assert_eq!(
            classify_memory_backend("postgres"),
            MemoryBackendKind::Postgres
        );
        assert_eq!(
            classify_memory_backend("mariadb"),
            MemoryBackendKind::Mariadb
        );
        assert_eq!(
            classify_memory_backend("mysql"),
            MemoryBackendKind::Mysql,
            "mysql is a distinct backend with its own storage map"
        );
        assert_eq!(
            classify_memory_backend("markdown"),
            MemoryBackendKind::Markdown
        );
        assert_eq!(classify_memory_backend("none"), MemoryBackendKind::None);
    }

    #[test]
    fn classify_unknown_backend() {
        assert_eq!(classify_memory_backend("redis"), MemoryBackendKind::Unknown);
    }

    /// The removed Lucid backend is no longer a kind or an onboarding
    /// option. Classifying it gives `Unknown`, which is why the factory
    /// refuses it before classification.
    #[test]
    fn lucid_is_no_longer_a_backend_kind_or_an_onboarding_option() {
        assert_eq!(classify_memory_backend("lucid"), MemoryBackendKind::Unknown);
        assert!(
            !selectable_memory_backends()
                .iter()
                .any(|backend| backend.key == "lucid")
        );
    }

    #[test]
    fn selectable_backends_are_ordered_for_onboarding() {
        let backends = selectable_memory_backends();
        assert_eq!(backends.len(), 5);
        assert_eq!(backends[0].key, "sqlite");
        assert_eq!(backends[1].key, "postgres");
        assert_eq!(backends[2].key, "markdown");
        assert_eq!(backends[3], memory_backend_profile("hindsight"));
        assert_eq!(backends[4].key, "none");
        assert!(
            !backends
                .iter()
                .any(|backend| backend.key == "mariadb" || backend.key == "mysql"),
            "MariaDB and MySQL are config-driven and must not be fresh onboarding options"
        );
    }

    #[test]
    fn storage_labels_match_backend_table_for_postgres_picker_item() {
        let postgres = selectable_memory_backends()
            .iter()
            .find(|backend| backend.key == "postgres")
            .expect("PostgreSQL is selectable");
        assert!(
            postgres.label.contains("[storage.postgres.<alias>]"),
            "{}",
            postgres.label
        );
    }

    #[test]
    fn storage_labels_match_backend_table_for_qdrant_profile() {
        let label = memory_backend_profile("qdrant").label;
        assert!(label.contains("[storage.qdrant.<alias>]"), "{label}");
    }

    #[test]
    fn postgres_profile_is_optional_non_sqlite_backend() {
        let profile = memory_backend_profile("postgres");
        assert!(!profile.sqlite_based);
        assert!(profile.optional_dependency);
        assert!(!profile.uses_sqlite_hygiene);
        assert!(profile.auto_save_default);
    }

    #[test]
    fn mariadb_profile_is_optional_non_sqlite_backend_without_vectors() {
        let profile = memory_backend_profile("mariadb");
        assert!(!profile.sqlite_based);
        assert!(profile.optional_dependency);
        assert!(!profile.uses_sqlite_hygiene);
        assert!(profile.auto_save_default);
        assert!(
            profile.label.contains("no vector search"),
            "the profile label must state the keyword-only contract: {}",
            profile.label
        );
    }

    #[test]
    fn mysql_profile_is_optional_non_sqlite_backend_without_vectors() {
        let profile = memory_backend_profile("mysql");
        assert_eq!(profile.key, "mysql");
        assert!(!profile.sqlite_based);
        assert!(profile.optional_dependency);
        assert!(!profile.uses_sqlite_hygiene);
        assert!(profile.auto_save_default);
        assert!(
            profile.label.contains("[storage.mysql.<alias>]"),
            "{}",
            profile.label
        );
        assert!(
            profile.label.contains("no vector search"),
            "{}",
            profile.label
        );
    }

    #[test]
    fn unknown_profile_preserves_extensibility_defaults() {
        let profile = memory_backend_profile("custom-memory");
        assert_eq!(profile.key, "custom");
        assert!(profile.auto_save_default);
        assert!(!profile.uses_sqlite_hygiene);
    }

    #[test]
    fn classify_recognizes_qdrant_even_though_it_is_not_selectable() {
        // Qdrant is a known backend kind but is omitted from the onboarding
        // list, so it was missing from the classify coverage above.
        assert_eq!(classify_memory_backend("qdrant"), MemoryBackendKind::Qdrant);
        assert!(
            !selectable_memory_backends()
                .iter()
                .any(|b| b.key == "qdrant"),
            "qdrant is configurable but not an onboarding option"
        );
    }

    #[test]
    fn classify_treats_a_blank_backend_as_unknown_not_disabled() {
        assert_eq!(classify_memory_backend(""), MemoryBackendKind::Unknown);
        assert_eq!(classify_memory_backend("   "), MemoryBackendKind::Unknown);
    }

    #[test]
    fn each_known_backend_profile_carries_a_matching_key() {
        for name in [
            "sqlite", "postgres", "mariadb", "mysql", "qdrant", "markdown", "none",
        ] {
            assert_eq!(
                memory_backend_profile(name).key,
                name,
                "profile for {name} should carry a matching key"
            );
        }
    }

    #[test]
    fn default_backend_key_is_sqlite_and_listed_first() {
        assert_eq!(default_memory_backend_key(), "sqlite");
        assert_eq!(
            selectable_memory_backends()[0].key,
            default_memory_backend_key()
        );
    }
}

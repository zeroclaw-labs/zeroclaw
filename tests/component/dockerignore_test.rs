//! Exercise the repository's build-context rules on representative paths.

// Only the simple directory, prefix and suffix rules used in our .dockerignore.
// A later exception (such as !.env.example) overrides an earlier exclusion.
fn is_excluded(path: &str) -> bool {
    include_str!("../../.dockerignore")
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .find_map(|line| {
            let rule = line.strip_prefix('!').unwrap_or(line).trim_end_matches('/');
            let matched = if let Some(suffix) = rule.strip_prefix('*') {
                path.ends_with(suffix)
            } else if let Some(prefix) = rule.strip_suffix('*') {
                path.starts_with(prefix)
            } else {
                path == rule
                    || path
                        .strip_prefix(rule)
                        .is_some_and(|tail| tail.starts_with('/'))
            };
            matched.then_some(!line.starts_with('!'))
        })
        .unwrap_or(false)
}

#[test]
fn dockerignore_excludes_security_critical_paths() {
    for path in [
        ".git",
        ".git/config",
        ".git/objects/pack/pack-abc123.pack",
        ".githooks",
        "target",
        "target/debug/zeroclaw",
        "target/release/zeroclaw",
        "docs",
        "examples",
        "README.md",
        "CHANGELOG.md",
        "CONTRIBUTING.md",
        "zeroclaw.png",
        "logo.png",
        "brain.db",
        "memory.db",
        "brain.db-journal",
        ".DS_Store",
        ".github",
        ".github/workflows/ci.yml",
        "deny.toml",
        "LICENSE",
        ".env",
        ".env.production",
        ".tmp_build",
    ] {
        assert!(
            is_excluded(path),
            "{path} should be excluded from the build context"
        );
    }
}

#[test]
fn dockerignore_does_not_exclude_build_essentials() {
    for path in [
        "Cargo.toml",
        "Cargo.lock",
        "src",
        "src/main.rs",
        ".env.example",
    ] {
        assert!(!is_excluded(path), "{path} should be in the build context");
    }
}

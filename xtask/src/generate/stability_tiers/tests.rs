use super::*;

const PAGE_FIXTURE: &str = "Intro\n\
<!-- >>> generated:crate-tiers by `cargo generate stability-tiers` - do not edit <<< -->\n\
| old crate table |\n\
<!-- >>> end generated:crate-tiers <<< -->\n\
Text between the tables\n\
<!-- >>> generated:feature-crates by `cargo generate stability-tiers` - do not edit <<< -->\n\
| old feature table |\n\
<!-- >>> end generated:feature-crates <<< -->\n\
Trailing prose\n";

const DATA: &str = r#"
[packages]
base = { purpose = "Base crate", tier = "Beta", target = { goal = "Stable", version = "1.0.0" } }
[[features]]
name = "Model selection"
includes = "[Profiles](../providers/overview.md)"
packages = ["base"]
"#;

fn inventory(version: &str) -> Inventory {
    Inventory {
        version: version.parse().unwrap(),
        packages: BTreeMap::from([
            ("base".into(), PathBuf::new()),
            ("new".into(), "crates/new".into()),
        ]),
    }
}

#[test]
fn target_version_does_not_change_a_tier() {
    let registry: Registry = toml::from_str(DATA).unwrap();
    let before = inventory("1.0.0-rc.1");
    let after = inventory("1.0.0+build.1");
    let page = registry.render(&before, PAGE_FIXTURE).unwrap();
    assert_eq!(registry.render(&after, &page).unwrap(), page);
    assert!(page.contains("| Base crate | `base` | Beta | Stable at v1.0.0 |"));
    assert!(page.contains("| Description pending | `new` | Not assigned |  |"));
    assert!(page.contains("| Model selection | [Profiles](../providers/overview.md) | `base` |"));
    assert!(page.starts_with("Intro\n") && page.ends_with("Trailing prose\n"));
    assert!(page.contains("\nText between the tables\n"));
    let pending = registry.report(&before, None).unwrap();
    assert!(pending.contains("Targets reached or passed (0)"));
    let reached = registry
        .report(&after, Some(&BTreeSet::from(["base".into()])))
        .unwrap();
    assert!(reached.contains("Targets reached or passed (1)"));
    assert!(reached.contains("current Beta · planned Stable at v1.0.0"));
    assert!(reached.contains("`base` · Model selection"));
    assert!(reached.contains("`new` has no registry entry"));
}

#[test]
fn reject_unknown_tiers_typos_stale_packages_and_broken_feature_links() {
    let current = inventory("0.9.1");
    for invalid in [
        DATA.replace("Beta", "Almost"),
        DATA.replace("Model selection", "[Label](somewhere)"),
        DATA.replace("goal = \"Stable\"", "goal = \"**Stable**\""),
        DATA.replace("tier =", "teir ="),
        DATA.replace("1.0.0", "soon"),
        DATA.replace("base =", "renamed ="),
        DATA.replace("Base crate", "Base|extra column"),
        DATA.replace("Base crate", "Base\\nsecond row"),
        DATA.replace("Base crate", "{{#include other.md}}"),
        DATA.replace("[\"base\"]", "[\"missing\"]"),
        DATA.replace("[\"base\"]", "[\"base\", \"base\"]"),
        DATA.replace("[\"base\"]", "[]"),
        format!("{DATA}\n[[features]]\nname='Model selection'\nincludes='Other'\npackages=['new']"),
    ] {
        let result = toml::from_str::<Registry>(&invalid)
            .map_err(anyhow::Error::from)
            .and_then(|r| r.render(&current, PAGE_FIXTURE));
        assert!(result.is_err(), "accepted invalid registry {invalid}");
    }
}

#[test]
fn malformed_table_boundaries_cannot_overwrite_prose() {
    let inventory = inventory("1.0.0");
    let registry: Registry = toml::from_str(DATA).unwrap();
    let markers = PAGE_FIXTURE
        .lines()
        .filter(|s| s.starts_with("<!--"))
        .collect::<Vec<_>>();
    for m in &markers {
        assert!(
            registry
                .render(&inventory, &PAGE_FIXTURE.replace(m, ""))
                .is_err()
        );
        assert!(
            registry
                .render(&inventory, &format!("{PAGE_FIXTURE}{m}"))
                .is_err()
        );
    }
    for order in [[1, 0, 2, 3], [0, 2, 1, 3], [2, 3, 0, 1]] {
        let bad = order.map(|i| markers[i]).join("\n");
        assert!(
            registry.render(&inventory, &bad).is_err(),
            "accepted reordered markers {order:?}"
        );
    }
    let misplaced = PAGE_FIXTURE.replace(
        markers[1],
        &format!("Keep my hand-written note.\n{}", markers[1]),
    );
    assert!(registry.render(&inventory, &misplaced).is_err());
    let quoted = format!("```md\n{PAGE_FIXTURE}```\n");
    assert!(registry.render(&inventory, &quoted).is_err());
}

fn workspace() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "").unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
members = ["apps/app", "tools/dev", "crates/new/tests/fixtures/fixture"]
[package]
name = "base"
version = "0.9.1"
edition = "2021"
[dependencies]
new = { path = "crates/new" }
"#,
    )
    .unwrap();
    for (dir, name) in [
        ("crates/new", "new"),
        ("apps/app", "app"),
        ("tools/dev", "dev"),
        ("crates/new/tests/fixtures/fixture", "fixture"),
    ] {
        std::fs::create_dir_all(root.join(dir).join("src")).unwrap();
        std::fs::write(root.join(dir).join("src/lib.rs"), "").unwrap();
        std::fs::write(
            root.join(dir).join("Cargo.toml"),
            format!("[package]\nname='{name}'\nversion='1.3.0'\nedition='2021'\n"),
        )
        .unwrap();
    }
    let page = root.join(PAGE);
    std::fs::create_dir_all(page.parent().unwrap()).unwrap();
    std::fs::write(page, PAGE_FIXTURE).unwrap();
    std::fs::write(root.join(REGISTRY), DATA).unwrap();
    temp
}

#[test]
fn cargo_includes_implicit_members_and_skips_tools_and_fixtures() {
    let w = workspace();
    let actual = Inventory::load(w.path()).unwrap();
    assert_eq!(
        actual
            .packages
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["app", "base", "new"]
    );
    assert_eq!(actual.version.to_string(), "0.9.1");
}

#[test]
fn check_and_report_never_edit_the_page() {
    let w = workspace();
    let root = w.path();
    let read = || std::fs::read_to_string(root.join(PAGE)).unwrap();
    assert!(run(root, true, false, None).is_err());
    run(root, false, true, None).unwrap();
    assert_eq!(read(), PAGE_FIXTURE);
    run(root, false, false, None).unwrap();
    let refreshed = read();
    assert_ne!(refreshed, PAGE_FIXTURE);
    run(root, true, true, None).unwrap();
    run(root, false, false, None).unwrap();
    assert_eq!(read(), refreshed);
    std::fs::write(root.join(REGISTRY), DATA.replace("base =", "gone =")).unwrap();
    assert!(run(root, false, false, None).is_err());
    assert_eq!(read(), refreshed);
}

#[test]
fn review_file_moves_for_both_owners_without_matching_prefixes_or_fixtures() {
    let mut inv = inventory("0.9.1");
    inv.packages.insert("ui".into(), "apps/terminal".into());
    let moved = b"src/skills.rs\0crates/new/src/skills.rs\0apps/terminal/src/a file.rs\0";
    assert_eq!(
        owners_of_paths(&inv, moved),
        BTreeSet::from(["base".into(), "new".into(), "ui".into()])
    );
    assert!(owners_of_paths(&inv, b"crates/newer/src/x.rs\0crates/new/tests/fixtures/support/src/lib.rs\0apps/terminal/README.md\0").is_empty());
}

#[test]
fn checked_in_reference_matches_the_real_workspace() {
    run(&crate::util::repo_root(), true, false, None).unwrap();
}

#[test]
fn report_removed_or_moved_packages_even_after_registry_cleanup() {
    let inv = inventory("1.0.0");
    let changed = owners_of_paths(
        &inv,
        b"crates/former/Cargo.toml\0crates/former/src/lib.rs\0crates/new/src/moved.rs\0build.rs\0",
    );
    assert!(changed.contains("crates/former"));
    assert!(changed.contains("new") && changed.contains("base"));
}

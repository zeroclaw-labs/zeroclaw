//! Cargo owns membership. Core owns annotations and feature associations.
//! Never infer a promotion from a release number, a target or a related package.

use super::docs::{markdown_begin, markdown_end, splice_generated};
use anyhow::{Context, Result, ensure};
use cargo_metadata::{MetadataCommand, semver::Version};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

const COMMAND: &str = "stability-tiers";
const PAGE: &str = "docs/book/src/maintainers/stability-tiers.md";
const REGISTRY: &str = "docs/book/stability-tiers.toml";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    packages: BTreeMap<String, Annotation>,
    features: Vec<Feature>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Annotation {
    purpose: String,
    tier: Option<Tier>,
    target: Option<Target>,
}

#[derive(Deserialize)]
enum Tier {
    Stable,
    Beta,
    Experimental,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    goal: String,
    version: Version,
    note: Option<String>,
}

impl Target {
    fn label(&self) -> String {
        let mut value = format!("{} at v{}", self.goal, self.version);
        if let Some(note) = &self.note {
            value.push_str(&format!(" ({note})"));
        }
        value
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Feature {
    name: String,
    includes: String,
    packages: Vec<String>,
}

struct Inventory {
    version: Version,
    // Relative package directories, including the root (empty path).
    packages: BTreeMap<String, PathBuf>,
}

impl Inventory {
    fn load(root: &Path) -> Result<Self> {
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .no_deps()
            .other_options(vec!["--locked".into(), "--offline".into()])
            .exec()?;
        let version = metadata
            .root_package()
            .context("missing root package")?
            .version
            .clone();
        let mut packages = BTreeMap::new();
        for pkg in metadata.workspace_packages() {
            let dir = pkg
                .manifest_path
                .parent()
                .context("missing package directory")?
                .strip_prefix(&metadata.workspace_root)?
                .as_std_path();
            // Direct packages only. Test fixtures, tools and xtask are outside this scope.
            if dir.as_os_str().is_empty()
                || (dir.components().count() == 2
                    && (dir.starts_with("crates") || dir.starts_with("apps")))
            {
                ensure!(
                    packages.insert(pkg.name.clone(), dir.to_owned()).is_none(),
                    "duplicate product package {}",
                    pkg.name
                );
            }
        }
        Ok(Self { version, packages })
    }
}

fn cell(value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.trim() == value
            && !value.contains(['|', '\r', '\n', '<', '>'])
            && !value.contains("{{#"),
        "expected a non-empty, single Markdown table cell, got {value:?}"
    );
    Ok(())
}

// These labels also appear in GitHub job summaries. Only the table descriptions
// and example links accept inline Markdown.
fn label(value: &str) -> Result<()> {
    cell(value)?;
    ensure!(
        value
            .chars()
            .all(|c| c.is_alphanumeric() || " -.,()/+".contains(c)),
        "expected plain text in the stability report, got {value:?}"
    );
    Ok(())
}

impl Registry {
    fn tier(&self, name: &str) -> &'static str {
        match self
            .packages
            .get(name)
            .and_then(|entry| entry.tier.as_ref())
        {
            Some(Tier::Stable) => "Stable",
            Some(Tier::Beta) => "Beta",
            Some(Tier::Experimental) => "Experimental",
            None => "Not assigned",
        }
    }

    fn validate(&self, inventory: &Inventory) -> Result<()> {
        for (name, entry) in &self.packages {
            ensure!(
                inventory.packages.contains_key(name),
                "{REGISTRY}: {name} no longer exists in the product inventory. Review removed or renamed packages before updating tiers."
            );
            cell(&entry.purpose).with_context(|| format!("invalid purpose for {name}"))?;
            if let Some(target) = &entry.target {
                label(&target.goal).with_context(|| format!("invalid milestone for {name}"))?;
                if let Some(note) = &target.note {
                    label(note)?;
                }
            }
        }
        let mut groups = BTreeSet::new();
        ensure!(!self.features.is_empty(), "missing feature mappings");
        for feature in &self.features {
            label(&feature.name)?;
            cell(&feature.includes)?;
            ensure!(
                groups.insert(&feature.name),
                "duplicate feature {}",
                feature.name
            );
            ensure!(
                !feature.packages.is_empty(),
                "missing owner for {}",
                feature.name
            );
            let mut seen = BTreeSet::new();
            for name in &feature.packages {
                ensure!(
                    inventory.packages.contains_key(name),
                    "{} refers to unknown package {name}",
                    feature.name
                );
                ensure!(seen.insert(name), "duplicate {name} in {}", feature.name);
            }
        }
        Ok(())
    }

    fn render(&self, inventory: &Inventory, page: &str) -> Result<String> {
        self.validate(inventory)?;
        // Reject fenced examples and swapped or interleaved pairs before any write.
        let mut comments = pulldown_cmark::Parser::new(page).filter_map(|event| match event {
            pulldown_cmark::Event::Html(text) if text.starts_with("<!-- >>> ") => Some(text),
            _ => None,
        });
        for zone in ["crate-tiers", "feature-crates"] {
            let begin = markdown_begin(zone, COMMAND);
            let end = markdown_end(zone);
            for expected in [&begin, &end] {
                ensure!(
                    comments
                        .next()
                        .is_some_and(|text| text.trim() == expected.as_str()),
                    "{PAGE}: expected a standalone {expected} in table order"
                );
            }
            // A displaced end marker must not silently consume a heading or paragraph.
            let table = page
                .split_once(&begin)
                .and_then(|(_, rest)| rest.split_once(&end))
                .context("malformed stability table")?
                .0;
            ensure!(
                table
                    .lines()
                    .all(|l| l.trim().is_empty() || (l.starts_with('|') && l.ends_with('|'))),
                "{PAGE}: unexpected prose inside {zone}, check the markers"
            );
        }
        ensure!(
            comments.next().is_none(),
            "{PAGE}: unexpected generated region"
        );
        let mut tiers =
            String::from("\n| What it does | Crate | Tier | Planned |\n|---|---|---|---|\n");
        for name in inventory.packages.keys() {
            let entry = self.packages.get(name);
            let purpose = entry.map_or("Description pending", |e| e.purpose.as_str());
            let tier = self.tier(name);
            let plan = entry
                .and_then(|e| e.target.as_ref())
                .map(Target::label)
                .unwrap_or_default();
            writeln!(tiers, "| {purpose} | `{name}` | {tier} | {plan} |")?;
        }
        let mut features =
            String::from("\n| Feature | Includes | Related crates |\n|---|---|---|\n");
        for feature in &self.features {
            let packages = feature
                .packages
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(
                features,
                "| {} | {} | {packages} |",
                feature.name, feature.includes
            )?;
        }
        let page = splice_generated(page, COMMAND, "crate-tiers", &tiers)?;
        splice_generated(&page, COMMAND, "feature-crates", &features)
    }

    fn report(&self, inventory: &Inventory, changed: Option<&BTreeSet<String>>) -> Result<String> {
        let mut out = format!("## Stability review for v{}\n\n", inventory.version);
        let mut unassigned = Vec::new();
        let mut targets = Vec::new();
        for name in inventory.packages.keys() {
            let entry = self.packages.get(name);
            if entry.is_none_or(|e| e.tier.is_none()) {
                unassigned.push(format!("`{name}`"));
            }
            if let Some(target) = entry.and_then(|e| e.target.as_ref())
                && target.version.cmp_precedence(&inventory.version).is_le()
            {
                targets.push(format!(
                    "`{name}` · current {} · planned {}",
                    self.tier(name),
                    target.label()
                ));
            }
        }
        writeln!(
            out,
            "{} product packages. Only a team decision changes a tier.\n",
            inventory.packages.len()
        )?;
        writeln!(out, "### No tier recorded ({})\n", unassigned.len())?;
        writeln!(
            out,
            "{}\n",
            if unassigned.is_empty() {
                "None".into()
            } else {
                unassigned.join(", ")
            }
        )?;
        writeln!(out, "### Targets reached or passed ({})\n", targets.len())?;
        if targets.is_empty() {
            writeln!(out, "None")?;
        }
        for target in targets {
            writeln!(out, "- {target}")?;
        }

        writeln!(out, "\n### Feature mappings to review\n")?;
        for name in inventory
            .packages
            .keys()
            .filter(|p| !self.packages.contains_key(*p))
        {
            writeln!(
                out,
                "- `{name}` has no registry entry. Check its purpose and feature associations."
            )?;
        }
        writeln!(out)?;
        if let Some(changed) = changed {
            writeln!(
                out,
                "Source files added or removed since the selected revision, including moves. Review these associations manually.\n"
            )?;
            for name in changed {
                if !inventory.packages.contains_key(name) {
                    writeln!(
                        out,
                        "- `{name}` · manifest change outside the current inventory. Check for a removed or moved package."
                    )?;
                    continue;
                }
                let groups = self
                    .features
                    .iter()
                    .filter(|f| f.packages.contains(name))
                    .map(|f| f.name.as_str())
                    .collect::<Vec<_>>();
                let labels = if groups.is_empty() {
                    "no mapping recorded".into()
                } else {
                    groups.join(" · ")
                };
                writeln!(out, "- `{name}` · {labels}")?;
            }
            if changed.is_empty() {
                writeln!(
                    out,
                    "No added or removed package manifests, build scripts or files under src detected."
                )?;
            }
        } else {
            writeln!(
                out,
                "Use `--report --since <previous-tag>` for source changes."
            )?;
        }
        Ok(out)
    }
}

// Treat file moves as a deletion and an addition so both owners are highlighted.
// Inspect committed source layout only. Content-only edits still need review.
fn changed_packages(root: &Path, inventory: &Inventory, base: &str) -> Result<BTreeSet<String>> {
    let sha = Command::new("git")
        .current_dir(root)
        .args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ])
        .output()?;
    ensure!(
        sha.status.success(),
        "cannot resolve stability comparison base {base:?}. Fetch the tag or commit first."
    );
    let changes = Command::new("git")
        .current_dir(root)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
            "--diff-filter=AD",
            std::str::from_utf8(&sha.stdout)?.trim(),
            "HEAD",
            "--",
            "Cargo.toml",
            "build.rs",
            "src",
            "apps",
            "crates",
        ])
        .output()?;
    ensure!(
        changes.status.success(),
        "could not compare the selected revision with HEAD"
    );
    Ok(owners_of_paths(inventory, &changes.stdout))
}

fn owners_of_paths(inventory: &Inventory, paths: &[u8]) -> BTreeSet<String> {
    let mut changed = BTreeSet::new();
    for bytes in paths.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let raw = String::from_utf8_lossy(bytes);
        let path = Path::new(raw.as_ref());
        let (dir, file) = if path.starts_with("apps") || path.starts_with("crates") {
            let dir: PathBuf = path.components().take(2).collect();
            let file = path.components().skip(2).collect::<PathBuf>();
            (dir, file)
        } else {
            (PathBuf::new(), path.to_owned())
        };
        let manifest = file == Path::new("Cargo.toml");
        if !manifest && !file.starts_with("src") && file != Path::new("build.rs") {
            continue;
        }
        if let Some((name, _)) = inventory.packages.iter().find(|(_, entry)| **entry == dir) {
            changed.insert(name.clone());
        } else if manifest {
            // A deleted package has no Cargo metadata at HEAD. Report its former
            // directory but never render untrusted filenames as Markdown.
            let name = dir.to_string_lossy().replace('\\', "/");
            if name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/-._".contains(c))
            {
                changed.insert(name);
            } else {
                changed.insert("unlisted package".into());
            }
        }
    }
    changed
}

/// Refuse stale tracked tables without modifying a developer's tree during a book build.
pub fn check_reference(root: &Path) -> Result<()> {
    run(root, true, false, None)
}

/// The default action refreshes the two tables. Both flags are read-only.
pub fn run(root: &Path, check: bool, report: bool, since: Option<&str>) -> Result<()> {
    let inventory = Inventory::load(root)?;
    let registry: Registry = toml::from_str(&std::fs::read_to_string(root.join(REGISTRY))?)
        .with_context(|| format!("invalid {REGISTRY}"))?;
    let path = root.join(PAGE);
    let current = std::fs::read_to_string(&path)?;
    let rendered = registry.render(&inventory, &current)?;
    if report {
        let changed = since
            .map(|base| changed_packages(root, &inventory, base))
            .transpose()?;
        print!("{}", registry.report(&inventory, changed.as_ref())?);
    }
    if check {
        ensure!(
            current == rendered,
            "{PAGE} is out of date. Run `cargo generate stability-tiers` and commit the updated page."
        );
    } else if !report && current != rendered {
        std::fs::write(&path, rendered)?;
        eprintln!("Updated {PAGE}");
    }
    Ok(())
}

#[cfg(test)]
mod tests;

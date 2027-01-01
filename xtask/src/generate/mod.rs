//! Maintainer surface generation. `cargo generate installers` renders install
//! surfaces from canonical route semantics; `cargo generate review-docs`
//! materializes repeated PR-review policy. Typed specs own policy, renderers
//! own generated content, and text outside generated zones stays hand-authored.

pub mod container;
pub mod container_base;
pub mod docker_tags;
pub mod docs;
pub mod flake;
pub mod install_sh;
pub mod openrpc;
pub mod packaging;
pub mod release;
pub mod review_docs;
pub mod runtime_locales;
pub mod setup_bat;
pub mod sop_syntax;
pub mod spec;
pub mod stability_tiers;
pub mod tools_ftl;
pub mod zerocode_themes;

use container::ContainerSurface;
use spec::Selection as Sel;
use std::path::{Path, PathBuf};

/// A render: given the workspace root and the file's current content, produce
/// either a whole-file rendering or a rendering with sentinel zones spliced.
type Render = fn(&Path, &str) -> anyhow::Result<String>;

/// One registered surface: a canonical name and the file it owns + how to
/// render it. The registry is the single list of "what we generate".
struct Surface {
    name: &'static str,
    file: &'static str,
    render: Render,
}

/// The surface registry. Adding a generated surface = one row here.
fn registry() -> Vec<Surface> {
    vec![
        Surface {
            name: "install-sh",
            file: "install.sh",
            render: |root, cur| install_sh::render_file(root, cur),
        },
        Surface {
            name: "setup-bat",
            file: "setup.bat",
            render: |root, cur| setup_bat::render_file(root, cur),
        },
        Surface {
            name: "install-docs",
            file: "docs/book/src/_snippets/install.md",
            render: docs::render_file,
        },
        Surface {
            name: "runtime-locales",
            file: "crates/zeroclaw-i18n/src/generated_locales.rs",
            render: runtime_locales::render_file,
        },
        Surface {
            name: "tools-en-ftl",
            file: "crates/zeroclaw-tools/locales/en/tools.ftl",
            render: tools_ftl::render_file,
        },
        Surface {
            name: "readme-unix-fast",
            file: "README.md",
            render: docs::render_readme_unix_fast_zone,
        },
        Surface {
            name: "linux-unix-fast",
            file: "docs/book/src/setup/linux.md",
            render: docs::render_unix_fast_command_zone,
        },
        Surface {
            name: "macos-unix-fast",
            file: "docs/book/src/setup/macos.md",
            render: docs::render_unix_fast_command_zone,
        },
        Surface {
            name: "hardware-unix-fast",
            file: "docs/book/src/hardware/subsystem.md",
            render: docs::render_unix_fast_command_zone,
        },
        Surface {
            name: "windows-prebuilt-guide",
            file: "docs/book/src/setup/windows.md",
            render: docs::render_windows_guide,
        },
        Surface {
            name: "containerfile",
            file: "Containerfile",
            render: |root, cur| containerfile_surface().render(root, cur),
        },
        Surface {
            name: "dockerfile",
            file: "Dockerfile",
            render: |root, cur| render_docker_arg(root, cur),
        },
        Surface {
            name: "dockerfile-debian",
            file: "Dockerfile.debian",
            render: |root, cur| render_docker_arg(root, cur),
        },
        Surface {
            name: "dockerfile-alpine",
            file: "Dockerfile.alpine",
            render: |root, cur| render_docker_arg(root, cur),
        },
        // Base-image pins only: the relay builds `-p zerorelay` with no feature
        // selection, so it carries no `docker-features-arg` zone and must not go
        // through `render_docker_arg`.
        Surface {
            name: "dockerfile-zerorelay",
            file: "apps/zerorelay/Dockerfile",
            render: |root, cur| container_base::splice_zones(root, cur),
        },
        Surface {
            name: "pkgbuild",
            file: "dist/aur/PKGBUILD",
            render: |root, cur| packaging::render_pkgbuild(root, cur),
        },
        Surface {
            name: "aur-srcinfo",
            file: "dist/aur/.SRCINFO",
            render: |root, cur| packaging::render_srcinfo(root, cur),
        },
        Surface {
            name: "scoop",
            file: "dist/scoop/zeroclaw.json",
            render: |root, cur| packaging::render_scoop(root, cur),
        },
        Surface {
            name: "flake",
            file: "flake.nix",
            render: |root, cur| flake::render_file(root, cur),
        },
        Surface {
            name: "release-distributions",
            file: ".github/workflows/release-stable-manual.yml",
            render: release::render_file,
        },
        Surface {
            name: "docker-tags",
            file: "dev/ci/docker-tags.toml",
            render: |root, cur| docker_tags::render_file(root, cur),
        },
        Surface {
            name: "zerocode-themes",
            file: "apps/zerocode/src/generated_themes.rs",
            render: zerocode_themes::render_file,
        },
    ]
}

/// Dockerfile-family ARG default: ships the standard Dist selection,
/// build-time overridable via --build-arg.
fn render_docker_arg(root: &Path, current: &str) -> anyhow::Result<String> {
    let body = container::render_features_arg(root, &Sel::Dist)?;
    let spliced = container::splice(current, "docker-features-arg", &body)?;
    container_base::splice_zones(root, &spliced)
}

/// Containerfile surface: standard image ships Dist for minimal/full tools;
/// fat image ships All (kitchen sink). Selections, not literals.
fn containerfile_surface() -> ContainerSurface {
    ContainerSurface {
        file: "Containerfile",
        zones: vec![
            ("container-standard", Sel::Dist, "    "),
            ("container-fat", Sel::All, "    "),
        ],
    }
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn features(
    selection_id: &str,
    target: Option<&str>,
    excluded: &[String],
) -> anyhow::Result<()> {
    let selection = Sel::from_id(selection_id).ok_or_else(|| {
        anyhow::Error::msg(format!(
            "unknown selection `{selection_id}` (known: {})",
            Sel::named()
                .iter()
                .map(Sel::id)
                .collect::<Vec<_>>()
                .join(", ")
        ))
    })?;
    let list = spec::exclude_features(
        spec::resolve_feature_list_for_target(&workspace_root(), &selection, target)?,
        excluded,
    )?;
    println!("{}", list.join(","));
    Ok(())
}

pub fn run(targets: &[String], check: bool) -> anyhow::Result<()> {
    let all = registry();
    let selected: Vec<&Surface> = if targets.is_empty() {
        all.iter().collect()
    } else {
        let mut out = Vec::new();
        for t in targets {
            let s = all
                .iter()
                .find(|s| s.name == t || s.file == t)
                .ok_or_else(|| {
                    anyhow::Error::msg(format!(
                        "unknown target `{t}` (known: {})",
                        all.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
                    ))
                })?;
            out.push(s);
        }
        out
    };

    let root = workspace_root();
    let mut drift = false;

    if !check {
        container_base::refresh_source(&root)?;
    }

    for s in selected {
        let path = root.join(s.file);
        let current = std::fs::read_to_string(&path)
            .map_err(|e| anyhow::Error::msg(format!("{}: {e}", path.display())))?;
        let rendered = (s.render)(&root, &current)?;
        if check {
            if current != rendered {
                eprintln!("DRIFT: {} is out of sync with the spec", s.name);
                drift = true;
            } else {
                println!("ok: {} in sync", s.name);
            }
        } else if current != rendered {
            std::fs::write(&path, rendered)?;
            println!("wrote {}", path.display());
        } else {
            println!("unchanged {}", path.display());
        }
    }

    if check && drift {
        anyhow::bail!("one or more installers drifted; run `cargo generate installers`");
    }
    Ok(())
}

use clap::{Parser, Subcommand};
use xtask::cmd;

#[derive(Parser)]
#[command(name = "mdbook", about = "ZeroClaw documentation tooling")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
    /// Optional tag for versioned docs output (e.g. v0.7.5). Falls back to TAG env var.
    #[arg(long)]
    tag: Option<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve docs locally with live-reload. Without --locale, builds all
    /// locales from locales.toml; with --locale, builds and watches only that one.
    Serve {
        #[arg(long)]
        locale: Option<String>,
    },
    /// Static build of all locales into docs/book/book/
    Build,
    /// Regenerate cli.md, config.md, and rustdoc API reference
    Refs,
    /// mdBook preprocessor: expand `{{#peer-group <channel>}}` directives.
    /// Invoked by mdBook via book.toml; not run directly.
    Preprocess {
        /// `supports <renderer>` probe from mdBook (exit 0 = supported).
        #[arg(value_name = "ARG")]
        arg: Option<String>,
        /// The renderer name mdBook passes after `supports`.
        #[arg(value_name = "RENDERER")]
        renderer: Option<String>,
    },
    /// mdBook preprocessor: code-format placeholder-shaped tags after translation.
    /// Invoked by mdBook via book.toml; not run directly.
    Placeholders {
        /// `supports <renderer>` probe from mdBook (exit 0 = supported).
        #[arg(value_name = "ARG")]
        arg: Option<String>,
        /// The renderer name mdBook passes after `supports`.
        #[arg(value_name = "RENDERER")]
        renderer: Option<String>,
    },
    /// Sync .po files and AI-fill translation delta
    Sync {
        #[arg(long)]
        locale: Option<String>,
        /// Re-translate all entries (quality pass, costs more)
        #[arg(long)]
        force: bool,
        /// Provider alias from `[providers.models.<kind>.<alias>]` in config.toml
        #[arg(long)]
        model_provider: Option<String>,
        /// Config directory holding config.toml and .secret-key (default:
        /// ~/.zeroclaw). Mirrors `zeroclaw --config-dir`.
        #[arg(long)]
        config_dir: Option<String>,
        /// Entries per API call (default: 50)
        #[arg(long)]
        batch: Option<usize>,
    },
    /// Show translation statistics per locale
    Stats,
    /// Validate .po file format for all locales
    Check {
        /// Also check copyable examples before cutting a translation tag.
        #[arg(long)]
        release_examples: bool,
    },
    /// Print space-separated locale codes from locales.toml (for CI use)
    Locales,
    /// Extract shared chrome layer into _shared directory
    ExtractChrome {
        version_dir: String,
        shared_dir: String,
    },
    /// Generate versions.json list of deployed documentation versions
    GenVersions,
    /// Remove orphaned root entries from the gh-pages clone (run in its root)
    PruneRoot,
    /// Retain master and the newest DOCS_KEEP_VERSIONS final releases; drop
    /// every other version dir (run in the gh-pages clone root)
    PruneVersions,
    /// Emit the gh-pages root index.html redirecting to the stable alias
    /// (stable/), or master when no stable-version.txt pointer resolves
    GenRootIndex,
    /// Emit the gh-pages root 404.html, which sends links to pruned release
    /// dirs to the same page under the stable alias
    #[command(name = "gen-root-404")]
    GenRoot404,
    /// Inject the version-selector script into deployed pages that lack it
    RetrofitSelector,
    /// Write canonical, hreflang, description and share tags into every
    /// deployed page, plus robots.txt and sitemap.xml at the root (run in the
    /// gh-pages clone root, after gen-root-index)
    GenSeo,
    /// Rebuild stable/ as a copy of the stable-pointer target, the
    /// version-less tree that canonical and sitemap URLs name (run in the
    /// gh-pages clone root, after gen-seo)
    GenStableAlias,
    /// Regenerate pc-themes.css + switcher list from the dashboard theme registry
    Themes,
    /// Regenerate hardware reference snippets from the board registry + catalog
    Hardware,
    /// Check internal links in the already-built book HTML
    Linkcheck,
    /// mdBook renderer backend: write llms.txt + llms-full.txt for agents.
    /// Invoked by `cargo mdbook build` via MDBOOK_OUTPUT; not run directly.
    Llms,
    /// Publish the stable release's llms.txt + llms-full.txt at the gh-pages
    /// root, or remove the root pair when that release has none (run in the
    /// gh-pages clone root, after gen-root-index)
    SyncRootLlms,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let tag_owned = cli.tag.or_else(|| std::env::var("TAG").ok());
    let tag = tag_owned.as_deref();
    match cli.command {
        Cmd::Serve { locale } => cmd::mdbook::serve::run(locale.as_deref(), tag),
        Cmd::Build => cmd::mdbook::build::run(tag),
        Cmd::Refs => cmd::mdbook::refs::run(tag),
        Cmd::Preprocess { arg, .. } => {
            if arg.as_deref() == Some("supports") {
                cmd::mdbook::peer_groups::supports();
            }
            let root = xtask::util::repo_root();
            cmd::mdbook::keymap::run(&root)?;
            cmd::mdbook::hardware::run(&root)?;
            cmd::mdbook::feature_matrix::run(&root)?;
            cmd::mdbook::peer_groups::run()
        }
        Cmd::Llms => cmd::mdbook::llms::run(),
        Cmd::SyncRootLlms => cmd::mdbook::llms::sync_root(std::path::Path::new(".")),
        Cmd::Placeholders { arg, .. } => {
            if arg.as_deref() == Some("supports") {
                cmd::mdbook::placeholders::supports();
            }
            cmd::mdbook::placeholders::run()
        }
        Cmd::Sync {
            locale,
            force,
            model_provider,
            config_dir,
            batch,
        } => cmd::mdbook::sync::run(
            locale.as_deref(),
            force,
            model_provider.as_deref(),
            config_dir.as_deref(),
            batch,
        ),
        Cmd::Stats => cmd::mdbook::stats::run(),
        Cmd::Check { release_examples } => cmd::mdbook::check::run(release_examples),
        Cmd::Locales => {
            cmd::mdbook::build::print_locales();
            Ok(())
        }
        Cmd::ExtractChrome {
            version_dir,
            shared_dir,
        } => cmd::mdbook::build::extract_shared_chrome(
            std::path::Path::new(&version_dir),
            std::path::Path::new(&shared_dir),
        ),
        Cmd::GenVersions => cmd::mdbook::versions::run(),
        Cmd::PruneRoot => cmd::mdbook::versions::prune_root(),
        Cmd::PruneVersions => cmd::mdbook::versions::prune_versions(),
        Cmd::GenRootIndex => cmd::mdbook::versions::gen_root_index(),
        Cmd::GenRoot404 => cmd::mdbook::versions::gen_root_404(),
        Cmd::RetrofitSelector => cmd::mdbook::versions::retrofit_selector(),
        Cmd::GenSeo => cmd::mdbook::seo::run(),
        Cmd::GenStableAlias => cmd::mdbook::versions::gen_stable_alias(),
        Cmd::Themes => cmd::mdbook::themes::run(&xtask::util::repo_root()),
        Cmd::Hardware => cmd::mdbook::hardware::run(&xtask::util::repo_root()),
        Cmd::Linkcheck => cmd::mdbook::linkcheck::check_internal_links(
            &xtask::util::repo_root(),
            tag.unwrap_or("master"),
        ),
    }
}

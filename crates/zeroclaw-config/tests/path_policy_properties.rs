//! Property tests for the path policy in `zeroclaw-config`.
//!
//! Each property states a rule that a past path-policy defect broke: a
//! forbidden entry that lost to a broader allowed root, a prefix matched by
//! characters rather than whole components, a symlink inside the workspace
//! that leads out of it, a runtime state file left writable. Every policy is
//! built from explicit values around a temporary directory, and nothing
//! outside that directory is read or written.

use std::path::{Path, PathBuf};

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use zeroclaw_api::runtime_traits::ShellDialect;
use zeroclaw_config::policy::{AutonomyLevel, SecurityPolicy};

/// The bytes of `zeroclaw`.
const SEED: u64 = 0x7A65_726F_636C_6177;

/// Every run checks the same cases unless `PROPTEST_RNG_SEED` names another
/// seed, and a failing case is reported, not written into the source tree.
fn config() -> ProptestConfig {
    let defaults = ProptestConfig::default();
    let rng_seed = match defaults.rng_seed {
        RngSeed::Random => RngSeed::Fixed(SEED),
        chosen => chosen,
    };
    ProptestConfig {
        failure_persistence: None,
        rng_seed,
        ..defaults
    }
}

/// A temporary directory and its canonical path. Policy roots are compared
/// after resolution, so the root they share must already be canonical.
fn sandbox() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("temporary directory");
    let root = dir
        .path()
        .canonicalize()
        .expect("canonical temporary directory");
    (dir, root)
}

fn base_policy(workspace: PathBuf) -> SecurityPolicy {
    SecurityPolicy {
        autonomy: AutonomyLevel::Supervised,
        workspace_dir: workspace,
        workspace_only: true,
        allowed_commands: vec!["cat".into(), "echo".into(), "touch".into()],
        forbidden_paths: Vec::new(),
        allowed_roots: Vec::new(),
        allowed_roots_read_only: Vec::new(),
        allowed_roots_write_only: Vec::new(),
        ..SecurityPolicy::default()
    }
}

/// Path components under the sandbox root. `a` is a character prefix of
/// `ab` but not a component prefix, and `x..y` holds dots without being a
/// parent-directory component.
#[cfg(unix)]
const COMPONENTS: [&str; 4] = ["a", "ab", "b", "x..y"];

#[cfg(unix)]
type Relative = Vec<&'static str>;

#[cfg(unix)]
fn relative(min: usize, max: usize) -> impl Strategy<Value = Relative> {
    prop::collection::vec(prop::sample::select(COMPONENTS.to_vec()), min..=max)
}

#[cfg(unix)]
fn under(root: &Path, relative: &[&str]) -> PathBuf {
    relative
        .iter()
        .fold(root.to_path_buf(), |path, component| path.join(component))
}

// ── Allow and deny rules ────────────────────────────────────────────────

#[cfg(unix)]
#[derive(Clone, Debug)]
struct Layout {
    workspace: Relative,
    allowed: Vec<Relative>,
    read_only: Vec<Relative>,
    write_only: Vec<Relative>,
    forbidden: Vec<Relative>,
    workspace_only: bool,
    target: Relative,
}

#[cfg(unix)]
fn layout() -> impl Strategy<Value = Layout> {
    (
        relative(1, 2),
        prop::collection::vec(relative(0, 3), 0..3),
        prop::collection::vec(relative(0, 3), 0..2),
        prop::collection::vec(relative(0, 3), 0..2),
        prop::collection::vec(relative(0, 3), 0..3),
        any::<bool>(),
        relative(0, 4),
    )
        .prop_map(
            |(workspace, allowed, read_only, write_only, forbidden, workspace_only, target)| {
                Layout {
                    workspace,
                    allowed,
                    read_only,
                    write_only,
                    forbidden,
                    workspace_only,
                    target,
                }
            },
        )
}

/// Depth of the deepest rule that contains `target`.
#[cfg(unix)]
fn deepest<'a>(rules: impl IntoIterator<Item = &'a Relative>, target: &[&str]) -> Option<usize> {
    rules
        .into_iter()
        .filter(|rule| target.starts_with(rule))
        .map(Vec::len)
        .max()
}

/// The decision the rules call for: the most specific allow and deny rules
/// compete and a tie denies; with no allow rule, a deny rule or workspace
/// confinement refuses the path.
#[cfg(unix)]
fn model(
    allow: Option<usize>,
    deny: Option<usize>,
    workspace_only: bool,
    write_only: bool,
) -> bool {
    match allow {
        Some(allow) => deny.is_none_or(|deny| deny < allow),
        None => !write_only && deny.is_none() && !workspace_only,
    }
}

/// `path` spelled with doubled separators and `.` components, which name
/// the same path.
#[cfg(unix)]
fn respelled(root: &Path, relative: &[&str], separators: &[u8]) -> String {
    let mut text = root.to_string_lossy().into_owned();
    for (component, separator) in relative
        .iter()
        .zip(separators.iter().chain(std::iter::repeat(&0)))
    {
        text.push_str(match separator % 3 {
            0 => "/",
            1 => "//",
            _ => "/./",
        });
        text.push_str(component);
    }
    text
}

#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn path_decision_follows_the_most_specific_rule(
        layout in layout(),
        separators in prop::collection::vec(any::<u8>(), 4),
    ) {
        let (_dir, root) = sandbox();
        let paths = |rules: &[Relative]| rules.iter().map(|rule| under(&root, rule)).collect::<Vec<_>>();
        let mut policy = base_policy(under(&root, &layout.workspace));
        policy.workspace_only = layout.workspace_only;
        policy.allowed_roots = paths(&layout.allowed);
        policy.allowed_roots_read_only = paths(&layout.read_only);
        policy.allowed_roots_write_only = paths(&layout.write_only);
        policy.forbidden_paths = layout
            .forbidden
            .iter()
            .map(|rule| under(&root, rule).to_string_lossy().into_owned())
            .collect();

        let target = &layout.target;
        let workspace = std::iter::once(&layout.workspace);
        let deny = deepest(&layout.forbidden, target);
        let lexical = deepest(
            workspace.clone().chain(&layout.allowed).chain(&layout.read_only).chain(&layout.write_only),
            target,
        );
        let write = deepest(workspace.clone().chain(&layout.allowed).chain(&layout.write_only), target);
        let read = deepest(workspace.chain(&layout.allowed).chain(&layout.read_only), target);
        let write_only_hit = deepest(&layout.write_only, target).is_some();

        let spelled = respelled(&root, target, &separators);
        let resolved = under(&root, target);
        prop_assert_eq!(
            policy.is_path_allowed(&spelled),
            model(lexical, deny, layout.workspace_only, false),
            "lexical {}", spelled
        );
        prop_assert_eq!(
            policy.is_resolved_path_allowed(&resolved),
            model(write, deny, layout.workspace_only, false),
            "write {}", resolved.display()
        );
        prop_assert_eq!(
            policy.is_resolved_path_readable(&resolved),
            model(read, deny, layout.workspace_only, write_only_hit),
            "read {}", resolved.display()
        );
    }

    #[test]
    fn parent_dir_component_is_refused_wherever_it_appears(
        before in relative(0, 3),
        after in relative(0, 3),
        absolute in any::<bool>(),
        workspace_only in any::<bool>(),
    ) {
        let (_dir, root) = sandbox();
        let mut policy = base_policy(root.join("a"));
        policy.workspace_only = workspace_only;
        policy.allowed_roots = vec![root.clone()];
        let mut components = before.clone();
        components.push("..");
        components.extend(&after);
        let relative = components.join("/");
        let path = if absolute {
            format!("{}/{relative}", root.display())
        } else {
            relative
        };
        let without_parent: Vec<&str> = before.iter().chain(&after).copied().collect();

        prop_assert!(!policy.is_path_allowed(&path), "{}", path);
        if !without_parent.is_empty() {
            prop_assert!(policy.is_path_allowed(&without_parent.join("/")), "{:?}", without_parent);
        }
    }
}

// ── The null device ─────────────────────────────────────────────────────

#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn null_device_is_allowed_under_any_rule_and_names_beside_it_are_not(
        suffix in prop::sample::select(vec!["x", "/x", ".log", "/../null", "s", "/a/b"]),
        workspace_only in any::<bool>(),
    ) {
        let (_dir, root) = sandbox();
        let mut policy = base_policy(root.join("a"));
        policy.workspace_only = workspace_only;
        policy.forbidden_paths = vec!["/dev".into()];

        prop_assert!(policy.is_path_allowed("/dev/null"));
        prop_assert!(policy.is_resolved_path_allowed(Path::new("/dev/null")));
        prop_assert!(policy.is_resolved_path_readable(Path::new("/dev/null")));
        prop_assert_eq!(policy.resolve_policy_target(Path::new("/dev/null")), Some(PathBuf::from("/dev/null")));
        let look_alike = format!("/dev/null{suffix}");
        prop_assert!(!policy.is_path_allowed(&look_alike), "{}", look_alike);
    }
}

// ── Symlinks inside the workspace ───────────────────────────────────────

/// How the workspace entry `link` reaches the directory outside it.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
enum Link {
    /// An absolute symlink to the outside directory.
    Absolute,
    /// A relative symlink to the outside directory.
    Relative,
    /// A chain of symlinks ending at the outside directory.
    Chain(u8),
    /// A symlink to a directory outside that does not exist yet.
    Dangling,
    /// A symlink cycle, which cannot be resolved at all.
    Cycle,
}

#[cfg(unix)]
fn link() -> impl Strategy<Value = Link> {
    prop_oneof![
        Just(Link::Absolute),
        Just(Link::Relative),
        (1u8..4).prop_map(Link::Chain),
        Just(Link::Dangling),
        Just(Link::Cycle),
    ]
}

/// Spellings of a path argument the static scan can see.
#[cfg(unix)]
fn path_argument(path: &str, form: u8) -> String {
    match form % 6 {
        0 => format!("cat {path}"),
        1 => format!("touch {path}"),
        2 => format!("echo x > {path}"),
        3 => format!("echo x >{path}"),
        4 => format!("cat --file={path}"),
        _ => format!("cat \"{path}\""),
    }
}

#[cfg(unix)]
fn make_link(workspace: &Path, outside: &Path, link: Link) -> std::io::Result<()> {
    use std::os::unix::fs::symlink;

    match link {
        Link::Absolute => symlink(outside, workspace.join("link")),
        Link::Relative => symlink("../outside", workspace.join("link")),
        Link::Chain(hops) => {
            let mut target = outside.to_path_buf();
            for hop in 0..hops {
                let name = workspace.join(format!("hop{hop}"));
                symlink(&target, &name)?;
                target = name;
            }
            symlink(&target, workspace.join("link"))
        }
        Link::Dangling => symlink(outside.join("not-yet"), workspace.join("link")),
        Link::Cycle => {
            symlink(workspace.join("loop"), workspace.join("link"))?;
            symlink(workspace.join("link"), workspace.join("loop"))
        }
    }
}

#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn symlinked_argument_is_judged_by_where_it_leads(
        link in link(),
        rest in prop::collection::vec("[a-z]{1,5}(\\.txt)?", 1..3),
        form in any::<u8>(),
        existing_leaf in any::<bool>(),
    ) {
        let (_dir, root) = sandbox();
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(workspace.join("real"))?;
        std::fs::create_dir_all(&outside)?;
        make_link(&workspace, &outside, link)?;
        if existing_leaf {
            std::fs::create_dir_all(under(&outside, &rest.iter().map(String::as_str).collect::<Vec<_>>()))?;
        }
        let policy = base_policy(workspace.clone());
        let rest = rest.join("/");

        let through_link = path_argument(&format!("link/{rest}"), form);
        let inside = path_argument(&format!("real/{rest}"), form);
        prop_assert!(
            policy.forbidden_workspace_path_argument_for_shell(&through_link, ShellDialect::Posix).is_some(),
            "{:?} via {:?}", through_link, link
        );
        prop_assert!(!policy.is_resolved_path_allowed(&workspace.join("link").join(&rest)), "{:?}", link);
        prop_assert_eq!(
            policy.forbidden_workspace_path_argument_for_shell(&inside, ShellDialect::Posix),
            None,
            "{:?}", inside
        );
        prop_assert!(policy.is_resolved_path_allowed(&workspace.join("real").join(&rest)));
    }
}

// ── Runtime config and state files ──────────────────────────────────────

const PROTECTED: [&str; 6] = [
    "config.toml",
    "config.toml.bak",
    "estop-state.json",
    "otp-secret",
    "webauthn_credentials.json",
    ".config.toml.tmp-",
];

proptest! {
    #![proptest_config(config())]

    #[test]
    fn runtime_state_file_is_protected_in_every_runtime_dir_and_nowhere_else(
        name in prop::sample::select(PROTECTED.to_vec()),
        temp_suffix in "[a-z0-9]{1,6}",
        agent in "[a-z]{1,8}",
        nested in any::<bool>(),
        other in "[a-z_]{1,10}\\.(md|json|toml)",
    ) {
        let (_dir, root) = sandbox();
        let install = root.join("install");
        let workspace = if nested {
            install.join("agents").join(&agent).join("workspace")
        } else {
            install.join("workspace")
        };
        let data_dir = root.join("data");
        let mut policy = base_policy(workspace.clone());
        policy.config_path = Some(install.join("config.toml"));
        policy.data_dir = Some(data_dir.clone());
        let name = if name.ends_with('-') { format!("{name}{temp_suffix}") } else { name.to_string() };
        prop_assume!(!PROTECTED.contains(&other.as_str()));

        let runtime_dirs = [install.clone(), workspace.parent().map(Path::to_path_buf).unwrap_or_default(), data_dir];
        for dir in &runtime_dirs {
            prop_assert!(policy.is_runtime_config_path(&dir.join(&name)), "{}", dir.join(&name).display());
            prop_assert!(!policy.is_runtime_config_path(&dir.join(&other)), "{}", dir.join(&other).display());
        }
        prop_assert!(!policy.is_runtime_config_path(&workspace.join(&name)));
        prop_assert!(!policy.is_runtime_config_path(&workspace.join(&agent).join(&name)));
    }
}

// ── Resolving tool paths ────────────────────────────────────────────────

// The rootless spelling is built the Unix way; Windows spells it with a
// drive and backslashes.
#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn workspace_spelled_relative_path_resolves_to_the_same_file(
        workspace in prop::collection::vec("[a-z]{1,6}", 1..4),
        suffix in prop::collection::vec("[a-z]{1,6}(\\.txt)?", 0..3),
        dot_prefix in any::<bool>(),
        doubled in any::<bool>(),
    ) {
        let (_dir, root) = sandbox();
        let workspace = workspace.iter().fold(root.clone(), |path, part| path.join(part));
        let policy = base_policy(workspace.clone());
        let rootless = workspace.to_string_lossy().trim_start_matches('/').to_string();
        let separator = if doubled { "//" } else { "/" };
        let mut spelled = if dot_prefix { format!("./{rootless}") } else { rootless };
        for part in &suffix {
            spelled.push_str(separator);
            spelled.push_str(part);
        }
        let expected = suffix.iter().fold(workspace.clone(), |path, part| path.join(part));

        prop_assert_eq!(policy.resolve_tool_path(&spelled), expected.clone(), "{}", spelled);
        if !suffix.is_empty() {
            prop_assert_eq!(policy.resolve_tool_path(&suffix.join("/")), expected);
        }
    }
}

// ── Roots configured in a risk profile ──────────────────────────────────

/// An `allowed_roots` entry as an operator writes it, with the root the
/// policy should end up with. `None` for entries that grant nothing.
#[cfg(unix)]
fn profile_root(
    root: PathBuf,
    home: Option<PathBuf>,
    workspace: PathBuf,
) -> impl Strategy<Value = (String, Option<PathBuf>)> {
    let relative = "[a-z]{1,6}(/[a-z]{1,6}){0,2}";
    let anchor = workspace.clone();
    prop_oneof![
        relative.prop_map(move |path| (path.clone(), Some(anchor.join(path)))),
        // Without a home directory `~/` stays a relative path.
        relative.prop_map(move |path| {
            let entry = format!("~/{path}");
            let expected = match &home {
                Some(home) => home.join(&path),
                None => workspace.join(&entry),
            };
            (entry, Some(expected))
        }),
        relative.prop_map(move |path| {
            let absolute = root.join(path);
            (absolute.to_string_lossy().into_owned(), Some(absolute))
        }),
        prop::sample::select(vec!["*", "", " ", "<unset>"])
            .prop_map(|entry| (entry.to_string(), None)),
    ]
}

#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn profile_roots_are_anchored_and_full_autonomy_lifts_confinement(
        (entries, level, workspace_only, root) in (
            prop::sample::select(vec![AutonomyLevel::ReadOnly, AutonomyLevel::Supervised, AutonomyLevel::Full]),
            any::<bool>(),
        )
            .prop_flat_map(|(level, workspace_only)| {
                let root = std::env::temp_dir().join("profile-roots");
                let home = std::env::var_os("HOME").map(PathBuf::from);
                let entries = prop::collection::vec(profile_root(root.clone(), home, root.join("workspace")), 0..5);
                (entries, Just(level), Just(workspace_only), Just(root))
            }),
    ) {
        let profile = zeroclaw_config::schema::RiskProfileConfig {
            level,
            workspace_only,
            allowed_roots: entries.iter().map(|(entry, _)| entry.clone()).collect(),
            ..zeroclaw_config::schema::RiskProfileConfig::default()
        };
        let policy = SecurityPolicy::from_risk_profile(&profile, &root.join("workspace"));
        let expected: Vec<PathBuf> = entries.iter().filter_map(|(_, root)| root.clone()).collect();

        prop_assert_eq!(&policy.allowed_roots, &expected, "{:?}", entries);
        prop_assert_eq!(policy.workspace_only, workspace_only && level != AutonomyLevel::Full);
    }
}

// ── Roots that authorize a path ─────────────────────────────────────────

#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn approved_roots_are_every_bounded_root_that_contains_the_path(
        layout in layout(),
    ) {
        let (_dir, root) = sandbox();
        let paths = |rules: &[Relative]| rules.iter().map(|rule| under(&root, rule)).collect::<Vec<_>>();
        let mut policy = base_policy(under(&root, &layout.workspace));
        policy.workspace_only = layout.workspace_only;
        policy.allowed_roots = paths(&layout.allowed);
        policy.allowed_roots_read_only = paths(&layout.read_only);
        let target = under(&root, &layout.target);

        let containing = |rules: &[&Relative]| {
            let mut roots: Vec<PathBuf> = Vec::new();
            for rule in rules {
                let path = under(&root, rule);
                if target.starts_with(&path) && !roots.contains(&path) {
                    roots.push(path);
                }
            }
            roots
        };
        let write_rules: Vec<&Relative> = std::iter::once(&layout.workspace).chain(&layout.allowed).collect();
        let read_rules: Vec<&Relative> = write_rules.iter().copied().chain(&layout.read_only).collect();
        let (read, write) = (containing(&read_rules), containing(&write_rules));

        prop_assert_eq!(policy.approved_read_root(&target), read.first().cloned());
        if layout.workspace_only {
            prop_assert_eq!(policy.approved_read_roots(&target), read);
            prop_assert_eq!(policy.approved_write_roots(&target), write);
        } else {
            prop_assert!(policy.approved_read_roots(&target).is_empty());
            prop_assert!(policy.approved_write_roots(&target).is_empty());
        }
    }
}

// ── Home directory forms ────────────────────────────────────────────────

proptest! {
    #![proptest_config(config())]

    #[test]
    fn tilde_word_is_a_path_only_when_it_names_one(
        word in "[a-z0-9]{1,6}",
        rest in "[a-z]{1,6}",
        command in prop::sample::select(vec!["echo", "cat", "grep x"]),
    ) {
        let (_dir, root) = sandbox();
        let policy = base_policy(root.join("workspace"));
        let plain = format!("{command} ~{word}");
        let user_path = format!("{command} ~{word}/{rest}");

        prop_assert_eq!(policy.forbidden_path_argument_for_shell(&plain, ShellDialect::Posix), None, "{}", plain);
        prop_assert!(
            policy.forbidden_path_argument_for_shell(&user_path, ShellDialect::Posix).is_some(),
            "{}", user_path
        );
        let tilde_user = format!("~{word}/{rest}");
        prop_assert!(!policy.is_path_allowed(&tilde_user), "{}", tilde_user);
    }
}

// ── Other spellings of a forbidden directory ────────────────────────────

#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn forbidden_entry_denies_every_spelling_that_reaches_it(
        name in "[a-z]{3,8}",
        upper in prop::collection::vec(any::<bool>(), 8),
        leaf in prop::collection::vec("[a-z]{1,6}", 1..3),
        through_alias in any::<bool>(),
        readable in any::<bool>(),
    ) {
        let (_dir, root) = sandbox();
        std::fs::create_dir_all(root.join(&name))?;
        std::os::unix::fs::symlink(root.join(&name), root.join("alias"))?;
        let respelled: String = name
            .chars()
            .zip(upper.iter().chain(std::iter::repeat(&false)))
            .map(|(c, upper)| if *upper { c.to_ascii_uppercase() } else { c })
            .collect();
        // Another letter case reaches the directory only on a filesystem that
        // ignores case; a symlinked parent reaches it everywhere.
        let spelled = if through_alias || !root.join(&respelled).exists() {
            "alias".to_string()
        } else {
            respelled
        };
        let mut policy = base_policy(root.join("workspace"));
        policy.workspace_only = false;
        policy.forbidden_paths = vec![root.join(&name).to_string_lossy().into_owned()];
        let target = under(&root.join(&spelled), &leaf.iter().map(String::as_str).collect::<Vec<_>>());
        let command = format!("cat {}", target.display());

        if readable {
            prop_assert!(!policy.is_resolved_path_readable(&target), "{}", target.display());
        } else {
            prop_assert!(!policy.is_resolved_path_allowed(&target), "{}", target.display());
        }
        prop_assert!(
            policy.forbidden_workspace_path_argument_for_shell(&command, ShellDialect::Posix).is_some(),
            "{}", command
        );
    }
}

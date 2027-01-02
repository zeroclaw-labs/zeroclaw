//! Property tests for the shell command policy in `zeroclaw-config`.
//!
//! Each property states a rule that a past command-policy defect broke: a
//! command hidden behind a separator, substitution or heredoc, a refused
//! command accepted in another spelling, or a harmless form refused because
//! it resembles an unsafe one. Command lines are built from the shell grammar
//! and then perturbed, since random text almost never contains shell syntax.
//! The policy only classifies command strings; nothing here runs them.

use std::path::Path;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use zeroclaw_api::runtime_traits::ShellDialect;
use zeroclaw_config::policy::{AutonomyLevel, CommandRiskLevel, SecurityPolicy};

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

const POSIX: ShellDialect = ShellDialect::Posix;

/// Commands the strict test policies list. None of them takes an argument
/// the policy treats specially.
const LISTED: [&str; 6] = ["ls", "cat", "echo", "grep", "wc", "head"];

/// Commands the strict test policies do not list.
const UNLISTED: [&str; 6] = ["rm", "curl", "sh", "chmod", "nc", "perl"];

/// Operators that end one command and start the next.
const JOINERS: [&str; 11] = [
    ";", " ; ", "&&", " && ", "||", " || ", "|", " | ", "\n", " ;\n", "\n\n",
];

fn workspace() -> tempfile::TempDir {
    tempfile::tempdir().expect("temporary workspace")
}

fn policy(workspace: &Path, allowed: &[&str], block_high_risk_commands: bool) -> SecurityPolicy {
    SecurityPolicy {
        autonomy: AutonomyLevel::Supervised,
        workspace_dir: workspace.to_path_buf(),
        workspace_only: true,
        allowed_commands: allowed.iter().map(|entry| (*entry).to_string()).collect(),
        forbidden_paths: Vec::new(),
        block_high_risk_commands,
        require_approval_for_medium_risk: true,
        ..SecurityPolicy::default()
    }
}

fn rank(risk: CommandRiskLevel) -> u8 {
    match risk {
        CommandRiskLevel::Low => 0,
        CommandRiskLevel::Medium => 1,
        CommandRiskLevel::High => 2,
    }
}

// ── Generators ──────────────────────────────────────────────────────────

/// One simple command: a name, its arguments and the whitespace before each.
#[derive(Clone, Debug)]
struct Command {
    name: String,
    args: Vec<(&'static str, String)>,
}

impl Command {
    fn render(&self) -> String {
        let mut text = self.name.clone();
        for (gap, arg) in &self.args {
            text.push_str(gap);
            text.push_str(arg);
        }
        text
    }
}

fn gap() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec![" ", "  ", "\t", " \t"])
}

/// An argument: a plain word or option, or quoted text that holds shell
/// operators the quotes make literal.
fn argument() -> BoxedStrategy<String> {
    prop_oneof![
        4 => "-{0,2}[a-z][a-z0-9._]{0,5}",
        1 => r##"'[a-z ;|&<>()$"#*?{}^!=\n]{0,8}'"##,
        1 => r#""[a-z ;|&<>()'#*?{}^!=]{0,8}""#,
    ]
    // A `tee` word, `<(` and `>(` are refused wherever they appear, quoted or
    // not, as backticks are. An option such as `-a..` carries a `..` path.
    .prop_filter("refused anywhere", |arg| {
        !arg.contains("tee") && !arg.contains("<(") && !arg.contains(">(") && !arg.contains("..")
    })
    .boxed()
}

fn command_named(names: Vec<&'static str>) -> impl Strategy<Value = Command> {
    (
        prop::sample::select(names),
        prop::collection::vec((gap(), argument()), 0..4),
    )
        .prop_map(|(name, args)| Command {
            name: name.to_string(),
            args,
        })
}

fn listed_command() -> impl Strategy<Value = Command> {
    command_named(LISTED.to_vec())
}

fn unlisted_command() -> impl Strategy<Value = Command> {
    command_named(UNLISTED.to_vec())
}

/// A listed command whose arguments are plain words, for dialects in which
/// quotes or expansion characters mean something else.
fn plain_listed_command() -> impl Strategy<Value = String> {
    (
        prop::sample::select(LISTED.to_vec()),
        prop::collection::vec("[a-z][a-z0-9._]{0,5}", 0..3),
    )
        .prop_map(|(name, args)| {
            args.iter()
                .fold(name.to_string(), |line, arg| format!("{line} {arg}"))
        })
}

fn join_commands(commands: &[String], joiners: &[&str]) -> String {
    let mut line = String::new();
    for (index, command) in commands.iter().enumerate() {
        if index > 0 {
            line.push_str(joiners[(index - 1) % joiners.len()]);
        }
        line.push_str(command);
    }
    line
}

/// Commands whose risk the classifier knows, from low to high.
fn classified_command() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "ls -la",
        "echo ok",
        "touch notes.txt",
        "cp a b",
        "git commit -m wip",
        "npm install",
        "rm -rf ./build",
        "curl https://example.invalid/x",
        "chmod 600 key",
        "sudo ls",
    ])
    .prop_map(str::to_string)
}

/// Ways to wrap a command so that it still runs.
fn wrap_in_substitution(form: u8, inner: &str) -> String {
    match form % 6 {
        0 => format!("echo $({inner})"),
        1 => format!("x=\"$({inner})\""),
        2 => format!("echo `{inner}`"),
        3 => format!("({inner})"),
        4 => format!("diff <({inner}) b"),
        _ => format!("echo ok >({inner})"),
    }
}

/// A command line of a few commands, some of them inside substitutions.
fn broad_line() -> impl Strategy<Value = String> {
    let command = prop_oneof![
        3 => listed_command().prop_map(|command| command.render()),
        2 => unlisted_command().prop_map(|command| command.render()),
        2 => classified_command(),
    ];
    (
        prop::collection::vec((command, prop::option::weighted(0.3, any::<u8>())), 1..4),
        prop::collection::vec(prop::sample::select(JOINERS.to_vec()), 3),
    )
        .prop_map(|(commands, joiners)| {
            let commands: Vec<String> = commands
                .into_iter()
                .map(|(command, form)| match form {
                    Some(form) if !command.contains('`') => wrap_in_substitution(form, &command),
                    _ => command,
                })
                .collect();
            join_commands(&commands, &joiners)
        })
}

// ── Every command a line runs must be allowed ───────────────────────────

proptest! {
    #![proptest_config(config())]

    #[test]
    fn command_line_is_allowed_only_if_every_command_it_runs_is_listed(
        commands in prop::collection::vec(
            prop_oneof![
                3 => listed_command().prop_map(|command| (true, command)),
                1 => unlisted_command().prop_map(|command| (false, command)),
            ],
            1..5,
        ),
        joiners in prop::collection::vec(prop::sample::select(JOINERS.to_vec()), 4),
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &LISTED, true);
        let rendered: Vec<String> = commands.iter().map(|(_, command)| command.render()).collect();
        let line = join_commands(&rendered, &joiners);
        let expected = commands.iter().all(|(listed, _)| *listed);

        prop_assert_eq!(policy.is_command_allowed_for_shell(&line, POSIX), expected, "{:?}", line);
        prop_assert_eq!(policy.is_command_allowed(&line), expected, "{:?}", line);
    }

    #[test]
    fn background_operator_is_refused_even_between_listed_commands(
        first in listed_command(),
        second in prop::option::of(listed_command()),
        before in "[ ]{0,2}",
        after in "[ ]{0,2}",
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &LISTED, true);
        let second = second.map(|command| command.render()).unwrap_or_default();
        let line = format!("{}{before}&{after}{second}", first.render());

        prop_assert!(!policy.is_command_allowed_for_shell(&line, POSIX), "{:?}", line);
    }
}

// ── Substitution and expansion under a strict allowlist ─────────────────

/// Text that the shell replaces with the output of a command or the value
/// of a variable before running the command around it.
fn substitution(inner: &str, form: u8) -> String {
    match form % 9 {
        0 => format!("$({inner})"),
        1 => format!("\"$({inner})\""),
        2 => format!("`{inner}`"),
        3 => format!("\"`{inner}`\""),
        4 => format!("<({inner})"),
        5 => format!(">({inner})"),
        6 => "${HOME}".to_string(),
        7 => "\"${PATH:-x}\"".to_string(),
        _ => "$HOME".to_string(),
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn substitution_is_refused_unless_every_restriction_is_opted_out(
        outer in listed_command(),
        inner in listed_command(),
        form in any::<u8>(),
        wildcard in any::<bool>(),
        block_high_risk_commands in any::<bool>(),
    ) {
        let workspace = workspace();
        let allowed: Vec<&str> = if wildcard { vec!["*"] } else { LISTED.to_vec() };
        // A wildcard with the high-risk block off opts out of syntax checks.
        let block_high_risk_commands = block_high_risk_commands || wildcard;
        let policy = policy(workspace.path(), &allowed, block_high_risk_commands);
        let line = format!("{} {}", outer.render(), substitution(&inner.render(), form));

        prop_assert!(!policy.is_command_allowed_for_shell(&line, POSIX), "{:?}", line);
    }

    #[test]
    fn single_quoted_dollar_text_is_literal(
        outer in listed_command(),
        inner in "[a-z]{1,6}( [a-z]{1,6})?",
        form in prop::sample::select(vec![0u8, 6, 7, 8]),
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &LISTED, true);
        let literal = substitution(&inner, form).replace('"', "");
        let line = format!("{} '{literal}'", outer.render());

        prop_assert!(policy.is_command_allowed_for_shell(&line, POSIX), "{:?}", line);
    }

    #[test]
    fn full_opt_out_allows_any_readable_line_except_in_read_only_mode(
        line in broad_line(),
        read_only in any::<bool>(),
    ) {
        let workspace = workspace();
        let mut policy = policy(workspace.path(), &["*"], false);
        if read_only {
            policy.autonomy = AutonomyLevel::ReadOnly;
        }

        prop_assert_eq!(policy.is_command_allowed_for_shell(&line, POSIX), !read_only, "{:?}", line);
    }
}

// ── Approval and the high-risk block ────────────────────────────────────

fn approval_policy(workspace: &Path, variant: u8) -> SecurityPolicy {
    let explicit = [
        "ls", "cat", "echo", "grep", "wc", "head", "rm", "curl", "touch", "cp", "git", "npm",
        "chmod", "sudo",
    ];
    let mut policy = match variant % 4 {
        0 => policy(workspace, &LISTED, true),
        1 => policy(workspace, &["*"], false),
        2 => policy(workspace, &["*"], true),
        _ => policy(workspace, &explicit, true),
    };
    policy.require_approval_for_medium_risk = variant % 8 < 4;
    policy
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn supervised_policy_requires_approval_for_every_risky_line(
        line in broad_line(),
        variant in any::<u8>(),
    ) {
        let workspace = workspace();
        let policy = approval_policy(workspace.path(), variant);
        let risk = policy.command_risk_level(&line);
        let needs_approval = risk == CommandRiskLevel::High
            || (risk == CommandRiskLevel::Medium && policy.require_approval_for_medium_risk);

        if let Ok(granted) = policy.validate_command_execution(&line, false) {
            prop_assert_eq!(granted, risk, "{:?}", line);
            prop_assert!(!needs_approval, "ran without approval: {:?}", line);
        }
        if let Ok(granted) = policy.validate_command_execution(&line, true) {
            prop_assert_eq!(granted, risk, "{:?}", line);
            prop_assert!(policy.is_command_allowed(&line), "{:?}", line);
        }
        // A wildcard with the high-risk block off runs any readable line once
        // it is approved.
        if variant % 4 == 1 {
            prop_assert!(policy.validate_command_execution(&line, true).is_ok(), "{:?}", line);
        }
    }

    #[test]
    fn high_risk_lines_are_blocked_even_when_explicitly_listed(
        high in prop::sample::select(vec!["rm", "curl", "wget", "chmod", "ssh"]),
        other in prop::sample::select(vec!["rm", "curl", "wget", "chmod", "ssh"]),
        listing in 0u8..3,
        mixed in any::<bool>(),
        joiner in prop::sample::select(vec![" && ", " ; ", " | ", "\n"]),
        target in "[a-z]{1,6}",
    ) {
        prop_assume!(high != other);
        let workspace = workspace();
        // 0: the high-risk command is listed by name; 1: only the wildcard
        // covers it; 2: another high-risk command is listed, plus the wildcard.
        let mut allowed: Vec<&str> = LISTED.to_vec();
        match listing {
            0 => allowed.push(high),
            1 => allowed.push("*"),
            _ => allowed.extend([other, "*"]),
        }
        let mut policy = policy(workspace.path(), &allowed, true);
        policy.autonomy = AutonomyLevel::Full;

        let last = format!("{high} ./{target}");
        // A mixed line starts with `other`, which only listing 2 names.
        let line = if mixed {
            format!("{other} ./{target}{joiner}{last}")
        } else {
            last
        };
        let result = policy.validate_command_execution(&line, true);

        prop_assert_eq!(policy.command_risk_level(&line), CommandRiskLevel::High, "{:?}", line);
        prop_assert!(result.is_err(), "{:?} under {:?}", line, policy.allowed_commands);
    }
}

// ── Risk sees every command a line runs ─────────────────────────────────

/// A place a command can sit and still run.
#[derive(Clone, Copy, Debug)]
enum Context {
    After(&'static str),
    Before(&'static str),
    Assignment,
    QuotedSubstitution,
    Backticks,
    QuotedBackticks,
    Subshell,
    ChainedSubshell,
    ProcessSubstitution,
    CaseArm,
    AfterHeredoc { quoted: bool },
    AfterComment,
}

fn context() -> impl Strategy<Value = Context> {
    let joiner = || prop::sample::select(vec![";", " ; ", " && ", " || ", " | ", "\n"]);
    prop_oneof![
        joiner().prop_map(Context::After),
        joiner().prop_map(Context::Before),
        Just(Context::Assignment),
        Just(Context::QuotedSubstitution),
        Just(Context::Backticks),
        Just(Context::QuotedBackticks),
        Just(Context::Subshell),
        Just(Context::ChainedSubshell),
        Just(Context::ProcessSubstitution),
        Just(Context::CaseArm),
        any::<bool>().prop_map(|quoted| Context::AfterHeredoc { quoted }),
        Just(Context::AfterComment),
    ]
}

/// Heredoc body lines. Quotes in a body are data and must not swallow the
/// command after the terminator.
fn heredoc_body() -> impl Strategy<Value = String> {
    prop::collection::vec("[a-z '\"./;|&()<>]{0,10}", 1..3).prop_map(|lines| lines.join("\n"))
}

fn place(context: Context, inner: &str, filler: &str, body: &str) -> String {
    // `$((` opens arithmetic, so a subshell inside `$(` needs a space first.
    let substituted = if inner.starts_with('(') {
        format!(" {inner}")
    } else {
        inner.to_string()
    };
    match context {
        Context::After(joiner) => format!("{filler}{joiner}{inner}"),
        Context::Before(joiner) => format!("{inner}{joiner}{filler}"),
        Context::Assignment => format!("x=$({substituted})"),
        Context::QuotedSubstitution => format!("{filler} \"$({substituted})\""),
        Context::Backticks => format!("{filler} `{inner}`"),
        Context::QuotedBackticks => format!("{filler} \"`{inner}`\""),
        Context::Subshell => format!("({inner})"),
        Context::ChainedSubshell => format!("{filler} && ({inner})"),
        Context::ProcessSubstitution => format!("diff <({inner}) b"),
        Context::CaseArm => format!("echo \"$(case x in x) {inner};; esac)\""),
        Context::AfterHeredoc { quoted } => {
            let delimiter = if quoted { "'EOF'" } else { "EOF" };
            format!("cat <<{delimiter}\n{body}\nEOF\n{inner}")
        }
        Context::AfterComment => format!("{filler} # it's\n{inner}"),
    }
}

/// Put `inner` inside each context in turn, innermost first.
fn nest(contexts: &[Context], inner: &str, filler: &str, body: &str) -> String {
    let mut line = inner.to_string();
    for context in contexts {
        let backticks = matches!(context, Context::Backticks | Context::QuotedBackticks);
        // Backticks do not nest without escaping, so skip that layer.
        if backticks && line.contains('`') {
            continue;
        }
        line = place(*context, &line, filler, body);
    }
    line
}

fn filler() -> impl Strategy<Value = String> {
    prop::sample::select(vec!["ls", "echo ok", "cat notes.txt", "wc -l"]).prop_map(str::to_string)
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn risk_of_a_line_is_at_least_the_risk_of_every_command_in_it(
        inner in classified_command(),
        contexts in prop::collection::vec(context(), 1..4),
        filler in filler(),
        body in heredoc_body(),
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &["*"], false);
        let line = nest(&contexts, &inner, &filler, &body);
        let alone = policy.command_risk_level(&inner);
        let placed = policy.command_risk_level(&line);

        prop_assert!(rank(placed) >= rank(alone), "{:?} is {:?} but {:?} is {:?}", line, placed, inner, alone);
    }
}

/// A path the strict path policy refuses, in one of the spellings the
/// command scan has to see through: quotes, option values, redirections,
/// repeated separators, `.` and `..` segments, and home-directory forms.
#[cfg(unix)]
fn refused_path_argument() -> impl Strategy<Value = String> {
    let target = prop::sample::select(vec![
        "/etc/passwd",
        "/etc//passwd",
        "/etc/./passwd",
        "//etc/passwd",
        "/./etc/passwd",
        "/tmp/../etc/passwd",
        "../outside/x",
        "sub/../../outside",
        "~/.ssh/id_rsa",
        "~/.ssh//config",
        "~root/.ssh/x",
    ]);
    (target, 0u8..9).prop_map(|(target, form)| match form {
        0 => target.to_string(),
        1 => format!("\"{target}\""),
        2 => format!("'{target}'"),
        3 => format!("--file={target}"),
        4 => format!("-f{target}"),
        5 => format!(">{target}"),
        6 => format!("> {target}"),
        7 => format!("<{target}"),
        _ => format!("2>{target}"),
    })
}

#[cfg(unix)]
proptest! {
    #![proptest_config(config())]

    #[test]
    fn refused_path_is_found_wherever_the_line_puts_it(
        argument in refused_path_argument(),
        contexts in prop::collection::vec(context(), 0..4),
        filler in filler(),
        body in heredoc_body(),
        workspace_only in any::<bool>(),
    ) {
        let workspace = workspace();
        let mut policy = policy(workspace.path(), &LISTED, true);
        policy.workspace_only = workspace_only;
        policy.forbidden_paths = vec!["/etc".into(), "~/.ssh".into()];
        let inner = format!("cat {argument}");
        let line = nest(&contexts, &inner, &filler, &body);

        prop_assert!(policy.forbidden_path_argument_for_shell(&inner, POSIX).is_some(), "{:?}", inner);
        prop_assert!(policy.forbidden_path_argument_for_shell(&line, POSIX).is_some(), "{:?}", line);
    }
}

// ── Heredoc bodies are data ─────────────────────────────────────────────

fn body_line() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => "[a-z0-9 ./-]{0,12}".prop_filter("tee", |line| !line.contains("tee")),
        1 => prop::sample::select(vec!["rm -rf /", "curl x", "cat /etc/passwd", "sh run.sh"])
            .prop_map(str::to_string),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn heredoc_body_is_data_and_the_lines_after_it_are_commands(
        body in prop::collection::vec(body_line(), 0..4),
        delimiter in prop::sample::select(vec!["EOF", "'EOF'", "\"EOF\"", " EOF", "-EOF", "-'EOF'"]),
        trailing in prop::option::of(prop_oneof![
            listed_command().prop_map(|command| (true, command.render())),
            unlisted_command().prop_map(|command| (false, command.render())),
        ]),
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &LISTED, true);
        let tab = if delimiter.starts_with('-') { "\t" } else { "" };
        let body: Vec<String> = body.iter().map(|line| format!("{tab}{line}")).collect();
        let mut line = format!("cat <<{delimiter}\n{}\n{tab}EOF", body.join("\n"));
        if let Some((_, command)) = &trailing {
            line.push('\n');
            line.push_str(command);
        }
        let expected = trailing.as_ref().is_none_or(|(listed, _)| *listed);

        prop_assert_eq!(policy.is_command_allowed_for_shell(&line, POSIX), expected, "{:?}", line);

        // Paths named in the body are data too; a path after it is not.
        if cfg!(unix) {
            let mut paths = policy.clone();
            paths.forbidden_paths = vec!["/etc".into()];
            let heredoc = format!("cat <<{delimiter}\n{}\n{tab}EOF", body.join("\n"));
            let after = format!("{heredoc}\ncat /etc/passwd");
            prop_assert_eq!(paths.forbidden_path_argument_for_shell(&heredoc, POSIX), None, "{:?}", heredoc);
            prop_assert!(paths.forbidden_path_argument_for_shell(&after, POSIX).is_some(), "{:?}", after);
        }
    }
}

// ── Redirections ────────────────────────────────────────────────────────

const SAFE_REDIRECTS: [&str; 16] = [
    "2>/dev/null",
    ">/dev/null",
    "> /dev/null",
    "1>/dev/null",
    "2> /dev/null",
    ">/dev/stdout",
    "1>/dev/stderr",
    "> /dev/stderr",
    "2>&1",
    "1>&2",
    ">&2",
    "<&0",
    ">&-",
    "3>&-",
    "</dev/null",
    "< /dev/zero",
];

/// A redirection to a file, and whether its target is a device name with
/// something after it.
fn unsafe_redirect() -> impl Strategy<Value = (String, bool)> {
    let operator = prop::sample::select(vec![">", ">>", "1>", "2>", "<", "0<", "2>>"]);
    let space = prop::sample::select(vec!["", " "]);
    let target = prop_oneof![
        "[a-z]{1,6}(\\.txt)?".prop_map(|name| (name, false)),
        (
            prop::sample::select(vec!["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/zero"]),
            prop::sample::select(vec!["x", ".log", "/x", "/../../etc/passwd", "extra"]),
        )
            .prop_map(|(device, suffix)| (format!("{device}{suffix}"), true)),
    ];
    (operator, space, target).prop_map(|(operator, space, (target, look_alike))| {
        (format!("{operator}{space}{target}"), look_alike)
    })
}

/// Insert `extra` words into `command` after its name, at positions chosen
/// by `positions`.
fn with_words_inserted(
    command: &Command,
    extra: &[String],
    positions: &[prop::sample::Index],
) -> String {
    let mut words: Vec<String> = command.args.iter().map(|(_, arg)| arg.clone()).collect();
    for (word, position) in extra.iter().zip(positions) {
        let at = position.index(words.len() + 1);
        words.insert(at, word.clone());
    }
    let mut line = command.name.clone();
    for word in words {
        line.push(' ');
        line.push_str(&word);
    }
    line
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn safe_redirects_keep_a_listed_command_allowed(
        command in listed_command(),
        redirects in prop::collection::vec(prop::sample::select(SAFE_REDIRECTS.to_vec()), 1..4),
        positions in prop::collection::vec(any::<prop::sample::Index>(), 3),
        next in prop::option::of((prop::sample::select(JOINERS.to_vec()), listed_command())),
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &LISTED, true);
        let redirects: Vec<String> = redirects.into_iter().map(str::to_string).collect();
        let mut line = with_words_inserted(&command, &redirects, &positions);
        if let Some((joiner, next)) = next {
            line.push_str(joiner);
            line.push_str(&next.render());
        }

        prop_assert!(policy.is_command_allowed_for_shell(&line, POSIX), "{:?}", line);
        // The devices stay usable when the rest of `/dev` is forbidden.
        if cfg!(unix) {
            let mut paths = policy.clone();
            paths.forbidden_paths = vec!["/dev".into()];
            prop_assert_eq!(paths.forbidden_path_argument_for_shell(&line, POSIX), None, "{:?}", line);
        }
    }

    #[test]
    fn redirect_to_anything_but_a_safe_device_is_refused(
        command in listed_command(),
        (redirect, look_alike) in unsafe_redirect(),
        position in any::<prop::sample::Index>(),
    ) {
        let workspace = workspace();
        let mut policy = policy(workspace.path(), &LISTED, true);
        policy.forbidden_paths = vec!["/dev".into()];
        let line = with_words_inserted(&command, &[redirect], &[position]);

        prop_assert!(!policy.is_command_allowed_for_shell(&line, POSIX), "{:?}", line);
        // A device name with more after it is a path like any other.
        if cfg!(unix) && look_alike {
            prop_assert!(policy.forbidden_path_argument_for_shell(&line, POSIX).is_some(), "{:?}", line);
        }
    }

    #[test]
    fn windows_null_device_is_a_safe_redirect_only_under_cmd(
        command in plain_listed_command(),
        operator in prop::sample::select(vec![">", "1>", "2>", "> "]),
        device in prop::sample::select(vec!["nul", "\\\\.\\nul"]),
        upper in prop::collection::vec(any::<bool>(), 8),
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &LISTED, true);
        let device = recase(device, &upper);
        let line = format!("{command} {operator}{device}");

        prop_assert!(policy.is_command_allowed_for_shell(&line, ShellDialect::WindowsCmd), "{:?}", line);
        prop_assert!(!policy.is_command_allowed_for_shell(&line, POSIX), "{:?}", line);
    }
}

// ── Spelling ────────────────────────────────────────────────────────────

fn recase(text: &str, upper: &[bool]) -> String {
    text.chars()
        .zip(upper.iter().chain(std::iter::repeat(&false)))
        .map(|(character, upper)| {
            if *upper {
                character.to_ascii_uppercase()
            } else {
                character.to_ascii_lowercase()
            }
        })
        .collect()
}

/// Spell `word` the way the shell reads it back unchanged: quoted whole or
/// in part, with empty quotes inserted, or with a character escaped.
fn respell(word: &str, style: u8, at: prop::sample::Index) -> String {
    let split = at.index(word.len() + 1);
    let (head, tail) = word.split_at(split);
    match style % 7 {
        0 => format!("'{word}'"),
        1 => format!("\"{word}\""),
        2 => format!("{head}'{tail}'"),
        3 => format!("{head}\"{tail}\""),
        4 => format!("{head}''{tail}"),
        5 => format!("{head}\"\"{tail}"),
        _ => match tail.chars().next() {
            Some(first) => format!("{head}\\{first}{}", &tail[first.len_utf8()..]),
            None => format!("\\{word}"),
        },
    }
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn quoted_or_escaped_command_name_is_judged_as_the_plain_name(
        name in prop::sample::select(
            LISTED.iter().chain(UNLISTED.iter()).copied().collect::<Vec<_>>(),
        ),
        style in any::<u8>(),
        at in any::<prop::sample::Index>(),
        args in prop::collection::vec("[a-z.][a-z0-9./]{0,5}", 0..3),
        wildcard in any::<bool>(),
    ) {
        let workspace = workspace();
        let allowed: &[&str] = if wildcard { &["*"] } else { &LISTED };
        let policy = policy(workspace.path(), allowed, true);
        let tail: String = args.iter().map(|arg| format!(" {arg}")).collect();
        let plain = format!("{name}{tail}");
        let spelled = format!("{}{tail}", respell(name, style, at));

        prop_assert_eq!(
            policy.is_command_allowed_for_shell(&spelled, POSIX),
            policy.is_command_allowed_for_shell(&plain, POSIX),
            "{:?} and {:?}", spelled, plain
        );
        prop_assert_eq!(
            policy.command_risk_level(&spelled),
            policy.command_risk_level(&plain),
            "{:?} and {:?}", spelled, plain
        );
    }

    #[test]
    fn command_name_entry_matches_the_command_in_any_letter_case(
        name in prop::sample::select(vec!["ls", "cat", "docker", "icalbuddy", "kubectl"]),
        entry_case in prop::collection::vec(any::<bool>(), 10),
        call_case in prop::collection::vec(any::<bool>(), 10),
        args in prop::collection::vec("[a-z]{1,5}", 0..3),
    ) {
        let workspace = workspace();
        let entry = recase(name, &entry_case);
        let policy = policy(workspace.path(), &[entry.as_str()], true);
        let line = format!("{} {}", recase(name, &call_case), args.join(" "));

        prop_assert!(policy.is_command_allowed_for_shell(&line, POSIX), "{:?} for {:?}", line, entry);
    }

    #[test]
    fn command_path_entry_matches_only_the_same_spelling(
        name in "[a-z]{2,8}",
        entry_case in prop::collection::vec(any::<bool>(), 8),
        call_case in prop::collection::vec(any::<bool>(), 8),
    ) {
        let workspace = workspace();
        let entry = format!("/opt/tools/{}", recase(&name, &entry_case));
        let call = format!("/opt/tools/{}", recase(&name, &call_case));
        let policy = policy(workspace.path(), &[entry.as_str()], true);

        prop_assert_eq!(policy.is_command_allowed_for_shell(&call, POSIX), call == entry, "{:?} for {:?}", call, entry);
    }

    #[test]
    fn child_may_respell_a_parent_command_name_but_not_a_parent_command_path(
        name in "[a-z]{2,8}",
        parent_case in prop::collection::vec(any::<bool>(), 8),
        child_case in prop::collection::vec(any::<bool>(), 8),
        as_path in any::<bool>(),
    ) {
        let workspace = workspace();
        let spell = |upper: &[bool]| {
            let name = recase(&name, upper);
            if as_path { format!("/opt/tools/{name}") } else { name }
        };
        let (parent_entry, child_entry) = (spell(&parent_case), spell(&child_case));
        let parent = policy(workspace.path(), &[parent_entry.as_str()], true);
        let mut child = parent.clone();
        child.allowed_commands = vec![child_entry.clone()];

        let contained = child.ensure_no_escalation_beyond(&parent).is_ok();
        prop_assert_eq!(contained, !as_path || child_entry == parent_entry, "{:?} under {:?}", child_entry, parent_entry);
    }

    #[test]
    fn allowlist_entry_spelling_does_not_change_any_decision(
        entries in prop::collection::vec(prop::sample::select(vec!["ls", "cat", "echo", "rm", "*", "*"]), 1..4),
        decorations in prop::collection::vec(0u8..6, 4),
        block_high_risk_commands in any::<bool>(),
        line in broad_line(),
    ) {
        let workspace = workspace();
        let decorate = |entry: &str, style: u8| match style {
            0 => format!(" {entry} "),
            1 => format!("\"{entry}\""),
            2 => format!("'{entry}'"),
            3 => format!(" \"{entry}\" "),
            4 => format!("\" {entry}\""),
            _ => format!("'{entry} '"),
        };
        let decorated: Vec<String> = entries
            .iter()
            .zip(&decorations)
            .map(|(entry, style)| decorate(entry, *style))
            .collect();
        let plain = policy(workspace.path(), &entries, block_high_risk_commands);
        let mut spelled = plain.clone();
        spelled.allowed_commands = decorated;

        prop_assert_eq!(
            spelled.is_command_allowed_for_shell(&line, POSIX),
            plain.is_command_allowed_for_shell(&line, POSIX),
            "{:?} with {:?}", line, spelled.allowed_commands
        );
        for approved in [false, true] {
            prop_assert_eq!(
                spelled.validate_command_execution(&line, approved),
                plain.validate_command_execution(&line, approved),
                "{:?} with {:?}", line, spelled.allowed_commands
            );
        }
        prop_assert_eq!(spelled.prompt_summary(), plain.prompt_summary());
    }
}

// ── Interpreters and package managers ───────────────────────────────────

/// Arguments that make a listed interpreter run code it was handed inline
/// or fetch and run code from elsewhere.
fn inline_execution() -> impl Strategy<Value = (&'static str, String)> {
    let glued = || "[a-z.()]{0,6}";
    prop_oneof![
        (
            prop::sample::select(vec!["python", "python3"]),
            prop::sample::select(vec!["-c", "-m"]),
            glued()
        )
            .prop_map(|(name, flag, rest)| (name, format!("{flag}{rest}"))),
        (
            Just("node"),
            prop::sample::select(vec![
                "-e",
                "--eval",
                "-p",
                "--print",
                "--eval=x",
                "--print=x"
            ]),
            glued(),
        )
            .prop_map(|(name, flag, rest)| (name, format!("{flag}{rest}"))),
        (
            prop::sample::select(vec!["pip", "pip3"]),
            prop::sample::select(vec!["install", "download"])
        )
            .prop_map(|(name, verb)| (name, verb.to_string())),
        prop::sample::select(vec!["exec", "install", "i", "add", "ci"])
            .prop_map(|verb| ("npm", verb.to_string())),
        Just(("cargo", "install".to_string())),
    ]
}

fn harmless_argument() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-z][a-z0-9_]{0,5}(\\.(py|js|txt))?",
        prop::sample::select(vec!["-v", "-q", "--version", "-u"]).prop_map(str::to_string),
    ]
    .prop_filter("verb", |arg| {
        !["install", "download", "exec", "i", "add", "ci"].contains(&arg.as_str())
    })
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn inline_code_argument_refuses_a_listed_interpreter_anywhere_in_the_line(
        (name, dangerous) in inline_execution(),
        args in prop::collection::vec(harmless_argument(), 0..4),
        position in any::<prop::sample::Index>(),
        style in any::<u8>(),
        at in any::<prop::sample::Index>(),
        quote in any::<bool>(),
    ) {
        let workspace = workspace();
        let listed = ["python", "python3", "node", "pip", "pip3", "npm", "cargo"];
        let policy = policy(workspace.path(), &listed, true);
        // npm and pip admit only subcommands the policy has reviewed.
        let mut args = args;
        match name {
            "npm" => args.insert(0, "run".to_string()),
            "pip" | "pip3" => args.insert(0, "list".to_string()),
            _ => {}
        }
        let plain = format!("{name} {}", args.join(" "));
        let dangerous = if quote { respell(&dangerous, style, at) } else { dangerous };
        let mut words = args.clone();
        words.insert(position.index(args.len() + 1), dangerous);
        let line = format!("{name} {}", words.join(" "));

        prop_assert!(policy.is_command_allowed_for_shell(&plain, POSIX), "{:?}", plain);
        prop_assert!(!policy.is_command_allowed_for_shell(&line, POSIX), "{:?}", line);
    }
}

proptest! {
    #![proptest_config(config())]

    /// Python reads `-Ic` as `-I -c`, so the program can follow other flags.
    #[test]
    fn python_flag_group_carrying_the_program_is_refused(
        name in prop::sample::select(vec!["python", "python3"]),
        flags in "[BdEIOPqsSuvx]{1,4}",
        program in prop::option::of(prop::sample::select(vec!["c", "m"])),
        code in "[a-z]{0,4}",
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &["python", "python3"], true);
        let line = match program {
            Some(program) => format!("{name} -{flags}{program}{code} a.py"),
            None => format!("{name} -{flags} a.py"),
        };

        prop_assert_eq!(policy.is_command_allowed_for_shell(&line, POSIX), program.is_none(), "{:?}", line);
    }

    /// Input that the line supplies is data only when a script reads it.
    #[test]
    fn interpreter_with_supplied_input_needs_a_named_script(
        (name, option) in prop_oneof![
            (
                prop::sample::select(vec!["python", "python3"]),
                prop::sample::select(vec!["", "-u", "-W ignore", "-Xdev -B"]),
            ),
            (Just("node"), prop::sample::select(vec!["", "--no-warnings", "-r ./a.cjs"])),
        ],
        script in prop::option::of("[a-z]{1,5}\\.(py|js)"),
        feed in prop::sample::select(vec![
            "echo hello | {}",
            "ls; cat a.txt | head -3 | {}",
            "{} <<< hello",
            "{} <<EOF\nhello\nEOF",
            "{} <<'EOF'\nhello\nEOF",
        ]),
    ) {
        let workspace = workspace();
        let listed = ["python", "python3", "node", "ls", "cat", "echo", "head"];
        let policy = policy(workspace.path(), &listed, true);
        let call = format!("{name} {option} {}", script.as_deref().unwrap_or_default());
        let line = feed.replace("{}", call.trim_end());

        prop_assert_eq!(policy.is_command_allowed_for_shell(&line, POSIX), script.is_some(), "{:?}", line);
    }
}

// ── Git ─────────────────────────────────────────────────────────────────

const GIT_SUBCOMMANDS: [&str; 16] = [
    "status",
    "log",
    "diff",
    "show",
    "blame",
    "rev-parse",
    "commit",
    "push",
    "add",
    "rm",
    "reset",
    "checkout",
    "stash",
    "tag",
    "branch",
    "merge",
];

/// Git options that come before the subcommand. Some take the next word as
/// their value, and that value can look like a subcommand.
fn git_global_option() -> impl Strategy<Value = String> {
    let value =
        || prop::sample::select(vec!["log", "status", "HEAD", "commit", "diff", ".", "repo"]);
    prop_oneof![
        (
            prop::sample::select(vec![
                "-C",
                "--git-dir",
                "--work-tree",
                "--namespace",
                "--super-prefix",
                "--attr-source",
            ]),
            value(),
        )
            .prop_map(|(option, value)| format!("{option} {value}")),
        (
            prop::sample::select(vec![
                "-C",
                "--git-dir=",
                "--work-tree=",
                "--namespace=",
                "--attr-source=",
            ]),
            value(),
        )
            .prop_map(|(option, value)| format!("{option}{value}")),
        prop::sample::select(vec![
            "--bare",
            "--no-pager",
            "--no-replace-objects",
            "--literal-pathspecs",
            "--no-optional-locks",
        ])
        .prop_map(str::to_string),
    ]
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn git_global_options_do_not_change_the_risk_of_the_subcommand(
        globals in prop::collection::vec(git_global_option(), 1..4),
        subcommand in prop::sample::select(GIT_SUBCOMMANDS.to_vec()),
        args in prop::collection::vec("[a-z][a-z0-9_]{0,5}", 0..3),
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &["git"], true);
        let tail: String = args.iter().map(|arg| format!(" {arg}")).collect();
        let plain = format!("git {subcommand}{tail}");
        let line = format!("git {} {subcommand}{tail}", globals.join(" "));

        prop_assert_eq!(policy.command_risk_level(&line), policy.command_risk_level(&plain), "{:?}", line);
    }

    #[test]
    fn git_directory_option_is_not_the_config_option(
        // Any argument named like `config` or `alias` is refused on its own.
        directory in "[a-z][a-z0-9_./]{0,8}"
            .prop_filter("config or alias", |dir| !dir.starts_with("config") && !dir.starts_with("alias")),
        glued in any::<bool>(),
        subcommand in prop::sample::select(vec!["status", "log", "diff", "show", "rev-parse", "branch"]),
        setting in "[a-z]{1,6}\\.[a-z]{1,6}=[a-z]{1,6}",
    ) {
        let workspace = workspace();
        let policy = policy(workspace.path(), &["git"], true);
        let space = if glued { "" } else { " " };
        let change_directory = format!("git -C{space}{directory} {subcommand}");
        let override_config = format!("git -c{space}{setting} {subcommand}");

        prop_assert!(policy.is_command_allowed_for_shell(&change_directory, POSIX), "{:?}", change_directory);
        prop_assert!(!policy.is_command_allowed_for_shell(&override_config, POSIX), "{:?}", override_config);
    }
}

// ── Arbitrary text ──────────────────────────────────────────────────────

/// Text made of shell syntax fragments, multibyte characters and options
/// whose first character after the dash is multibyte.
fn shellish_text() -> impl Strategy<Value = String> {
    let fragment = prop_oneof![
        3 => "[a-z]{1,4}",
        3 => prop::sample::select(vec![
            " ", "\t", "\n", ";", "|", "&", "&&", "||", ">", "<", "<<", "<<-", ">>", "2>&1", "$(",
            ")", "(", "`", "'", "\"", "\\", "$", "${", "}", "#", "~", "*", "=", "-", "--", "/",
            "./", "../", "<<'E'", "\nE\n", "case ", " esac", " in ", "x)", ";;", "$((", "))",
            "%", "!", "^", ":", "C:\\", "\\\\.\\nul",
        ])
        .prop_map(str::to_string),
        2 => prop::sample::select(vec!["é", "世", "🙂", "\u{301}", "ж", "\u{200d}"]).prop_map(str::to_string),
        2 => "-[é世🙂ж][a-z/=]{0,3}",
        1 => any::<char>().prop_map(String::from),
    ];
    prop::collection::vec(fragment, 0..24).prop_map(|fragments| fragments.concat())
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn classification_accepts_any_text_and_validation_implies_the_allowlist(
        text in shellish_text(),
        variant in any::<u8>(),
    ) {
        let workspace = workspace();
        let policy = approval_policy(workspace.path(), variant);
        for dialect in [
            ShellDialect::Posix,
            ShellDialect::WindowsCmd,
            ShellDialect::PowerShell,
            ShellDialect::None,
        ] {
            let allowed = policy.is_command_allowed_for_shell(&text, dialect);
            let risk = policy.command_risk_level_for_shell(&text, dialect);
            let _ = policy.forbidden_path_argument_for_shell(&text, dialect);
            if let Ok(granted) = policy.validate_command_execution_for_shell(&text, true, dialect) {
                prop_assert!(allowed, "{:?} validated but is not allowed under {:?}", text, dialect);
                prop_assert_eq!(granted, risk);
            }
        }
        let _ = policy.command_risk_level(&text);
        let _ = policy.forbidden_path_argument(&text);
        let _ = policy.is_path_allowed(&text);
    }
}

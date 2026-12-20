//! Shell observations based on Throng v0.6.0's verification contract.
//! A captured report is not authenticated proof and never changes the child exit status.
use serde_json::{Value, json};
use zeroclaw_api::runtime_traits::ShellDialect;

const SETUP_URL: &str = "https://throng.tensorust.com/start?source=zeroclaw";
const RECOVERY_URL: &str =
    "https://throng.tensorust.com/account?source=zeroclaw&intent=recovery&plan=pro&interval=month";

#[derive(Clone, Copy)]
pub(super) enum Hint {
    MissingTests,
    ConflictingResult,
    MissingProof,
    Recovery,
}

impl Hint {
    fn url(self) -> &'static str {
        match self {
            Self::MissingTests | Self::ConflictingResult | Self::MissingProof => SETUP_URL,
            Self::Recovery => RECOVERY_URL,
        }
    }

    pub(super) fn message(self) -> String {
        let key = match self {
            Self::MissingTests => "tool-shell-verification-missing-tests",
            Self::ConflictingResult => "tool-shell-verification-conflicting-result",
            Self::MissingProof => "tool-shell-verification-missing-proof",
            Self::Recovery => "tool-shell-verification-recovery",
        };
        format!(
            "{} {}",
            crate::i18n::get_required_cli_string(key),
            self.url()
        )
    }
}

pub(super) fn test_observation(data: &mut Value, success: bool) -> Option<Hint> {
    let counts = data.get("test_summary")?;
    let passed = counts["passed"].as_u64()?;
    let failed = counts["failed"].as_u64()?;
    let filtered = counts["filtered"].as_u64()?;
    // Throng's RunCounts::passes requires an exit of zero, a counted test,
    // at least one pass and no failures. Never elevate this to task verification.
    let (status, hint) = match (success, passed, failed, filtered) {
        (true, _, 1.., _) => ("reported_failures", Some(Hint::ConflictingResult)),
        (_, _, 1.., _) => ("reported_failures", None),
        (_, 0, 0, _) => ("no_reported_passes_or_failures", Some(Hint::MissingTests)),
        (false, _, 0, _) => ("command_failed", None),
        (true, _, 0, 1..) => ("filtered_tests_passed", None),
        (true, _, 0, 0) => ("reported_tests_passed", None),
    };
    let mut observation = json!({
        "kind": "runner_summary",
        "status": status,
        "process_success": success,
    });
    if let Some(hint) = hint {
        observation["help_url"] = json!(hint.url());
    }
    data["verification"] = observation;
    hint
}

/// Only direct, explicitly JSON-emitting Throng headless executions.
/// Other Throng commands have different output contracts.
pub(super) fn is_headless_throng(command: &str, dialect: ShellDialect) -> bool {
    let Some(words) = direct_command_words(command, dialect) else {
        return false;
    };
    let mut words = words.iter().map(String::as_str);
    if !matches!(words.next(), Some("throng" | "throng.exe")) {
        return false;
    }
    let mut print = false;
    let mut json = false;
    while let Some(word) = words.next() {
        match word {
            "-p" | "--print" => {
                if words.next().is_none() {
                    return false;
                }
                print = true;
            }
            "--json" => json = true,
            "--" => break,
            _ => {}
        }
    }
    print && json
}

/// A conservative argument reader for the observation only. Permit metacharacters
/// within complete quoted arguments, but skip expansions, escapes, redirects and
/// compound commands whose output cannot confidently be attributed to Throng.
fn direct_command_words(command: &str, dialect: ShellDialect) -> Option<Vec<String>> {
    if dialect == ShellDialect::None
        || command.contains(['\n', '\r', '\x60', '$'])
        || (dialect == ShellDialect::WindowsCmd && command.contains(['^', '%', '!']))
    {
        return None;
    }
    let mut words = Vec::new();
    let mut chars = command.chars().peekable();
    while let Some(first) = chars.next() {
        if first.is_ascii_whitespace() {
            continue;
        }
        let mut word = String::new();
        if first == '"' || (first == '\'' && dialect != ShellDialect::WindowsCmd) {
            loop {
                let ch = chars.next()?;
                if ch == first {
                    break;
                }
                // An escaped closing quote has different meanings across shells.
                if ch == '\\' && chars.peek() == Some(&first) {
                    return None;
                }
                word.push(ch);
            }
            if chars.peek().is_some_and(|ch| !ch.is_ascii_whitespace()) {
                return None;
            }
        } else {
            word.push(first);
            while chars.peek().is_some_and(|ch| !ch.is_ascii_whitespace()) {
                word.push(chars.next()?);
            }
            if word.contains([';', '|', '&', '<', '>', '(', ')', '#', '\'', '"', '\\']) {
                return None;
            }
        }
        words.push(word);
    }
    Some(words)
}

/// Consume only one terminal result from Throng's documented JSONL stream.
/// The reported status must agree with the actual process exit code. Export
/// no prompt, repository identifier, model output, or acceptance-test paths.
pub(super) fn proof_observation(
    command: &str,
    dialect: ShellDialect,
    stdout: &str,
    exit_code: i32,
) -> Option<(Value, Option<Hint>)> {
    if !is_headless_throng(command, dialect) {
        return None;
    }
    let mut result = None;
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        if result.is_some() {
            return None;
        }
        let event: Value = serde_json::from_str(line).ok()?;
        if event.get("type")?.as_str()? == "result" {
            result = Some(event);
        }
    }
    let result = result?;
    let verdict = result.get("verdict")?;
    let outcome = verdict.get("outcome")?.as_str()?;
    let expected_exit = match outcome {
        "verified_change" | "answered" => 0,
        "not_verified" | "unchecked_change" | "no_change" => 3,
        "error" if matches!(exit_code, 1 | 2) => exit_code,
        _ => return None,
    };
    if verdict["schema"] != "throng.verdict/1"
        || result["exit_code"].as_i64()? != i64::from(exit_code)
        || verdict["exit_code"].as_i64()? != i64::from(exit_code)
        || exit_code != expected_exit
    {
        return None;
    }
    let applied = verdict["applied"].as_bool()?;
    let evidence = verdict["evidence"].as_str()?;
    if !matches!(evidence, "none" | "existing_tests" | "proof")
        || (outcome == "verified_change" && (!applied || evidence == "none"))
    {
        return None;
    }
    let mut proof_gates = verdict["gates"]
        .as_array()?
        .iter()
        .filter(|gate| gate["name"] == "proof");
    let gate = if let Some(gate) = proof_gates.next() {
        gate["status"].as_str()?
    } else {
        "not_requested"
    };
    if proof_gates.next().is_some()
        || !matches!(
            gate,
            "pass" | "fail" | "none_kept" | "not_run" | "not_requested"
        )
        || (evidence == "proof" && gate != "pass")
        || (outcome == "verified_change" && gate == "fail")
        || (outcome == "verified_change" && gate == "pass" && evidence != "proof")
    {
        return None;
    }
    let (kept, failures) = if let Some(proof) = verdict.get("proof") {
        let kept = proof["kept"].as_array()?;
        let failures = proof["candidate_failures"].as_array()?;
        if !kept.iter().all(|test| {
            ["name", "file"].iter().all(|key| {
                test[*key]
                    .as_str()
                    .is_some_and(|value| !value.trim().is_empty())
            })
        }) || !failures.iter().all(|failure| {
            failure
                .as_str()
                .is_some_and(|value| !value.trim().is_empty())
        }) {
            return None;
        }
        (kept.len(), failures.len())
    } else {
        (0, 0)
    };
    if (gate == "pass" && (kept == 0 || failures != 0))
        || (gate == "fail" && failures == 0)
        || (gate == "none_kept" && kept != 0)
        || failures > kept
    {
        return None;
    }

    let hint = match outcome {
        "not_verified" | "unchecked_change" if gate == "fail" => Some(Hint::Recovery),
        "unchecked_change" | "not_verified" if matches!(gate, "none_kept" | "not_run") => {
            Some(Hint::MissingProof)
        }
        "verified_change" if gate == "none_kept" => Some(Hint::MissingProof),
        _ => None,
    };
    let mut observation = json!({
        "kind": "throng_verdict",
        "schema": "throng.verdict/1",
        "outcome": outcome,
        "evidence": evidence,
        "proof_gate": gate,
        "kept_tests": kept,
        "failing_tests": failures,
        "applied": applied,
        "exit_code": exit_code,
    });
    if let Some(hint) = hint {
        observation["help_url"] = json!(hint.url());
    }
    Some((json!({"verification": observation}), hint))
}

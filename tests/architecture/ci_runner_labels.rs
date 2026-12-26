//! Architecture gate for Quality Gate and Advisory Windows Tests runner selection.
//!
//! The compile-heavy jobs name their Blacksmith runner label directly instead
//! of reading it from a `fmt` output. `runs-on` resolves before a job is
//! created, so reading it from another job forced every compile job to wait for
//! a GitHub-hosted runner to pick up the formatting check first. Writing the
//! constant once per job is what removes that wait, and this gate is what keeps
//! the copies honest: a stray label sends one job to a different runner class,
//! and a stray cache-provider input sends it to a cache the rest of the fleet
//! never writes.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use regex::Regex;

/// The one runner label the compile-heavy fleet may use. Moving the fleet means
/// changing this constant and every job below in the same reviewed commit.
const RUNNER_LABEL: &str = "blacksmith-8vcpu-ubuntu-2404";

/// The runner label for housekeeping jobs: formatting, change detection,
/// repository guards, docs and policy gates, the Nix checks, the container
/// smoke, the Windows-test selector, and the required-gate aggregator. None of
/// them needs 8 vCPUs, but all of them were stranded on `ubuntu-latest` during
/// the 2026-09-14 hosted-runner assignment outage while the Blacksmith fleet
/// ran untouched, so the whole required gate stalled on jobs whose combined
/// work is minutes. Hosting them on Blacksmith removes GitHub's hosted pool
/// from the required gate's critical path entirely.
const HOUSEKEEPING_LABEL: &str = "blacksmith-4vcpu-ubuntu-2404";

const WINDOWS_LABEL: &str = "blacksmith-8vcpu-windows-2025";

/// Every housekeeping job in the two workflows on the Blacksmith 4-vCPU class.
/// Workflow-qualified IDs keep same-named jobs in different workflows distinct.
const HOUSEKEEPING_JOBS: [&str; 19] = [
    "ci.yml/fmt",
    "ci.yml/crates-preflight-changes",
    "ci.yml/master-debounce",
    "ci.yml/gate",
    "ci.yml/history-guard",
    "ci.yml/repo-structure",
    "ci.yml/docs-style",
    "ci.yml/zerocode-rpc-boundary",
    "ci.yml/parallel-runtime-test-changes",
    "ci.yml/path-changes",
    "ci.yml/relay-container-smoke-changes",
    "ci.yml/windows-clippy-tools-changes",
    "ci.yml/windows-required-changes",
    "ci.yml/nix-eval",
    "ci.yml/nix-hash-drift",
    "ci.yml/relay-container-smoke",
    "ci.yml/security",
    "ci.yml/web-permission-tests",
    "windows-tests.yml/windows-test-scope",
];

/// Jobs that stay on a pinned GitHub-hosted Ubuntu image because they depend on the
/// hosted image itself. `test-landlock` exercises the Landlock LSM, which the
/// GitHub kernel enables; a different runner class could silently skip that
/// security coverage. Adding a job here requires a reason of that kind, not
/// convenience: during a hosted outage, every entry in this list is a check
/// that cannot run.
const HOSTED_LINUX_JOBS: [&str; 1] = ["test-landlock"];

/// Every job that compiles the workspace on the Blacksmith fleet. A new compile
/// job must be added here, which is the point: the list is the inventory this
/// gate checks the workflow against.
const COMPILE_JOBS: [&str; 16] = [
    "lint",
    "build",
    "check",
    "check-plugin-backends",
    "msrv",
    "check-32bit",
    "bench",
    "test",
    "test-channel-features",
    "test-tool-features",
    "test-cli-only",
    "memory-postgres-test",
    "memory-mariadb-test",
    "memory-mysql-test",
    "parallel-runtime-test",
    "installer-drift",
];

/// Compile jobs that call a reusable workflow and hand it the fleet label as
/// its `runner` input. They have no `runs-on` of their own, so they are kept
/// apart from COMPILE_JOBS but still count toward the fleet inventory.
const REUSABLE_COMPILE_JOBS: [&str; 1] = ["crates-preflight"];

/// `use-blacksmith` inputs the rust-cache composite may receive. The matrix
/// expression belongs to `build`, whose macOS leg stays on the GitHub-hosted
/// cache; `'false'` also belongs to the separate Windows jobs and the web job.
const ALLOWED_CACHE_INPUTS: [&str; 3] = [
    "'true'",
    "'false'",
    "${{ matrix.target == 'x86_64-unknown-linux-gnu' }}",
];

fn ci_workflow() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::read_to_string(root.join(".github/workflows/ci.yml"))
        .expect("failed to read .github/workflows/ci.yml")
}

fn runner_workflow_jobs() -> BTreeMap<String, String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join(".github/workflows");
    ["ci.yml", "windows-tests.yml"]
        .into_iter()
        .flat_map(|filename| {
            let workflow = fs::read_to_string(root.join(filename))
                .unwrap_or_else(|error| panic!("failed to read {filename}: {error}"));
            job_blocks(&workflow)
                .into_iter()
                .map(move |(name, block)| (format!("{filename}/{name}"), block))
        })
        .collect()
}

/// Split the `jobs:` mapping into `job id -> job body`. Only scans after the
/// top-level `jobs:` key so that `on:` children such as `pull_request:` are
/// never mistaken for jobs.
fn job_blocks(workflow: &str) -> BTreeMap<String, String> {
    let (_, jobs) = workflow
        .split_once("\njobs:\n")
        .expect("workflow must declare a top-level jobs mapping");
    let header = Regex::new(r"(?m)^  ([a-z0-9-]+):$").expect("valid job-header pattern");

    let starts: Vec<(usize, String)> = header
        .captures_iter(jobs)
        .map(|capture| {
            let whole = capture.get(0).expect("match 0 always exists");
            (whole.start(), capture[1].to_string())
        })
        .collect();
    assert!(!starts.is_empty(), "workflow must define at least one job");

    let mut blocks = BTreeMap::new();
    for (index, (offset, name)) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(jobs.len(), |(next, _)| *next);
        let previous = blocks.insert(name.clone(), jobs[*offset..end].to_string());
        assert!(previous.is_none(), "duplicate job id {name} in workflow");
    }
    blocks
}

/// The `needs:` list of a job, empty when it declares none.
fn needs(block: &str) -> Vec<String> {
    let Some(line) = block.lines().find(|line| line.starts_with("    needs: [")) else {
        return Vec::new();
    };
    line.trim_start()
        .trim_start_matches("needs: [")
        .trim_end_matches(']')
        .split(',')
        .map(|entry| entry.trim().to_string())
        .filter(|entry| !entry.is_empty())
        .collect()
}

#[test]
fn compile_jobs_pin_the_runner_label_instead_of_reading_it_from_fmt() {
    let workflow = ci_workflow();
    let blocks = job_blocks(&workflow);

    assert!(
        !workflow.contains("needs.fmt.outputs"),
        "no job may read a runner label or cache provider from fmt: that forces \
         every compile job to wait for a GitHub-hosted runner before it starts"
    );

    for name in COMPILE_JOBS {
        let block = blocks
            .get(name)
            .unwrap_or_else(|| panic!("ci.yml must define the {name} job"));
        assert!(
            !needs(block).iter().any(|dependency| dependency == "fmt"),
            "{name} must not declare needs: [fmt]; the gate job is what keeps a \
             formatting error blocking merge"
        );
        let pins_label = if name == "build" {
            // The Linux leg carries the label through the matrix; macOS names
            // its GitHub-hosted image. Windows is selected independently.
            block.contains(&format!("- os: {RUNNER_LABEL}\n"))
                && block.contains("runs-on: ${{ matrix.os }}\n")
        } else {
            block.contains(&format!("    runs-on: {RUNNER_LABEL}\n"))
        };
        assert!(pins_label, "{name} must run on {RUNNER_LABEL}");
    }
}

#[test]
fn only_the_declared_compile_jobs_claim_the_blacksmith_fleet() {
    let blocks = runner_workflow_jobs();

    let claiming: BTreeSet<String> = blocks
        .iter()
        .filter(|(_, block)| block.contains(RUNNER_LABEL))
        .map(|(name, _)| name.clone())
        .collect();
    let declared: BTreeSet<String> = COMPILE_JOBS
        .into_iter()
        .chain(REUSABLE_COMPILE_JOBS)
        .map(|name| format!("ci.yml/{name}"))
        .collect();

    assert_eq!(
        claiming, declared,
        "every job using {RUNNER_LABEL} must be listed in COMPILE_JOBS or \
         REUSABLE_COMPILE_JOBS, so the fleet inventory stays reviewable in one place"
    );
}

#[test]
fn rust_cache_callers_pass_a_reviewed_provider_input() {
    let workflow = ci_workflow();

    for line in workflow.lines() {
        let Some((_, value)) = line.trim_start().split_once("use-blacksmith: ") else {
            continue;
        };
        assert!(
            ALLOWED_CACHE_INPUTS.contains(&value.trim()),
            "unexpected rust-cache provider input {value:?}: a job that writes a \
             cache the rest of the fleet never reads silently loses its cache"
        );
    }
}

#[test]
fn windows_jobs_pin_their_runners_and_recovery_pins_its_trusted_cache_writer() {
    let blocks = runner_workflow_jobs();
    let windows_label =
        Regex::new(r"blacksmith-[a-z0-9-]*windows-[a-z0-9-]+").expect("valid runner-label pattern");
    let claiming: BTreeSet<&str> = blocks
        .iter()
        .filter(|(_, block)| windows_label.is_match(block))
        .map(|(name, _)| name.as_str())
        .collect();
    let expected = BTreeSet::from([
        "ci.yml/windows-build",
        "ci.yml/windows-clippy-tools",
        "ci.yml/windows-task-owner-recovery",
    ]);
    assert_eq!(claiming, expected);
    for name in expected {
        assert!(
            blocks[name].contains(&format!("    runs-on: {WINDOWS_LABEL}\n")),
            "{name} must run on {WINDOWS_LABEL}"
        );
    }
    let service = &blocks["ci.yml/windows-service-smoke"];
    assert!(
        service.contains("    runs-on: windows-latest\n"),
        "service smoke and user PATH tests require the GitHub-hosted Windows runner"
    );
    for shell in ["powershell", "pwsh"] {
        assert!(
            service.contains(&format!(
                "        shell: {shell}\n        run: ./scripts/ci/windows_prebuilt.test.ps1\n"
            )),
            "installer PATH tests must run under {shell} on the hosted Windows runner"
        );
    }

    let recovery = &blocks["ci.yml/windows-task-owner-recovery"];
    assert!(
        recovery.contains("uses: Swatinem/rust-cache@d1527c8f67ef9af357290475d4af4b0fab8f12e0")
            && !recovery.contains("uses: ./.github/actions/rust-cache"),
        "recovery must use the tested pinned cache action, not the archived Blacksmith fork"
    );
    assert!(
        recovery.contains("          shared-key: windows-recovery-blacksmith\n"),
        "recovery needs its own stable cache rather than the Windows compilation cache"
    );
    assert!(
        recovery.contains("          cache-on-failure: 'false'\n")
            && recovery.contains(
                "          save-if: ${{ github.event_name == 'push' && github.ref == 'refs/heads/master' }}\n"
            ),
        "only successful master pushes may seed recovery; PRs and merge-queue runs must only read"
    );
}

#[test]
fn housekeeping_jobs_pin_the_four_vcpu_label() {
    let blocks = runner_workflow_jobs();

    for name in HOUSEKEEPING_JOBS {
        let block = blocks
            .get(name)
            .unwrap_or_else(|| panic!("missing workflow job {name}"));
        assert!(
            block.contains(&format!("    runs-on: {HOUSEKEEPING_LABEL}\n")),
            "{name} must run on {HOUSEKEEPING_LABEL}"
        );
    }
}

#[test]
fn only_the_declared_housekeeping_jobs_claim_the_four_vcpu_class() {
    let blocks = runner_workflow_jobs();

    let claiming: BTreeSet<&str> = blocks
        .iter()
        .filter(|(_, block)| block.contains(HOUSEKEEPING_LABEL))
        .map(|(name, _)| name.as_str())
        .collect();
    let declared: BTreeSet<&str> = HOUSEKEEPING_JOBS.into_iter().collect();

    assert_eq!(
        claiming, declared,
        "every job using {HOUSEKEEPING_LABEL} must be listed in \
         HOUSEKEEPING_JOBS, so this inventory stays reviewable in one place"
    );
}

#[test]
fn hosted_linux_stays_an_explicit_allowlist() {
    let blocks = runner_workflow_jobs();

    let hosted: BTreeSet<String> = blocks
        .iter()
        .filter(|(_, block)| {
            block
                .lines()
                .any(|line| line.starts_with("    runs-on: ubuntu-"))
        })
        .map(|(name, _)| name.clone())
        .collect();
    assert!(
        blocks["ci.yml/test-landlock"].contains("    runs-on: ubuntu-24.04\n"),
        "Landlock requires the reviewed Ubuntu 24.04 kernel/package image"
    );
    let declared: BTreeSet<String> = HOSTED_LINUX_JOBS
        .into_iter()
        .map(|name| format!("ci.yml/{name}"))
        .collect();

    assert_eq!(
        hosted, declared,
        "a Linux job may use GitHub-hosted Ubuntu only when it depends \
         on the hosted image itself (see HOSTED_LINUX_JOBS): every job here is \
         one these workflows cannot run during a hosted-runner outage"
    );
}

#[test]
fn the_required_gate_still_waits_for_formatting() {
    let workflow = ci_workflow();
    let blocks = job_blocks(&workflow);
    let gate = blocks.get("gate").expect("ci.yml must define the gate job");

    assert!(
        needs(gate).iter().any(|dependency| dependency == "fmt"),
        "CI Required Gate must keep needing fmt: it is the only thing that still \
         makes a formatting error block merge"
    );
    for name in ["windows-required-changes", "windows-build"] {
        assert!(
            needs(gate).iter().any(|dependency| dependency == name),
            "CI Required Gate must directly consume {name} so selected Windows checks cannot silently skip"
        );
    }
    let build = blocks.get("build").expect("ci.yml must define build");
    assert!(
        !needs(build)
            .iter()
            .any(|dependency| dependency == "windows-required-changes"),
        "Linux/macOS compilation must not wait for Windows selection"
    );
}

#[test]
fn reusable_compile_jobs_pass_the_fleet_label() {
    let workflow = ci_workflow();
    let blocks = job_blocks(&workflow);

    // These jobs compile the workspace and block the required gate. Without
    // an explicit `runner`, the called workflow falls back to GitHub-hosted
    // `ubuntu-latest`, which a hosted-runner outage would strand.
    for name in REUSABLE_COMPILE_JOBS {
        let block = blocks
            .get(name)
            .unwrap_or_else(|| panic!("ci.yml must define the {name} job"));
        assert!(
            block.contains("    uses: ./.github/workflows/")
                && block.contains(&format!("      runner: {RUNNER_LABEL}\n")),
            "{name} must pass runner: {RUNNER_LABEL} to its reusable workflow"
        );
    }
}

/// The job-level `if:` expression of a job, empty when it declares none.
fn job_if(block: &str) -> String {
    block
        .lines()
        .find(|line| line.starts_with("    if: "))
        .map(|line| line.trim_start().trim_start_matches("if: ").to_string())
        .unwrap_or_default()
}

/// Master pushes wait in `master-debounce` so a superseded push is cancelled
/// before its compile fleet starts. That job is skipped on pull_request and
/// merge_group, and GitHub's implicit `success()` propagates a skipped
/// ancestor transitively, so any job downstream of it that lacks an explicit
/// status function would silently skip on every PR while `CI Required Gate`
/// still reported green. This guard keeps every downstream job explicit.
#[test]
fn jobs_downstream_of_the_master_debounce_never_skip_silently() {
    let workflow = ci_workflow();
    let blocks = job_blocks(&workflow);

    let debounce = blocks
        .get("master-debounce")
        .expect("ci.yml must define the master-debounce job");
    assert_eq!(
        job_if(debounce),
        "github.event_name == 'push'",
        "master-debounce must run only on master pushes, never on PRs or the merge queue"
    );

    let gate = blocks.get("gate").expect("ci.yml must define the gate job");
    assert!(
        needs(gate)
            .iter()
            .any(|dependency| dependency == "master-debounce"),
        "CI Required Gate must need master-debounce, so a debounce failure cannot \
         leave skipped compile jobs behind a green gate"
    );

    let mut downstream: BTreeSet<String> = BTreeSet::from(["master-debounce".to_string()]);
    loop {
        let before = downstream.len();
        for (name, block) in &blocks {
            if needs(block)
                .iter()
                .any(|dependency| downstream.contains(dependency))
            {
                downstream.insert(name.clone());
            }
        }
        if downstream.len() == before {
            break;
        }
    }
    downstream.remove("master-debounce");
    downstream.remove("gate");
    assert!(
        downstream.len() > 10,
        "the compile fleet must wait on master-debounce; found only {downstream:?}"
    );

    for name in &downstream {
        let block = &blocks[name];
        let condition = job_if(block);
        assert!(
            condition.contains("!cancelled()"),
            "{name} is downstream of the push-only master-debounce and must use an \
             explicit `!cancelled()` condition; an implicit success() skips it on PRs"
        );
        for dependency in needs(block) {
            let expected = if dependency == "master-debounce" {
                "needs.master-debounce.result != 'failure'".to_string()
            } else {
                format!("needs.{dependency}.result == 'success'")
            };
            assert!(
                condition.contains(&expected),
                "{name} must check `{expected}` so replacing implicit success() does not \
                 let it run after a failed dependency"
            );
        }
    }
}

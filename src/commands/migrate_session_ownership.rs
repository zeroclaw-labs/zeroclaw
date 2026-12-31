//! Backfill ownership in the pre-native session files.
//!
//! This command is intentionally migration-only. Runtime reads and writes use
//! the native event store; this module opens the old SQLite/JSONL files only
//! while the installation fence still reports legacy mode.

use crate::config::Config;
use anyhow::{Context, Result, bail};
use std::io::Write;
use zeroclaw_infra::session_events::installation::NativeBackend;
use zeroclaw_infra::session_events::upgrade::ownership::{self, ClaimResult};
use zeroclaw_runtime::i18n::{get_required_cli_string, get_required_cli_string_with_args};

fn selected_backend(config: &Config) -> Result<NativeBackend> {
    NativeBackend::parse(&config.channels.session_backend)
        .map_err(|error| anyhow::Error::msg(error.to_string()))
        .context(get_required_cli_string(
            "cli-migrate-session-ownership-err-open-backend",
        ))
}

pub fn handle(
    list: bool,
    claim: Option<String>,
    agent_alias: Option<String>,
    yes: bool,
    config: &Config,
) -> Result<()> {
    let backend = selected_backend(config)?;
    if list {
        return list_unowned(config, backend);
    }
    if backend == NativeBackend::Jsonl {
        bail!(get_required_cli_string(
            "cli-migrate-session-ownership-err-backend-unsupported"
        ));
    }

    if let Some(key) = claim {
        let alias = agent_alias.ok_or_else(|| {
            anyhow::Error::msg(get_required_cli_string(
                "cli-migrate-session-ownership-err-missing-alias",
            ))
        })?;
        validate_alias(config, &alias)?;
        preflight(config, backend, &key)?;
        if !yes {
            print!(
                "{} ",
                get_required_cli_string_with_args(
                    "cli-migrate-session-ownership-confirm-claim",
                    &[("key", &key), ("alias", &alias)],
                )
            );
            std::io::stdout().flush()?;
            let mut input = String::new();
            std::io::stdin().read_line(&mut input)?;
            if !input.trim().eq_ignore_ascii_case("y") {
                println!(
                    "{}",
                    get_required_cli_string("cli-migrate-session-ownership-aborted")
                );
                return Ok(());
            }
        }
        claim_one(config, backend, &key, &alias)?;
        return Ok(());
    }

    bulk_claim(config, backend)
}

fn validate_alias(config: &Config, alias: &str) -> Result<()> {
    if alias.trim().is_empty() || config.agent(alias).is_none() {
        bail!(
            "{}",
            get_required_cli_string_with_args(
                "cli-migrate-session-ownership-err-unknown-agent",
                &[("alias", alias)],
            )
        );
    }
    Ok(())
}

fn preflight(config: &Config, backend: NativeBackend, key: &str) -> Result<()> {
    if !ownership::session_exists(&config.data_dir, backend, key).with_context(|| {
        get_required_cli_string("cli-migrate-session-ownership-err-open-backend")
    })? {
        bail!(
            "{}",
            get_required_cli_string_with_args(
                "cli-migrate-session-ownership-err-unknown-session",
                &[("key", key)],
            )
        );
    }
    Ok(())
}

fn claim_one(config: &Config, backend: NativeBackend, key: &str, alias: &str) -> Result<()> {
    match ownership::claim(&config.data_dir, backend, key, alias).with_context(|| {
        get_required_cli_string_with_args(
            "cli-migrate-session-ownership-err-write",
            &[("key", key)],
        )
    })? {
        ClaimResult::Claimed => {
            println!(
                "{}",
                get_required_cli_string_with_args(
                    "cli-migrate-session-ownership-claimed-one",
                    &[("key", key), ("alias", alias)],
                )
            );
            Ok(())
        }
        ClaimResult::Conflict(existing) => bail!(
            "{}",
            get_required_cli_string_with_args(
                "cli-migrate-session-ownership-err-already-owned",
                &[("key", key), ("existing", &existing)],
            )
        ),
        ClaimResult::Missing => bail!(
            "{}",
            get_required_cli_string_with_args(
                "cli-migrate-session-ownership-err-unknown-session",
                &[("key", key)],
            )
        ),
    }
}

fn list_unowned(config: &Config, backend: NativeBackend) -> Result<()> {
    let unowned = ownership::list_unowned(&config.data_dir, backend).with_context(|| {
        get_required_cli_string("cli-migrate-session-ownership-err-open-backend")
    })?;
    if unowned.is_empty() {
        println!(
            "{}",
            get_required_cli_string("cli-migrate-session-ownership-none-found")
        );
        return Ok(());
    }
    println!(
        "{}",
        get_required_cli_string("cli-migrate-session-ownership-list-header")
    );
    for (key, count) in unowned {
        println!(
            "  {}",
            get_required_cli_string_with_args(
                "cli-migrate-session-ownership-list-item",
                &[("key", &key), ("count", &count.to_string())],
            )
        );
    }
    Ok(())
}

fn bulk_claim(config: &Config, backend: NativeBackend) -> Result<()> {
    let unowned = ownership::list_unowned(&config.data_dir, backend).with_context(|| {
        get_required_cli_string("cli-migrate-session-ownership-err-open-backend")
    })?;
    if unowned.is_empty() {
        println!(
            "{}",
            get_required_cli_string("cli-migrate-session-ownership-none-found")
        );
        return Ok(());
    }
    println!(
        "{}",
        get_required_cli_string_with_args(
            "cli-migrate-session-ownership-found-count",
            &[("count", &unowned.len().to_string())],
        )
    );
    for (key, count) in &unowned {
        println!(
            "  {}",
            get_required_cli_string_with_args(
                "cli-migrate-session-ownership-list-item",
                &[("key", key), ("count", &count.to_string())],
            )
        );
    }
    print!(
        "{} ",
        get_required_cli_string("cli-migrate-session-ownership-prompt-alias")
    );
    std::io::stdout().flush()?;
    let mut alias = String::new();
    std::io::stdin().read_line(&mut alias)?;
    let alias = alias.trim().to_owned();
    validate_alias(config, &alias)?;

    let mut claimed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    for (key, _) in unowned {
        match ownership::claim(&config.data_dir, backend, &key, &alias) {
            Ok(ClaimResult::Claimed) => {
                println!(
                    "  {}",
                    get_required_cli_string_with_args(
                        "cli-migrate-session-ownership-claimed-one",
                        &[("key", &key), ("alias", &alias)],
                    )
                );
                claimed += 1;
            }
            Ok(ClaimResult::Conflict(existing)) => {
                eprintln!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-migrate-session-ownership-skip-owned",
                        &[("key", &key), ("existing", &existing)],
                    )
                );
                skipped += 1;
            }
            Ok(ClaimResult::Missing) => {
                eprintln!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-migrate-session-ownership-skip-error",
                        &[
                            ("key", &key),
                            (
                                "error",
                                &get_required_cli_string_with_args(
                                    "cli-migrate-session-ownership-err-unknown-session",
                                    &[("key", &key)],
                                ),
                            ),
                        ],
                    )
                );
                skipped += 1;
            }
            Err(error) => {
                eprintln!(
                    "{}",
                    get_required_cli_string_with_args(
                        "cli-migrate-session-ownership-skip-error",
                        &[("key", &key), ("error", &error.to_string())],
                    )
                );
                failed += 1;
            }
        }
    }
    println!(
        "{}",
        get_required_cli_string_with_args(
            "cli-migrate-session-ownership-summary",
            &[
                ("claimed", &claimed.to_string()),
                ("skipped", &skipped.to_string()),
                ("failed", &failed.to_string()),
            ],
        )
    );
    if failed > 0 {
        bail!(
            "{}",
            get_required_cli_string_with_args(
                "cli-migrate-session-ownership-err-partial",
                &[("failed", &failed.to_string())],
            )
        );
    }
    Ok(())
}

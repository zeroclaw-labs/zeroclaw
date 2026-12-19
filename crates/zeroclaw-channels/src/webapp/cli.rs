//! Operator CLI for the webapp channel: the bodies behind
//! `zeroclaw channel webapp-pair` and `zeroclaw channel webapp-devices`.
//!
//! All user-facing strings come from Fluent keys in
//! `crates/zeroclaw-i18n/locales/en/cli.ftl`.

use anyhow::{Result, bail};
use zeroclaw_config::schema::Config;
use zeroclaw_runtime::i18n::{get_required_cli_string, get_required_cli_string_with_args};

use super::{pairing, store};

/// Pairing code lifetime.
const CODE_TTL_MINUTES: i64 = 15;

fn require_instance<'a>(
    config: &'a Config,
    alias: &str,
) -> Result<&'a zeroclaw_config::schema::WebAppConfig> {
    config
        .channels
        .webapp
        .get(alias)
        .ok_or_else(|| not_configured(alias))
}

fn not_configured(alias: &str) -> anyhow::Error {
    anyhow::Error::msg(get_required_cli_string_with_args(
        "cli-webapp-not-configured",
        &[("alias", alias)],
    ))
}

/// `zeroclaw channel webapp-pair --alias <alias> --user <handle>`:
/// validates the handle and its peer grant, writes a one-time code into the
/// alias's store, and prints where to enter the code, plus the code.
pub fn pair_alias(config: &Config, alias: &str, user: &str) -> Result<()> {
    let _instance = require_instance(config, alias)?;
    if !pairing::valid_handle(user) {
        bail!(
            "{}",
            get_required_cli_string_with_args("cli-webapp-pair-invalid-handle", &[("user", user)])
        );
    }
    // The design keeps membership out of the channel config: peer_groups is
    // the only place a user is granted, so refuse here rather than hand out
    // a code nobody may redeem.
    let peers = config.channel_external_peers("webapp", alias);
    // Same helper the HTTP layer uses at request time, so a wildcard or
    // deny entry in peer_groups cannot make the CLI and the server disagree.
    if !crate::allowlist::is_user_allowed(&peers, user, crate::allowlist::Match::Sensitive) {
        bail!(
            "{}",
            get_required_cli_string_with_args(
                "cli-webapp-pair-not-allowed",
                &[("user", user), ("alias", alias)],
            )
        );
    }

    let code = pairing::generate_code()?;
    let expires_at = store::now_millis() + CODE_TTL_MINUTES * 60 * 1000;
    let db = store::Store::open(&store::Store::db_path(&config.data_dir, alias))?;
    db.insert_pair_code(&pairing::sha256(code.as_bytes()), user, expires_at)?;

    println!("{}", get_required_cli_string("cli-webapp-pair-enter"));
    println!(
        "{}",
        get_required_cli_string_with_args("cli-webapp-pair-code", &[("code", &code)])
    );
    Ok(())
}

/// `zeroclaw channel webapp-devices --alias <alias> [--revoke <device_id>]`.
pub fn list_devices(config: &Config, alias: &str, revoke: Option<&str>) -> Result<()> {
    let _instance = require_instance(config, alias)?;
    let db = store::Store::open(&store::Store::db_path(&config.data_dir, alias))?;

    if let Some(device_id) = revoke {
        let revoked = db.revoke_device(device_id)?;
        if revoked {
            println!(
                "{}",
                get_required_cli_string_with_args(
                    "cli-webapp-devices-revoked",
                    &[("id", device_id)]
                )
            );
        } else {
            bail!(
                "{}",
                get_required_cli_string_with_args(
                    "cli-webapp-devices-no-such-device",
                    &[("id", device_id)],
                )
            );
        }
        return Ok(());
    }

    let devices = db.list_devices()?;
    println!(
        "{}",
        get_required_cli_string_with_args("cli-webapp-devices-header", &[("alias", alias)])
    );
    if devices.is_empty() {
        println!(
            "{}",
            get_required_cli_string_with_args("cli-webapp-devices-empty", &[("alias", alias)])
        );
        return Ok(());
    }
    for device in devices {
        println!(
            "{}",
            get_required_cli_string_with_args(
                "cli-webapp-devices-row",
                &[
                    ("id", &device.id),
                    ("user", &device.user),
                    ("name", &device.name),
                    ("created", &format_millis(device.created_at)),
                    (
                        "last_seen",
                        &device
                            .last_seen_at
                            .map_or_else(|| "—".to_string(), format_millis)
                    ),
                    ("state", &device_state(device.revoked_at)),
                ],
            )
        );
    }
    Ok(())
}

fn format_millis(millis: i64) -> String {
    use chrono::{TimeZone, Utc};
    match Utc.timestamp_millis_opt(millis) {
        chrono::LocalResult::Single(dt) => dt.format("%Y-%m-%d %H:%M UTC").to_string(),
        _ => "—".to_string(),
    }
}

fn device_state(revoked_at: Option<i64>) -> String {
    match revoked_at {
        None => get_required_cli_string("cli-webapp-device-state-active"),
        Some(at) => get_required_cli_string_with_args(
            "cli-webapp-device-state-revoked",
            &[("at", &format_millis(at))],
        ),
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn format_millis_renders_utc_and_placeholder() {
        assert_eq!(format_millis(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_millis(i64::MIN), "—");
    }

    #[test]
    fn invalid_handle_message_keeps_the_literal_regex() {
        // Fluent reads an unescaped `{` as an expression start, so the regex
        // in this message only survives if the catalogue escapes it; pin the
        // rendered text, not just the source file.
        let msg = get_required_cli_string_with_args(
            "cli-webapp-pair-invalid-handle",
            &[("user", "BAD HANDLE")],
        );
        assert!(msg.contains("{0,31}"), "rendered: {msg}");
    }

    #[test]
    fn device_state_marks_revocation() {
        assert_eq!(device_state(None), "Active");
        assert!(device_state(Some(0)).starts_with("Revoked"));
    }
}

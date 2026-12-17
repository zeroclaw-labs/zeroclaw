//! Operator controls shared by Telegram slash commands and the gateway API.
//!
//! Settings toggles persist through `Config::save_dirty`. Restart actions shell
//! out to systemd (`neuro` user service) or `systemctl reboot` (full host).

use anyhow::{Context, Result, bail};
use neuro_config::schema::{BotUiLanguage, Config};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tokio::io::{AsyncBufReadExt, BufReader};

/// Allowed inbound message buffer presets (seconds). Maps to `[channels].debounce_ms`.
pub const MESSAGE_BUFFER_PRESETS_SECS: &[u64] = &[0, 3, 30, 300];

/// Snapshot of the knobs exposed by `/settings` and `GET /api/ops/settings`.
#[derive(Debug, Clone, Serialize)]
pub struct OpsSettings {
    pub image_gen_enabled: bool,
    pub scheduler_enabled: bool,
    pub telegram_enabled: bool,
    /// `channels.telegram.<alias>.echo_voice_transcript` for the resolved alias.
    pub echo_voice_transcript: bool,
    /// `channels.telegram.<alias>.message_format == rich` for the resolved alias.
    pub rich_messages: bool,
    /// `[channels].debounce_ms` expressed as seconds (one of [`MESSAGE_BUFFER_PRESETS_SECS`]).
    pub message_buffer_secs: u64,
    /// `[channels].show_tool_calls` — stream tool invocations to the channel.
    pub show_tool_calls: bool,
    /// `[channels].verbose_errors` — show full raw provider errors instead of
    /// short friendly messages.
    pub verbose_errors: bool,
    /// Telegram channel alias backing the settings above (e.g. `tg`).
    pub telegram_alias: String,
    pub agent_alias: String,
    pub risk_profile: String,
    pub model_provider: String,
    /// `channels.telegram.<alias>.bot_ui_language` (`ru` | `en` | `uk`).
    pub bot_ui_language: BotUiLanguage,
    /// A proactive check-in job (`after_last_message`) exists for the chat the
    /// card is shown in. Per-chat, so the snapshot leaves it `false` and the
    /// Telegram handler fills it via [`with_proactive_state`].
    pub proactive_enabled: bool,
    /// Model of the active agent's provider (chat), `n/a` when unknown.
    pub chat_model: String,
    /// `[image_gen].default_model`.
    pub image_model: String,
    /// `[transcription].model`.
    pub voice_model: String,
}

/// Resolve the Telegram channel alias used for operator settings.
///
/// Prefers `preferred` when that alias exists; otherwise the first enabled
/// entry; otherwise any configured alias.
pub fn resolve_telegram_alias(config: &Config, preferred: Option<&str>) -> Option<String> {
    if let Some(alias) = preferred.filter(|a| config.channels.telegram.contains_key(*a)) {
        return Some(alias.to_string());
    }
    config
        .channels
        .telegram
        .iter()
        .find(|(_, c)| c.enabled)
        .map(|(alias, _)| alias.clone())
        .or_else(|| config.channels.telegram.keys().next().cloned())
}

fn telegram_entry(
    config: &Config,
    preferred: Option<&str>,
) -> Option<(String, neuro_config::schema::TelegramConfig)> {
    let alias = resolve_telegram_alias(config, preferred)?;
    config
        .channels
        .telegram
        .get(&alias)
        .cloned()
        .map(|entry| (alias, entry))
}

/// Normalize `[channels].debounce_ms` to the nearest allowed preset for display.
pub fn message_buffer_secs_from_ms(debounce_ms: u64) -> u64 {
    let secs = debounce_ms / 1000;
    if MESSAGE_BUFFER_PRESETS_SECS.contains(&secs) {
        return secs;
    }
    MESSAGE_BUFFER_PRESETS_SECS
        .iter()
        .min_by_key(|preset| preset.abs_diff(secs))
        .copied()
        .unwrap_or(0)
}

/// Next preset when cycling via `/settings` (`msg_buffer:toggle`).
pub fn next_message_buffer_preset(current_secs: u64) -> u64 {
    let pos = MESSAGE_BUFFER_PRESETS_SECS
        .iter()
        .position(|&s| s == current_secs)
        .unwrap_or(0);
    MESSAGE_BUFFER_PRESETS_SECS[(pos + 1) % MESSAGE_BUFFER_PRESETS_SECS.len()]
}

/// Build the operator settings snapshot for `agent_alias` (falls back to the
/// first enabled agent when the alias is empty or unknown).
pub fn settings_snapshot(config: &Config, agent_alias: &str) -> OpsSettings {
    settings_snapshot_for_telegram(config, agent_alias, None)
}

/// Like [`settings_snapshot`] but pins Telegram channel settings to `telegram_alias`.
pub fn settings_snapshot_for_telegram(
    config: &Config,
    agent_alias: &str,
    telegram_alias: Option<&str>,
) -> OpsSettings {
    let (alias, agent) = resolve_agent(config, agent_alias);
    let alias_for_models = alias.clone();
    let (telegram_alias, telegram) = telegram_entry(config, telegram_alias).unwrap_or_else(|| {
        (
            "n/a".into(),
            neuro_config::schema::TelegramConfig::default(),
        )
    });

    OpsSettings {
        image_gen_enabled: config.image_gen.enabled,
        scheduler_enabled: config.scheduler.enabled,
        telegram_enabled: telegram.enabled,
        echo_voice_transcript: telegram.echo_voice_transcript,
        rich_messages: telegram.message_format == neuro_config::schema::TelegramMessageFormat::Rich,
        message_buffer_secs: message_buffer_secs_from_ms(config.channels.debounce_ms),
        show_tool_calls: config.channels.show_tool_calls,
        verbose_errors: config.channels.verbose_errors,
        telegram_alias,
        agent_alias: alias,
        risk_profile: agent
            .map(|a| a.risk_profile.to_string())
            .unwrap_or_else(|| "n/a".into()),
        model_provider: agent
            .map(|a| a.model_provider.to_string())
            .unwrap_or_else(|| "n/a".into()),
        bot_ui_language: telegram.bot_ui_language,
        proactive_enabled: false,
        chat_model: agent_chat_model(config, &alias_for_models).unwrap_or_else(|| "n/a".into()),
        image_model: config.image_gen.default_model.clone(),
        voice_model: config.transcription.model.clone(),
    }
}

fn agent_chat_model(config: &Config, agent_alias: &str) -> Option<String> {
    config
        .resolved_model_provider_for_agent(agent_alias)
        .and_then(|(_, _, entry)| entry.model.clone())
}

/// Active agent's `aiworkers` provider: `(type, alias, api_key, chat model)`.
fn aiworkers_provider(config: &Config) -> Result<(String, String, String, String)> {
    let (agent, _) = resolve_agent(config, "");
    let (ty, al, entry) = config
        .resolved_model_provider_for_agent(&agent)
        .context("the active agent has no model provider")?;
    if ty != "aiworkers" {
        bail!("model choice works with the aiworkers provider (the agent uses `{ty}`)");
    }
    let key = entry
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .context("the aiworkers provider has no api_key")?
        .to_string();
    Ok((
        ty.to_string(),
        al.to_string(),
        key,
        entry.model.clone().unwrap_or_default(),
    ))
}

/// Pick the next/requested model from `candidates`; a model the key cannot
/// use points the human to the Mini App to enable it.
fn choose_model(candidates: &[String], current: &str, value: &str, what: &str) -> Result<String> {
    use crate::aiworkers_onboard as aw;
    if value == "toggle" {
        return aw::next_in_cycle(candidates, current).with_context(|| {
            format!(
                "no {what} models are enabled for your key — enable them in the Mini App: {}",
                aw::MINI_APP_URL
            )
        });
    }
    candidates
        .iter()
        .find(|m| m.eq_ignore_ascii_case(value))
        .cloned()
        .with_context(|| {
            format!(
                "{what} model '{value}' is not enabled for your key. Available: {}. \
                 Enable more in the Mini App: {}",
                candidates.join(", "),
                aw::MINI_APP_URL
            )
        })
}

/// Delete an agent: config cascade (refused on hard refs such as a sole-owner
/// channel or an enabled heartbeat), its cron jobs, and its workspace (moved
/// to `<data_dir>/agents/_deleted/`). Memory rows are kept.
pub async fn delete_agent_for_telegram(config: &mut Config, alias: &str) -> Result<()> {
    use neuro_config::alias_refs::{self, AliasKind, CascadePolicy};
    if alias_refs::is_reserved_agent_alias(alias) {
        bail!("the `default` agent is reserved and cannot be deleted");
    }
    let workspace = config.agent_workspace_dir(alias);
    let report = alias_refs::delete_with_cascade(
        config,
        &AliasKind::Agent,
        alias,
        CascadePolicy::RefuseOnHard,
    )
    .map_err(|e| anyhow::anyhow!("cannot delete agent `{alias}`: {e}"))?;
    for path in report.dirty_paths() {
        config.mark_dirty(&path);
    }
    config
        .save_dirty()
        .await
        .context("failed to persist agent deletion")?;
    let _ = crate::cron::remove_jobs_by_agent(config, alias);
    if workspace.exists() {
        let ts = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let archive = config
            .data_dir
            .join("agents")
            .join("_deleted")
            .join(format!("{alias}-{ts}"));
        if tokio::fs::create_dir_all(&archive).await.is_ok() {
            let _ = tokio::fs::rename(&workspace, archive.join("workspace")).await;
        }
    }
    Ok(())
}

/// Minutes of user silence before a proactive check-in (the default mode).
pub const PROACTIVE_IDLE_MINUTES: u64 = 60;

const PROACTIVE_JOB_NAME: &str = "proactive-checkin";

fn proactive_prompt(idle_minutes: u64) -> String {
    format!(
        "The user has not written for about {idle_minutes} minutes. Look at the recent \
         conversation. If there is a natural, useful reason to check in (an open question, an \
         unfinished task, something you promised), send ONE short friendly message in the \
         user's language. Otherwise reply exactly NO_REPLY."
    )
}

fn proactive_jobs_for_chat(config: &Config, chat_id: &str) -> Vec<crate::cron::CronJob> {
    crate::cron::list_jobs(config)
        .unwrap_or_default()
        .into_iter()
        .filter(|j| {
            matches!(j.schedule, crate::cron::Schedule::AfterLastMessage { .. })
                && j.delivery.channel.as_deref() == Some("telegram")
                && j.delivery.to.as_deref() == Some(chat_id)
        })
        .collect()
}

/// Fill `proactive_enabled` for the chat the settings card is shown in.
pub fn with_proactive_state(
    mut settings: OpsSettings,
    config: &Config,
    chat_id: &str,
) -> OpsSettings {
    settings.proactive_enabled = proactive_jobs_for_chat(config, chat_id)
        .iter()
        .any(|j| j.enabled);
    settings
}

/// Turn proactive check-ins on/off (`None` toggles) for a Telegram chat by
/// adding/removing an `after_last_message` cron job that delivers to it.
/// Returns the new state. Idempotent: enabling twice keeps a single job.
pub fn set_proactive_for_telegram(
    config: &Config,
    agent_alias: &str,
    chat_id: &str,
    enabled: Option<bool>,
) -> Result<bool> {
    let existing = proactive_jobs_for_chat(config, chat_id);
    let next = enabled.unwrap_or(existing.is_empty());
    if !next {
        for job in &existing {
            crate::cron::remove_job(config, &job.id)?;
        }
        return Ok(false);
    }
    if existing.is_empty() {
        let (alias, _) = resolve_agent(config, agent_alias);
        crate::cron::add_agent_job(
            config,
            &alias,
            Some(PROACTIVE_JOB_NAME.to_string()),
            crate::cron::Schedule::AfterLastMessage {
                idle_minutes: PROACTIVE_IDLE_MINUTES,
            },
            &proactive_prompt(PROACTIVE_IDLE_MINUTES),
            crate::cron::SessionTarget::Main,
            None,
            Some(crate::cron::DeliveryConfig {
                mode: "announce".into(),
                channel: Some("telegram".into()),
                to: Some(chat_id.to_string()),
                thread_id: None,
                best_effort: true,
            }),
            false,
            None,
            true,
        )?;
    }
    Ok(true)
}

fn resolve_agent<'a>(
    config: &'a Config,
    agent_alias: &str,
) -> (String, Option<&'a neuro_config::schema::AliasedAgentConfig>) {
    if !agent_alias.is_empty()
        && let Some(agent) = config.agent(agent_alias)
    {
        return (agent_alias.to_string(), Some(agent));
    }
    if let Some((alias, agent)) = config.agents.iter().find(|(_, a)| a.enabled) {
        return (alias.clone(), Some(agent));
    }
    ("n1".into(), None)
}

/// Human-readable settings card (Telegram / API text body).
pub fn format_settings_text(settings: &OpsSettings) -> String {
    crate::telegram_ui::format_settings_text(settings)
}

/// Inline keyboard for Telegram `/settings`.
pub fn settings_inline_keyboard(settings: &OpsSettings) -> serde_json::Value {
    crate::telegram_ui::settings_inline_keyboard(settings)
}

/// Apply a settings mutation. `key` is one of `image_gen`, `scheduler`,
/// `telegram`, `voice_echo`, `rich_messages`, `msg_buffer`, `tool_calls`, `verbose_errors`,
/// `bot_lang`; `value` is `toggle`, `on`, `off`, or for `msg_buffer` one of
/// `0`, `3`, `30`, `300`.
pub async fn apply_setting(config: &mut Config, key: &str, value: &str) -> Result<OpsSettings> {
    apply_setting_for_telegram(config, key, value, None).await
}

/// Like [`apply_setting`] but pins Telegram channel mutations to `telegram_alias`.
pub async fn apply_setting_for_telegram(
    config: &mut Config,
    key: &str,
    value: &str,
    telegram_alias: Option<&str>,
) -> Result<OpsSettings> {
    let enabled = match value {
        "toggle" => None,
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        other => bail!("invalid settings value '{other}' (use toggle|on|off)"),
    };

    match key {
        "image_gen" => {
            let next = enabled.unwrap_or(!config.image_gen.enabled);
            config.image_gen.enabled = next;
            config.mark_dirty("image_gen.enabled");
        }
        "scheduler" => {
            let next = enabled.unwrap_or(!config.scheduler.enabled);
            config.scheduler.enabled = next;
            config.mark_dirty("scheduler.enabled");
        }
        "telegram" => {
            let alias = resolve_telegram_alias(config, telegram_alias)
                .context("no channels.telegram.<alias> entry configured")?;
            let entry = config
                .channels
                .telegram
                .get_mut(&alias)
                .with_context(|| format!("channels.telegram.{alias} is not configured"))?;
            let next = enabled.unwrap_or(!entry.enabled);
            entry.enabled = next;
            config.mark_dirty(&format!("channels.telegram.{alias}.enabled"));
        }
        "voice_echo" => {
            let alias = resolve_telegram_alias(config, telegram_alias)
                .context("no channels.telegram.<alias> entry configured")?;
            let entry = config
                .channels
                .telegram
                .get_mut(&alias)
                .with_context(|| format!("channels.telegram.{alias} is not configured"))?;
            let next = enabled.unwrap_or(!entry.echo_voice_transcript);
            entry.echo_voice_transcript = next;
            config.mark_dirty(&format!("channels.telegram.{alias}.echo_voice_transcript"));
        }
        "rich_messages" => {
            use neuro_config::schema::TelegramMessageFormat;
            let alias = resolve_telegram_alias(config, telegram_alias)
                .context("no channels.telegram.<alias> entry configured")?;
            let entry = config
                .channels
                .telegram
                .get_mut(&alias)
                .with_context(|| format!("channels.telegram.{alias} is not configured"))?;
            let next = enabled.unwrap_or(entry.message_format != TelegramMessageFormat::Rich);
            entry.message_format = if next {
                TelegramMessageFormat::Rich
            } else {
                TelegramMessageFormat::Classic
            };
            config.mark_dirty(&format!("channels.telegram.{alias}.message_format"));
        }
        "msg_buffer" => {
            let current = message_buffer_secs_from_ms(config.channels.debounce_ms);
            let next_secs = match value {
                "toggle" => next_message_buffer_preset(current),
                "0" | "off" => 0,
                "3" => 3,
                "30" => 30,
                "300" => 300,
                other => other
                    .parse::<u64>()
                    .ok()
                    .filter(|s| MESSAGE_BUFFER_PRESETS_SECS.contains(s))
                    .ok_or_else(|| {
                        anyhow::Error::msg(format!(
                            "invalid msg_buffer value '{other}' (use toggle or 0|3|30|300)"
                        ))
                    })?,
            };
            config.channels.debounce_ms = next_secs.saturating_mul(1000);
            config.mark_dirty("channels.debounce_ms");
        }
        "tool_calls" => {
            let next = enabled.unwrap_or(!config.channels.show_tool_calls);
            config.channels.show_tool_calls = next;
            config.mark_dirty("channels.show_tool_calls");
        }
        "verbose_errors" => {
            let next = enabled.unwrap_or(!config.channels.verbose_errors);
            config.channels.verbose_errors = next;
            config.mark_dirty("channels.verbose_errors");
        }
        "bot_lang" => {
            let alias = resolve_telegram_alias(config, telegram_alias)
                .context("no channels.telegram.<alias> entry configured")?;
            let entry = config
                .channels
                .telegram
                .get_mut(&alias)
                .with_context(|| format!("channels.telegram.{alias} is not configured"))?;
            let next = match value {
                "toggle" => crate::telegram_ui::next_bot_ui_language(entry.bot_ui_language),
                "ru" => BotUiLanguage::Ru,
                "en" => BotUiLanguage::En,
                "uk" => BotUiLanguage::Uk,
                other => bail!("invalid bot_lang value '{other}' (use toggle|ru|en|uk)"),
            };
            entry.bot_ui_language = next;
            config.mark_dirty(&format!("channels.telegram.{alias}.bot_ui_language"));
        }
        "model_chat" | "model_image" => {
            use crate::aiworkers_onboard as aw;
            let (ty, al, api_key, chat_now) = aiworkers_provider(config)?;
            let models = aw::key_profile(&api_key).await?.models;
            if key == "model_chat" {
                let next = choose_model(&aw::chat_models(&models), &chat_now, value, "chat")?;
                config.set_prop_persistent(&format!("providers.models.{ty}.{al}.model"), &next)?;
            } else {
                let current = config.image_gen.default_model.clone();
                let next = choose_model(&aw::image_models(&models), &current, value, "image")?;
                config.set_prop_persistent("image_gen.enabled", "true")?;
                config.set_prop_persistent("image_gen.model_provider", &format!("{ty}.{al}"))?;
                config.set_prop_persistent("image_gen.default_model", &next)?;
            }
        }
        "model_voice" => {
            let list: Vec<String> = crate::aiworkers_onboard::VOICE_MODELS
                .iter()
                .map(|m| (*m).to_string())
                .collect();
            let current = config.transcription.model.clone();
            let next = choose_model(&list, &current, value, "voice")?;
            config.set_prop_persistent("transcription.model", &next)?;
        }
        "refresh" => {}
        other => bail!("unknown settings key '{other}'"),
    }

    if key != "refresh" {
        config
            .save_dirty()
            .await
            .context("failed to persist settings")?;
    }

    Ok(settings_snapshot_for_telegram(config, "", telegram_alias))
}

// ── /agents: active-agent selection, listing, profile ──────────────────────

/// One row of the `/agents` list card.
#[derive(Debug, Clone, Serialize)]
pub struct AgentSummary {
    pub alias: String,
    pub enabled: bool,
    /// Whether this agent currently owns the shared Telegram channel (i.e. is
    /// the bot's active persona).
    pub active: bool,
    /// Whether this agent owns a dedicated Telegram channel besides the
    /// operator bot we are talking through. Derived from `agents.*.channels`.
    pub bound: bool,
    /// Dotted `model_provider` reference (e.g. `anthropic.default`).
    pub model_provider: String,
}

/// Resolve the alias of the agent that currently owns the shared Telegram
/// channel (the active persona). Derived live from channel ownership — never
/// cached — so it always reflects the canonical config.
pub fn active_agent_alias(config: &Config, telegram_alias: Option<&str>) -> Option<String> {
    let tg = resolve_telegram_alias(config, telegram_alias)?;
    let channel_ref = format!("telegram.{tg}");
    config.agent_for_channel(&channel_ref).map(str::to_string)
}

/// Snapshot every configured agent for the `/agents` list, marking the active
/// one and sorting by alias for stable rendering.
pub fn agents_snapshot(config: &Config, telegram_alias: Option<&str>) -> Vec<AgentSummary> {
    let operator = resolve_telegram_alias(config, telegram_alias);
    let active = active_agent_alias(config, telegram_alias);
    let mut list: Vec<AgentSummary> = config
        .agents
        .iter()
        .map(|(alias, agent)| AgentSummary {
            alias: alias.clone(),
            enabled: agent.enabled,
            active: active.as_deref() == Some(alias.as_str()),
            bound: operator
                .as_deref()
                .is_some_and(|op| dedicated_telegram_alias(config, alias, op).is_some()),
            model_provider: agent.model_provider.to_string(),
        })
        .collect();
    list.sort_by(|a, b| a.alias.cmp(&b.alias));
    list
}

/// One external (not run by us) Telegram bot shown in the `/agents` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExternalBotSummary {
    pub alias: String,
    pub username: String,
    pub title: Option<String>,
}

impl ExternalBotSummary {
    /// Link the operator taps to write to the bot; derived, never stored.
    #[must_use]
    pub fn url(&self) -> String {
        format!("https://t.me/{}", self.username)
    }
}

/// Extract a bot username from `@name`, `t.me/name` or
/// `https://t.me/name[?start=..]`. A bare word is NOT accepted: it is a normal
/// agent name ("salesbot"). Only public bot usernames pass: 5-32 chars of
/// `[A-Za-z0-9_]` ending in `bot`; invite links are refused.
#[must_use]
pub fn parse_external_bot_ref(input: &str) -> Option<String> {
    let s = input.trim();
    let lower = s.to_ascii_lowercase();
    let no_scheme = ["https://", "http://"]
        .iter()
        .find_map(|p| lower.strip_prefix(p).map(|_| &s[p.len()..]))
        .unwrap_or(s);
    let no_scheme_lower = no_scheme.to_ascii_lowercase();
    let after_host = ["t.me/", "telegram.me/"].iter().find_map(|p| {
        no_scheme_lower
            .strip_prefix(p)
            .map(|_| &no_scheme[p.len()..])
    });
    let name = match after_host {
        Some(rest) => rest.strip_prefix('@').unwrap_or(rest),
        None => s.strip_prefix('@')?,
    };
    let name = name.split(['?', '/', '#']).next().unwrap_or("");
    let valid = (5..=32).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.to_ascii_lowercase().ends_with("bot");
    valid.then(|| name.to_string())
}

/// External bots sorted by alias. The only source is `[external_bots]`.
#[must_use]
pub fn external_bots_snapshot(config: &Config) -> Vec<ExternalBotSummary> {
    let mut list: Vec<ExternalBotSummary> = config
        .external_bots
        .iter()
        .filter(|(_, b)| !b.username.is_empty())
        .map(|(alias, b)| ExternalBotSummary {
            alias: alias.clone(),
            username: b.username.clone(),
            title: b.title.clone(),
        })
        .collect();
    list.sort_by(|a, b| a.alias.cmp(&b.alias));
    list
}

/// Register an external bot from user input and persist it. Returns the
/// stored summary. Duplicate usernames (case-insensitive) are refused.
pub async fn add_external_bot(config: &mut Config, input: &str) -> Result<ExternalBotSummary> {
    let username = parse_external_bot_ref(input).context(
        "not a bot username: expected @name or a t.me link to a bot (username ends in `bot`)",
    )?;
    if config
        .external_bots
        .values()
        .any(|b| b.username.eq_ignore_ascii_case(&username))
    {
        bail!("@{username} is already in the list");
    }
    let alias = username.to_ascii_lowercase();
    neuro_config::alias_refs::create_map_key_checked(config, "external_bots", &alias)
        .map_err(|e| anyhow::Error::msg(e.to_string()))?;
    config.set_prop_persistent(&format!("external_bots.{alias}.username"), &username)?;
    config
        .save_dirty()
        .await
        .context("failed to persist external bot")?;
    Ok(ExternalBotSummary {
        alias,
        username,
        title: None,
    })
}

/// Drop an external bot from the list. Touches only `[external_bots]`.
pub async fn remove_external_bot(config: &mut Config, alias: &str) -> Result<()> {
    let removed = config
        .delete_map_key("external_bots", alias)
        .map_err(anyhow::Error::msg)?;
    if !removed {
        bail!("external bot `{alias}` not found");
    }
    config.mark_dirty("external_bots");
    config
        .save_dirty()
        .await
        .context("failed to persist external bot removal")?;
    Ok(())
}

/// Enumerate configured model providers as `(dotted_ref, model)` pairs for the
/// new-agent model picker. `dotted_ref` is `<type>.<alias>` (e.g.
/// `anthropic.default`); `model` is the concrete model string (may be empty).
pub fn available_model_providers(config: &Config) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = config
        .providers
        .models
        .iter_entries()
        .map(|(ty, alias, base)| {
            (
                format!("{ty}.{alias}"),
                base.model.clone().unwrap_or_default(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Make `target_alias` the active agent behind the shared Telegram bot.
///
/// Active agent = the sole owner of the `telegram.<alias>` channel ref (see
/// [`Config::agent_for_channel`]). We remove that ref from every other agent,
/// add it to the target, enable the target, and persist. No duplicate state:
/// "active" is derived from channel ownership, not stored separately.
///
/// Callers must restart/reload the daemon afterwards for the running
/// orchestrator (single-agent mode) to route to the new agent.
pub async fn set_active_agent(
    config: &mut Config,
    target_alias: &str,
    telegram_alias: Option<&str>,
) -> Result<String> {
    if !config.agents.contains_key(target_alias) {
        bail!("agent '{target_alias}' does not exist");
    }
    let tg = resolve_telegram_alias(config, telegram_alias)
        .context("no channels.telegram.<alias> entry configured")?;
    let channel_ref = format!("telegram.{tg}");

    // Compute the desired channel list for each agent up front (immutable
    // borrow), then apply writes (mutable borrow) to satisfy the borrow checker.
    let desired: Vec<(String, Vec<String>)> = config
        .agents
        .iter()
        .map(|(alias, agent)| {
            let mut refs: Vec<String> = agent
                .channels
                .iter()
                .map(ToString::to_string)
                .filter(|r| r != &channel_ref)
                .collect();
            if alias == target_alias {
                refs.push(channel_ref.clone());
            }
            (alias.clone(), refs)
        })
        .collect();

    for (alias, refs) in desired {
        let current: Vec<String> = config
            .agents
            .get(&alias)
            .map(|a| a.channels.iter().map(ToString::to_string).collect())
            .unwrap_or_default();
        if current == refs {
            continue;
        }
        let path = format!("agents.{alias}.channels");
        let json = serde_json::to_string(&refs).unwrap_or_else(|_| "[]".to_string());
        config
            .set_prop_persistent(&path, &json)
            .with_context(|| format!("failed to update {path}"))?;
    }

    if !config
        .agents
        .get(target_alias)
        .map(|a| a.enabled)
        .unwrap_or(false)
    {
        config
            .set_prop_persistent(&format!("agents.{target_alias}.enabled"), "true")
            .with_context(|| format!("failed to enable agent {target_alias}"))?;
    }

    config
        .save_dirty()
        .await
        .context("failed to persist active agent")?;
    Ok(target_alias.to_string())
}

/// Suggested BotFather username for an agent alias: latin/digits/`_`, 5–32
/// chars, always ends with `bot`. Telegram appends `bot` itself when the
/// suffix is missing; we do it here so the deep-link matches the card.
#[must_use]
pub fn suggested_bot_username(alias: &str) -> String {
    let mut raw: String = alias
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    while raw.contains("__") {
        raw = raw.replace("__", "_");
    }
    let mut s = raw.trim_matches('_').to_string();
    if s.is_empty() {
        s = "agent".into();
    }
    if !s.ends_with("bot") {
        s.push_str("bot");
    }
    if s.len() > 32 {
        let keep = 32usize.saturating_sub(3);
        s = format!("{}bot", s.chars().take(keep).collect::<String>());
    }
    if s.len() < 5 {
        s = "agentbot".into();
    }
    s
}

/// Bind a freshly created managed bot to an unbound agent whose suggested
/// username matches `bot_username`. Used when the URL button was tapped from
/// the `/agents` list (no pending card bind). Source of truth is still
/// `agents.*.channels` — this only picks the alias to bind.
#[must_use]
pub fn unbound_agent_for_suggested_bot(
    config: &Config,
    operator_tg: &str,
    bot_username: &str,
) -> Option<String> {
    let want = bot_username
        .trim()
        .trim_start_matches('@')
        .to_ascii_lowercase();
    if want.is_empty() {
        return None;
    }
    let mut matches: Vec<String> = config
        .agents
        .keys()
        .filter(|alias| {
            dedicated_telegram_alias(config, alias, operator_tg).is_none()
                && suggested_bot_username(alias).eq_ignore_ascii_case(&want)
        })
        .cloned()
        .collect();
    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

/// Managed-bot creation deep link (`t.me/newbot/{manager}/{suggested}?name=`).
#[must_use]
pub fn managed_bot_creation_url(
    manager_username: &str,
    suggested_username: &str,
    name: &str,
) -> String {
    let manager = manager_username.trim().trim_start_matches('@');
    let suggested = suggested_username.trim().trim_start_matches('@');
    format!(
        "https://t.me/newbot/{manager}/{suggested}?name={}",
        query_encode(name)
    )
}

fn query_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        match *b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Dedicated Telegram channel alias owned by `agent` that is not the operator
/// bot `operator_tg`. Resolved live from `agents.<agent>.channels`.
#[must_use]
pub fn dedicated_telegram_alias(config: &Config, agent: &str, operator_tg: &str) -> Option<String> {
    let agent_cfg = config.agents.get(agent)?;
    let refs: Vec<&str> = agent_cfg
        .channels
        .iter()
        .filter_map(|c| c.as_str().strip_prefix("telegram."))
        .filter(|a| *a != operator_tg)
        .collect();
    if refs.contains(&agent) {
        return Some(agent.to_string());
    }
    refs.first().map(|s| (*s).to_string())
}

/// Channel key to create for a dedicated bot of `agent`.
///
/// Classic bind is `channels.telegram.<agent>`. When that alias is already the
/// operator (`telegram.1` / agent `1`), use `{agent}_bot` so the control-plane
/// channel is not stolen.
#[must_use]
pub fn dedicated_bind_slot(agent: &str, operator_telegram: &str) -> String {
    if agent == operator_telegram {
        format!("{agent}_bot")
    } else {
        agent.to_string()
    }
}

/// `telegram.{agent}_bot` slot for an existing agent, if `telegram_alias`
/// matches that pattern.
fn dedicated_slot_alias_of<'a>(config: &'a Config, telegram_alias: &'a str) -> Option<&'a str> {
    telegram_alias
        .strip_suffix("_bot")
        .filter(|agent| config.agents.contains_key(*agent))
}

/// Telegram channel where `/agents` bind / «use as default» run (the operator).
///
/// Prefers a channel alias that is **not** also an agent name (classic `tg`)
/// and is not a `{agent}_bot` dedicated slot. If every telegram alias collides
/// with an agent (`telegram.1` owned by agent `1`), picks the first enabled
/// alias in sorted order so a lone self-named channel stays the operator
/// instead of being treated as a dedicated bot.
#[must_use]
pub fn operator_telegram_alias(config: &Config) -> Option<String> {
    let mut non_agent: Vec<(String, bool)> = config
        .channels
        .telegram
        .iter()
        .filter(|(alias, _)| {
            !config.agents.contains_key(*alias) && dedicated_slot_alias_of(config, alias).is_none()
        })
        .map(|(alias, ch)| (alias.clone(), ch.enabled))
        .collect();
    non_agent.sort_by(|a, b| a.0.cmp(&b.0));
    if let Some(alias) = non_agent
        .iter()
        .find(|(_, enabled)| *enabled)
        .or(non_agent.first())
        .map(|(k, _)| k.clone())
    {
        return Some(alias);
    }

    let mut named: Vec<(String, bool)> = config
        .channels
        .telegram
        .iter()
        .filter(|(alias, _)| dedicated_slot_alias_of(config, alias).is_none())
        .map(|(alias, ch)| (alias.clone(), ch.enabled))
        .collect();
    named.sort_by(|a, b| a.0.cmp(&b.0));
    named
        .iter()
        .find(|(_, enabled)| *enabled)
        .or(named.first())
        .map(|(k, _)| k.clone())
}

/// True when `telegram_alias` is an extra per-agent bot, not the operator.
///
/// A single telegram channel is always the operator, even when its alias
/// matches the agent (`telegram.1` / agent `1`) — otherwise `/agents` hides
/// bind/default. `{agent}_bot` slots created to avoid that collision are
/// dedicated.
#[must_use]
pub fn is_dedicated_telegram_channel(config: &Config, telegram_alias: &str) -> bool {
    let Some(op) = operator_telegram_alias(config) else {
        return false;
    };
    if op == telegram_alias {
        return false;
    }
    config
        .agent_for_channel(&format!("telegram.{telegram_alias}"))
        .is_some()
}

/// Token of the agent's dedicated Telegram channel, if bound.
#[must_use]
pub fn dedicated_telegram_token(config: &Config, agent: &str, operator_tg: &str) -> Option<String> {
    let alias = dedicated_telegram_alias(config, agent, operator_tg)?;
    let token = config.channels.telegram.get(&alias)?.bot_token.clone();
    if token.is_empty() { None } else { Some(token) }
}

fn persist_agent_channels(config: &mut Config, alias: &str, refs: &[String]) -> Result<()> {
    let path = format!("agents.{alias}.channels");
    let json = serde_json::to_string(refs).unwrap_or_else(|_| "[]".to_string());
    config
        .set_prop_persistent(&path, &json)
        .with_context(|| format!("failed to update {path}"))
}

// ── Per-agent MCP grant (source of truth: agents.<alias>.mcp_bundles) ──────

/// One configured MCP server plus whether `agent_alias` currently holds a grant.
///
/// OAuth tokens live in `mcp-oauth.json` (host-wide, not per-agent). `granted`
/// is resolved from `Config::mcp_servers_for_agent` — never cached.
#[derive(Debug, Clone, Serialize)]
pub struct McpServerRow {
    pub name: String,
    pub transport: String,
    pub url: Option<String>,
    pub granted: bool,
    /// HTTP/SSE servers can use OAuth; stdio never does.
    pub oauth: bool,
    pub signed_in: bool,
    /// Builtin that needs an env/header secret from the Mini App.
    pub needs_secret: bool,
    pub has_secret: bool,
    /// Operator-facing URL that mints the secret (no token in the link).
    pub login_hint_url: Option<String>,
    /// Telegram Mini App URL filled by the channel layer (ops leaves this None).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret_miniapp_url: Option<String>,
    /// A bundle references this name but nothing resolves it — no catalog entry
    /// and no `[[mcp.servers]]` row. The grant silently drops it (fail closed),
    /// so the card must say so instead of showing an empty list.
    pub unresolved: bool,
    /// Stdio launch prerequisites are present (PATH binary, or `uv` + `git`).
    /// `false` means the spawn would fail; the card surfaces it before the
    /// operator waits on a broken tool call.
    pub spawn_ready: bool,
    /// Git rev this server would actually launch at (short SHA). Only
    /// populated for the `aiworkers` builtin today — see
    /// `neuro_tools::mcp_spawn::effective_aiworkers_rev`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    /// Latest upstream rev (short SHA), best-effort via a cached GitHub
    /// lookup. `None` when unknown (fetch failed, or not a git-pinned
    /// builtin) — never treated as "no update available".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
}

/// Snapshot MCP servers (catalog ∪ configured ∪ bundle-referenced) and this
/// agent's grant. `signed_in` reads the OAuth token store; the rest is derived
/// from live `Config`.
///
/// A name that an agent bundle references but nothing resolves (no catalog
/// entry, no `[[mcp.servers]]` row) is included with `unresolved: true` rather
/// than dropped. The grant itself still fails closed — the row exists so the
/// operator can see *why* the server is missing instead of facing an empty card.
pub async fn mcp_server_rows(config: &Config, agent_alias: &str) -> Vec<McpServerRow> {
    use neuro_config::schema::McpTransport;
    let granted: std::collections::HashSet<String> = config
        .mcp_servers_for_agent(agent_alias)
        .into_iter()
        .map(|s| s.name)
        .collect();
    let store = neuro_tools::mcp_oauth::McpOAuthStore::from_config(config);
    let mut names = config.listed_mcp_server_names();
    // Bundle-referenced names that resolve to nothing are appended so the card
    // can report them. `listed_mcp_server_names` only knows catalog + overlay.
    if let Some(agent) = config.resolved_agent_config(agent_alias) {
        for alias in &agent.mcp_bundles {
            let Some(bundle) = config.mcp_bundles.get(alias) else {
                continue;
            };
            for raw in &bundle.servers {
                let canonical = neuro_config::builtin_mcp::canonical_mcp_name(raw);
                if config.effective_mcp_server(&canonical).is_none()
                    && !names.iter().any(|n| n == &canonical)
                {
                    names.push(canonical);
                }
            }
        }
    }
    let mut rows = Vec::with_capacity(names.len());
    for name in names {
        let Some(server) = config.effective_mcp_server(&name) else {
            // Referenced by a bundle, resolvable by nothing: report it.
            rows.push(McpServerRow {
                name,
                transport: "—".to_string(),
                url: None,
                granted: false,
                oauth: false,
                signed_in: false,
                needs_secret: false,
                has_secret: false,
                login_hint_url: None,
                secret_miniapp_url: None,
                unresolved: true,
                spawn_ready: false,
                installed_version: None,
                latest_version: None,
            });
            continue;
        };
        let builtin = neuro_config::builtin_mcp::builtin_by_name(&server.name);
        let oauth = matches!(server.transport, McpTransport::Http | McpTransport::Sse)
            && builtin
                .map(|b| b.auth == neuro_config::builtin_mcp::BuiltinMcpAuth::Oauth)
                .unwrap_or(true);
        let signed_in = if oauth {
            store.has_tokens(&server.name).await
        } else {
            false
        };
        let needs_secret = builtin
            .map(|b| b.auth == neuro_config::builtin_mcp::BuiltinMcpAuth::Env)
            .unwrap_or(false);
        let has_secret = builtin
            .map(|b| b.secrets_filled(&server.env, &server.headers))
            .unwrap_or(true);
        let transport = match server.transport {
            McpTransport::Http => "http",
            McpTransport::Sse => "sse",
            McpTransport::Stdio => "stdio",
        };
        let spawn_ready =
            neuro_tools::mcp_spawn::stdio_spawn_ready_in(&server, Some(&config.data_dir));
        let (installed_version, latest_version) = git_pinned_version_fields(&server).await;
        rows.push(McpServerRow {
            name: server.name.clone(),
            transport: transport.to_string(),
            url: server.url.clone(),
            granted: granted.contains(&server.name),
            oauth,
            signed_in,
            needs_secret,
            has_secret,
            login_hint_url: builtin.and_then(|b| b.login_hint_url.map(str::to_string)),
            secret_miniapp_url: None,
            unresolved: false,
            spawn_ready,
            installed_version,
            latest_version,
        });
    }
    rows
}

/// `(installed, latest)` short-SHA pair for the `/mcp` card, or `(None,
/// None)` for anything that isn't the git-pinned `aiworkers` builtin. The
/// latest-rev fetch is best-effort: a GitHub/network failure yields `None`
/// rather than failing the whole card.
async fn git_pinned_version_fields(
    server: &neuro_config::schema::McpServerConfig,
) -> (Option<String>, Option<String>) {
    if !neuro_tools::mcp_spawn::is_git_pinned_aiworkers(server) {
        return (None, None);
    }
    let installed = neuro_tools::mcp_spawn::effective_aiworkers_rev(server);
    let installed_short = neuro_tools::mcp_version_check::short_rev(installed).to_string();
    let latest_short = match neuro_tools::mcp_version_check::github_client() {
        Ok(client) => neuro_tools::mcp_version_check::fetch_latest_aiworkers_rev(&client)
            .await
            .ok()
            .map(|rev| neuro_tools::mcp_version_check::short_rev(&rev).to_string()),
        Err(_) => None,
    };
    (Some(installed_short), latest_short)
}

fn persist_agent_mcp_bundles(config: &mut Config, alias: &str, bundles: &[String]) -> Result<()> {
    let path = format!("agents.{alias}.mcp_bundles");
    let json = serde_json::to_string(bundles).unwrap_or_else(|_| "[]".to_string());
    config
        .set_prop_persistent(&path, &json)
        .with_context(|| format!("failed to update {path}"))
}

/// Replace this agent's MCP grant with `granted_servers` (subset of
/// `[mcp.servers].name`).
///
/// Source of truth is `agents.<alias>.mcp_bundles` plus the matching
/// `[mcp_bundles.<alias>]` entry. The UI-managed bundle is named after the
/// agent so a toggle does not invent a parallel `mcp_enabled` flag. Empty
/// `granted_servers` clears the agent's bundle list (omission is not a grant).
pub async fn set_agent_mcp_access(
    config: &mut Config,
    agent_alias: &str,
    granted_servers: &[String],
) -> Result<()> {
    if !config.agents.contains_key(agent_alias) {
        bail!("agent '{agent_alias}' does not exist");
    }
    let known: std::collections::HashSet<String> =
        config.listed_mcp_server_names().into_iter().collect();
    let mut servers: Vec<String> = Vec::new();
    for name in granted_servers {
        let canonical = neuro_config::builtin_mcp::canonical_mcp_name(name.trim());
        if canonical.is_empty() {
            continue;
        }
        if !known.contains(&canonical) {
            bail!("unknown MCP server '{canonical}'");
        }
        if !servers.iter().any(|s| s == &canonical) {
            servers.push(canonical);
        }
    }

    if servers.is_empty() {
        persist_agent_mcp_bundles(config, agent_alias, &[])?;
        config
            .save_dirty()
            .await
            .context("failed to persist MCP grant")?;
        sync_mcp_liveness(config).await;
        return Ok(());
    }

    if !config.mcp_bundles.contains_key(agent_alias)
        && let Err(e) = config.create_map_key("mcp_bundles", agent_alias)
    {
        bail!("failed to create mcp_bundles.{agent_alias}: {e}");
    }
    let servers_json = serde_json::to_string(&servers).unwrap_or_else(|_| "[]".to_string());
    config
        .set_prop_persistent(&format!("mcp_bundles.{agent_alias}.servers"), &servers_json)
        .with_context(|| format!("failed to update mcp_bundles.{agent_alias}.servers"))?;
    persist_agent_mcp_bundles(config, agent_alias, &[agent_alias.to_string()])?;
    config
        .save_dirty()
        .await
        .context("failed to persist MCP grant")?;
    sync_mcp_liveness(config).await;
    Ok(())
}

/// Sleep MCP processes that no agent currently grants. Grants stay on `Config`.
pub async fn sync_mcp_liveness(config: &Config) {
    let Some(sup) = crate::tools::process_supervisor() else {
        return;
    };
    let listed: Vec<_> = config
        .listed_mcp_server_names()
        .into_iter()
        .filter_map(|n| config.effective_mcp_server(&n))
        .collect();
    sup.register(&listed).await;
    sup.sync_with_config(config).await;
}

/// Grant or revoke one MCP server for `agent_alias`. Rebuilds the agent's
/// UI-managed bundle from the current effective grant so a shared bundle
/// cannot keep the server alive after a revoke.
pub async fn set_agent_mcp_server_grant(
    config: &mut Config,
    agent_alias: &str,
    server_name: &str,
    grant: bool,
) -> Result<()> {
    let canonical = neuro_config::builtin_mcp::canonical_mcp_name(server_name.trim());
    if canonical.is_empty() {
        bail!("MCP server name is empty");
    }
    let mut names: Vec<String> = config
        .mcp_servers_for_agent(agent_alias)
        .into_iter()
        .map(|s| s.name)
        .collect();
    if grant {
        if !names.iter().any(|n| n == &canonical) {
            names.push(canonical);
        }
    } else {
        names.retain(|n| n != &canonical);
    }
    set_agent_mcp_access(config, agent_alias, &names).await
}

/// Grant every configured MCP server, or clear the agent's MCP access.
pub async fn set_agent_mcp_enabled(
    config: &mut Config,
    agent_alias: &str,
    enabled: bool,
) -> Result<()> {
    if enabled {
        let names: Vec<String> = config.listed_mcp_server_names();
        set_agent_mcp_access(config, agent_alias, &names).await
    } else {
        set_agent_mcp_access(config, agent_alias, &[]).await
    }
}

/// Resolve a catalog or configured MCP name without copying launch defs into TOML.
///
/// Source of truth for builtins is [`neuro_config::builtin_mcp`]. Existing
/// `[[mcp.servers]]` rows are left as-is. A name that is neither a catalog ID
/// nor an existing row is rejected — Neuro never invents a server row.
pub async fn ensure_mcp_server(config: &mut Config, name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("MCP server name is empty");
    }
    if let Some(existing) = config
        .mcp
        .servers
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(trimmed))
    {
        return Ok(existing.name.clone());
    }
    if let Some(builtin) = neuro_config::builtin_mcp::builtin_by_name(trimmed) {
        if !config.mcp.enabled {
            config
                .set_prop_persistent("mcp.enabled", "true")
                .context("failed to enable mcp.enabled")?;
            config
                .save_dirty()
                .await
                .context("failed to persist mcp.enabled")?;
        }
        return Ok(builtin.name.to_string());
    }
    let hosted = neuro_config::builtin_mcp::BUILTIN_MCP
        .iter()
        .map(|h| h.name)
        .collect::<Vec<_>>()
        .join(", ");
    let known = config
        .mcp
        .servers
        .iter()
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if known.is_empty() {
        bail!("unknown MCP server '{trimmed}'. Built-in: {hosted}");
    }
    bail!("unknown MCP server '{trimmed}'. Known: {known}. Built-in: {hosted}");
}

/// Result of [`update_mcp_server`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpUpdateOutcome {
    /// The configured rev already matches upstream HEAD. Carries the short
    /// SHA for the status message.
    AlreadyCurrent { rev: String },
    /// The pin was advanced. Short SHAs for the status message.
    Updated { from: String, to: String },
}

/// Advance a git-pinned builtin MCP server (currently only `aiworkers`) to
/// upstream's latest commit and force a reconnect.
///
/// The fetch here is **not** best-effort: unlike the `/mcp` card (which
/// degrades to "unknown latest version" on failure), this is an explicit,
/// operator-initiated action — a GitHub/network failure should be reported,
/// not silently no-op.
pub async fn update_mcp_server(config: &mut Config, name: &str) -> Result<McpUpdateOutcome> {
    let canonical = neuro_config::builtin_mcp::canonical_mcp_name(name.trim());
    if canonical.is_empty() {
        bail!("MCP server name is empty");
    }
    let effective = config
        .effective_mcp_server(&canonical)
        .with_context(|| format!("unknown MCP server '{canonical}'"))?;
    if !neuro_tools::mcp_spawn::is_git_pinned_aiworkers(&effective) {
        bail!("no update mechanism configured for MCP server '{canonical}'");
    }

    let client = neuro_tools::mcp_version_check::github_client()?;
    let latest = neuro_tools::mcp_version_check::fetch_latest_aiworkers_rev(&client)
        .await
        .context("failed to check the latest aiworkers-mcp revision on GitHub")?;
    let current = neuro_tools::mcp_spawn::effective_aiworkers_rev(&effective).to_string();

    if current == latest {
        return Ok(McpUpdateOutcome::AlreadyCurrent {
            rev: neuro_tools::mcp_version_check::short_rev(&current).to_string(),
        });
    }

    if !config.mcp.servers.iter().any(|s| s.name == canonical) {
        if let Err(e) = config.create_map_key("mcp.servers", &canonical) {
            bail!("failed to create mcp.servers.{canonical}: {e}");
        }
        config.mark_dirty(&format!("mcp.servers.{canonical}"));
    }
    let path = format!("mcp.servers.{canonical}.pinned_rev");
    config
        .set_prop_persistent(&path, &latest)
        .with_context(|| format!("failed to update {path}"))?;
    config
        .save_dirty()
        .await
        .context("failed to persist the updated MCP pin")?;

    sync_mcp_liveness(config).await;
    if let Some(sup) = crate::tools::process_supervisor() {
        sup.sleep_now(&canonical).await;
    }

    Ok(McpUpdateOutcome::Updated {
        from: neuro_tools::mcp_version_check::short_rev(&current).to_string(),
        to: neuro_tools::mcp_version_check::short_rev(&latest).to_string(),
    })
}

/// Ensure the server exists (catalog name or configured row), grant it to
/// `agent_alias` when given, then start OAuth. This is `/mcp <name>` for an
/// HTTP/SSE server.
pub async fn connect_mcp_oauth(
    config: &mut Config,
    agent_alias: Option<&str>,
    name: &str,
) -> Result<neuro_tools::mcp_oauth::McpLoginStart> {
    let canonical = ensure_mcp_server(config, name).await?;
    if let Some(alias) = agent_alias.map(str::trim).filter(|s| !s.is_empty()) {
        set_agent_mcp_server_grant(config, alias, &canonical, true).await?;
    }
    neuro_tools::mcp_oauth::start_login(config, &canonical).await
}

/// Bind a dedicated Telegram bot to `agent_alias` without moving the operator
/// channel. Creates `channels.telegram.<agent>`, or `channels.telegram.<agent>_bot`
/// when that alias is already the operator. Copies inbound peers from the
/// operator group so the operator can talk to the new bot immediately.
pub async fn bind_dedicated_telegram(
    config: &mut Config,
    agent_alias: &str,
    operator_telegram: &str,
    bot_token: &str,
) -> Result<String> {
    if !config.agents.contains_key(agent_alias) {
        bail!("agent '{agent_alias}' does not exist");
    }
    let token = bot_token.trim();
    if token.is_empty() {
        bail!("bot token is required");
    }
    if let Some(existing) = dedicated_telegram_alias(config, agent_alias, operator_telegram) {
        bail!("agent '{agent_alias}' already has dedicated telegram.{existing}");
    }

    let tg_alias = dedicated_bind_slot(agent_alias, operator_telegram);
    if let Err(e) = neuro_config::helpers::validate_alias_key(&tg_alias) {
        bail!("cannot bind: invalid telegram slot '{tg_alias}': {e}");
    }
    if config
        .channels
        .telegram
        .get(&tg_alias)
        .is_some_and(|existing| existing.enabled)
    {
        if let Some(owner) = config.agent_for_channel(&format!("telegram.{tg_alias}"))
            && owner != agent_alias
        {
            bail!("telegram.{tg_alias} is already owned by agent '{owner}'");
        }
    } else if !config.channels.telegram.contains_key(&tg_alias) {
        neuro_config::alias_refs::create_map_key_checked(config, "channels.telegram", &tg_alias)
            .map_err(|e| anyhow::Error::msg(e.to_string()))?;
    }

    let template = config
        .channels
        .telegram
        .get(operator_telegram)
        .cloned()
        .unwrap_or_default();
    if let Some(entry) = config.channels.telegram.get_mut(&tg_alias) {
        *entry = neuro_config::schema::TelegramConfig {
            enabled: true,
            bot_token: token.to_string(),
            api_base_url: template.api_base_url,
            stream_mode: template.stream_mode,
            message_format: template.message_format,
            draft_update_interval_ms: template.draft_update_interval_ms,
            interrupt_on_new_message: template.interrupt_on_new_message,
            mention_only: template.mention_only,
            ack_reactions: template.ack_reactions,
            proxy_url: template.proxy_url,
            approval_timeout_secs: template.approval_timeout_secs,
            excluded_tools: template.excluded_tools,
            reply_min_interval_secs: template.reply_min_interval_secs,
            reply_queue_depth_max: template.reply_queue_depth_max,
            echo_voice_transcript: template.echo_voice_transcript,
            bot_ui_language: template.bot_ui_language,
            debounce_ms: template.debounce_ms,
            multi_message_delay_ms: template.multi_message_delay_ms,
            passive_group_context: template.passive_group_context,
            per_user_session: template.per_user_session,
            unauthorized_message: template.unauthorized_message,
        };
    }
    config.mark_dirty(&format!("channels.telegram.{tg_alias}"));

    let mut refs: Vec<String> = config
        .agents
        .get(agent_alias)
        .map(|a| a.channels.iter().map(ToString::to_string).collect())
        .unwrap_or_default();
    let channel_ref = format!("telegram.{tg_alias}");
    if !refs.contains(&channel_ref) {
        refs.push(channel_ref.clone());
        persist_agent_channels(config, agent_alias, &refs)?;
    }

    copy_operator_peer_group(config, operator_telegram, &tg_alias);

    if !config
        .agents
        .get(agent_alias)
        .map(|a| a.enabled)
        .unwrap_or(false)
    {
        config
            .set_prop_persistent(&format!("agents.{agent_alias}.enabled"), "true")
            .with_context(|| format!("failed to enable agent {agent_alias}"))?;
    }

    config
        .save_dirty()
        .await
        .context("failed to persist dedicated telegram bind")?;
    Ok(tg_alias)
}

/// Onboarding: bind a freshly created bot to `agent_alias` as its Telegram
/// channel and authorize `peer` (the human's Telegram id) on it, in one save.
/// Returns the channel alias. The peer lands in the channel's own
/// `peer_groups.telegram_<alias>.external_peers` — never in `operator_peers`,
/// which would grant host shell access.
pub async fn attach_onboard_telegram(
    config: &mut Config,
    agent_alias: &str,
    bot_token: &str,
    peer: Option<&str>,
) -> Result<String> {
    use neuro_config::multi_agent::PeerUsername;

    let tg_alias = bind_dedicated_telegram(config, agent_alias, "", bot_token).await?;
    if let Some(peer) = peer
        .map(|p| p.trim().trim_start_matches('@'))
        .filter(|p| !p.is_empty())
    {
        let group_name = format!("telegram_{tg_alias}");
        if let Some(group) = config.peer_groups.get_mut(&group_name)
            && !group.external_peers.iter().any(|p| p.as_str() == peer)
        {
            group.external_peers.push(PeerUsername::new(peer));
            config.mark_dirty(&format!("peer_groups.{group_name}"));
            config
                .save_dirty()
                .await
                .context("failed to persist authorized telegram peer")?;
        }
    }
    Ok(tg_alias)
}

fn copy_operator_peer_group(config: &mut Config, operator_telegram: &str, tg_alias: &str) {
    use neuro_config::multi_agent::PeerGroupConfig;
    use neuro_config::providers::ChannelRef;

    let src_name = format!("telegram_{operator_telegram}");
    let src = config.peer_groups.get(&src_name).cloned();
    let group_name = format!("telegram_{tg_alias}");
    let channel_ref = ChannelRef::from(format!("telegram.{tg_alias}"));
    let (external_peers, operator_peers) = src
        .map(|g| (g.external_peers, g.operator_peers))
        .unwrap_or_default();
    config.peer_groups.insert(
        group_name.clone(),
        PeerGroupConfig {
            channel: channel_ref,
            external_peers,
            operator_peers,
            ..PeerGroupConfig::default()
        },
    );
    config.mark_dirty(&format!("peer_groups.{group_name}"));
}

/// Drop dedicated-channel ownership and disable the telegram instance. The
/// token stays in config so a later re-bind can reuse the slot.
pub async fn unbind_dedicated_telegram(
    config: &mut Config,
    agent_alias: &str,
    operator_telegram: &str,
) -> Result<String> {
    let Some(tg_alias) = dedicated_telegram_alias(config, agent_alias, operator_telegram) else {
        bail!("agent '{agent_alias}' has no dedicated telegram bot");
    };
    let channel_ref = format!("telegram.{tg_alias}");
    let refs: Vec<String> = config
        .agents
        .get(agent_alias)
        .map(|a| {
            a.channels
                .iter()
                .map(ToString::to_string)
                .filter(|r| r != &channel_ref)
                .collect()
        })
        .unwrap_or_default();
    persist_agent_channels(config, agent_alias, &refs)?;

    config
        .set_prop_persistent(&format!("channels.telegram.{tg_alias}.enabled"), "false")
        .with_context(|| format!("failed to disable telegram.{tg_alias}"))?;

    config
        .save_dirty()
        .await
        .context("failed to persist dedicated telegram unbind")?;
    Ok(tg_alias)
}

/// Replace the dedicated bot token after `replaceManagedBotToken`.
pub async fn set_dedicated_telegram_token(
    config: &mut Config,
    agent_alias: &str,
    operator_telegram: &str,
    bot_token: &str,
) -> Result<String> {
    let Some(tg_alias) = dedicated_telegram_alias(config, agent_alias, operator_telegram) else {
        bail!("agent '{agent_alias}' has no dedicated telegram bot");
    };
    let token = bot_token.trim();
    if token.is_empty() {
        bail!("bot token is required");
    }
    config
        .set_prop_persistent(&format!("channels.telegram.{tg_alias}.bot_token"), token)
        .with_context(|| format!("failed to update telegram.{tg_alias}.bot_token"))?;
    config
        .save_dirty()
        .await
        .context("failed to persist rotated telegram token")?;
    Ok(tg_alias)
}

/// Per-agent bot profile, sourced from files in the agent workspace. These are
/// the single source of truth mirrored to Telegram via the Bot API on
/// activation and profile edits.
pub const AGENT_NAME_FILE: &str = "NAME.txt";
pub const AGENT_DESCRIPTION_FILE: &str = "DESCRIPTION.txt";
pub const AGENT_SHORT_DESCRIPTION_FILE: &str = "SHORT.txt";
const AGENT_AVATAR_EXTS: &[&str] = &["jpg", "jpeg", "png", "mp4"];

/// Bot profile resolved from an agent's workspace files.
#[derive(Debug, Clone, Default)]
pub struct AgentProfile {
    /// Bot display name (`NAME.txt`); falls back to the agent alias when absent.
    pub name: Option<String>,
    pub description: Option<String>,
    pub short_description: Option<String>,
    pub avatar_path: Option<PathBuf>,
}

fn agent_workspace(config: &Config, alias: &str) -> PathBuf {
    config.agent_workspace_dir(alias)
}

/// Read the bot profile (description / short description / avatar) for `alias`
/// from its workspace. Missing files yield `None` fields.
pub fn agent_profile(config: &Config, alias: &str) -> AgentProfile {
    let dir = agent_workspace(config, alias);
    let read = |name: &str| -> Option<String> {
        std::fs::read_to_string(dir.join(name))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    AgentProfile {
        name: read(AGENT_NAME_FILE),
        description: read(AGENT_DESCRIPTION_FILE),
        short_description: read(AGENT_SHORT_DESCRIPTION_FILE),
        avatar_path: agent_avatar_path(config, alias),
    }
}

/// Resolve the bot display name for `alias`: the `NAME.txt` override if present,
/// otherwise the agent alias itself.
pub fn agent_display_name(config: &Config, alias: &str) -> String {
    agent_profile(config, alias)
        .name
        .unwrap_or_else(|| alias.to_string())
}

/// Locate an existing `avatar.<ext>` in the agent workspace, if any.
pub fn agent_avatar_path(config: &Config, alias: &str) -> Option<PathBuf> {
    let dir = agent_workspace(config, alias);
    AGENT_AVATAR_EXTS
        .iter()
        .map(|ext| dir.join(format!("avatar.{ext}")))
        .find(|p| p.exists())
}

/// Persist a text profile file (`DESCRIPTION.txt` / `SHORT.txt`) in the agent
/// workspace, creating the workspace directory if needed.
pub fn write_agent_profile_text(
    config: &Config,
    alias: &str,
    file_name: &str,
    text: &str,
) -> Result<()> {
    let dir = agent_workspace(config, alias);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create workspace {}", dir.display()))?;
    std::fs::write(dir.join(file_name), text.trim())
        .with_context(|| format!("failed to write {file_name}"))?;
    Ok(())
}

/// Persist an avatar file in the agent workspace, replacing any previous
/// `avatar.*`. Returns the written path.
pub fn write_agent_avatar(
    config: &Config,
    alias: &str,
    bytes: &[u8],
    ext: &str,
) -> Result<PathBuf> {
    let dir = agent_workspace(config, alias);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create workspace {}", dir.display()))?;
    for existing in AGENT_AVATAR_EXTS {
        let p = dir.join(format!("avatar.{existing}"));
        if p.exists() {
            let _ = std::fs::remove_file(&p);
        }
    }
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    let ext = if AGENT_AVATAR_EXTS.contains(&ext.as_str()) {
        ext
    } else {
        "jpg".to_string()
    };
    let path = dir.join(format!("avatar.{ext}"));
    std::fs::write(&path, bytes).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(path)
}

/// Remove any avatar file in the agent workspace.
pub fn remove_agent_avatar(config: &Config, alias: &str) -> Result<()> {
    let dir = agent_workspace(config, alias);
    for ext in AGENT_AVATAR_EXTS {
        let p = dir.join(format!("avatar.{ext}"));
        if p.exists() {
            std::fs::remove_file(&p)
                .with_context(|| format!("failed to remove {}", p.display()))?;
        }
    }
    Ok(())
}

/// Write SOUL.md and AGENTS.md into the new agent's workspace. When a custom
/// text is provided it is used verbatim; otherwise the default personality
/// template (rendered with the agent name) is written so every agent boots
/// with a usable persona.
fn write_agent_personality(
    config: &Config,
    alias: &str,
    soul: Option<&str>,
    agents_md: Option<&str>,
) -> Result<()> {
    use crate::agent::personality_templates::{TemplateContext, render};
    let dir = agent_workspace(config, alias);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create workspace {}", dir.display()))?;

    let ctx = TemplateContext {
        agent: alias.to_string(),
        ..TemplateContext::default()
    };

    let soul_body = match soul {
        Some(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => render("SOUL.md", &ctx).unwrap_or_default(),
    };
    let agents_body = match agents_md {
        Some(text) if !text.trim().is_empty() => text.trim().to_string(),
        _ => render("AGENTS.md", &ctx).unwrap_or_default(),
    };

    if !soul_body.is_empty() {
        std::fs::write(dir.join("SOUL.md"), soul_body).context("failed to write SOUL.md")?;
    }
    if !agents_body.is_empty() {
        std::fs::write(dir.join("AGENTS.md"), agents_body).context("failed to write AGENTS.md")?;
    }
    Ok(())
}

/// Create a new agent (config entry + workspace personality files) without
/// binding any channel — the agent is inactive until selected via
/// [`set_active_agent`], so the shared Telegram token is never re-requested.
///
/// `model_provider` is a dotted ref (`<type>.<alias>`); when `None` the new
/// agent inherits the active agent's provider (or the first configured one).
/// Risk/runtime profile refs are copied from the active agent so validation
/// passes against existing profiles.
pub async fn create_agent(
    config: &mut Config,
    name: &str,
    model_provider: Option<&str>,
    soul: Option<&str>,
    agents_md: Option<&str>,
    telegram_alias: Option<&str>,
) -> Result<String> {
    let display_name = name.trim();
    if display_name.is_empty() {
        bail!("agent name is required");
    }
    // Free-form names ("Маркетолог ИвАнна") become a valid alias automatically.
    let base = if neuro_config::helpers::validate_alias_key(display_name).is_ok() {
        display_name.to_string()
    } else {
        neuro_config::helpers::slugify_alias(display_name)
            .with_context(|| format!("cannot derive an agent id from '{display_name}'"))?
    };
    let mut name_owned = base.clone();
    if base != display_name {
        let mut n = 2;
        while config.agents.contains_key(&name_owned) {
            let suffix = format!("_{n}");
            let mut stem = base.clone();
            stem.truncate(63 - suffix.len());
            name_owned = format!("{}{suffix}", stem.trim_end_matches('_'));
            n += 1;
        }
    } else if config.agents.contains_key(name_owned.as_str()) {
        bail!("agent '{name_owned}' already exists");
    }
    let name = name_owned.as_str();

    let template_alias =
        active_agent_alias(config, telegram_alias).or_else(|| config.agents.keys().next().cloned());
    let (def_provider, def_risk, def_runtime) = template_alias
        .as_ref()
        .and_then(|a| config.agents.get(a))
        .map(|a| {
            (
                a.model_provider.to_string(),
                a.risk_profile.to_string(),
                a.runtime_profile.to_string(),
            )
        })
        .unwrap_or_else(|| (String::new(), "default".into(), "default".into()));

    let provider_ref = model_provider
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .or_else(|| (!def_provider.is_empty()).then(|| def_provider.clone()))
        .or_else(|| {
            available_model_providers(config)
                .first()
                .map(|(r, _)| r.clone())
        })
        .context("no model provider configured; add one first")?;

    neuro_config::alias_refs::create_map_key_checked(config, "agents", name)
        .map_err(|e| anyhow::Error::msg(e.to_string()))?;
    let prefix = format!("agents.{name}");
    config.set_prop_persistent(&format!("{prefix}.model_provider"), &provider_ref)?;
    let risk = if def_risk.is_empty() {
        "default".to_string()
    } else {
        def_risk
    };
    let runtime = if def_runtime.is_empty() {
        "default".to_string()
    } else {
        def_runtime
    };
    config.set_prop_persistent(&format!("{prefix}.risk_profile"), &risk)?;
    config.set_prop_persistent(&format!("{prefix}.runtime_profile"), &runtime)?;

    config
        .save_dirty()
        .await
        .context("failed to persist new agent")?;

    write_agent_personality(config, name, soul, agents_md)?;
    Ok(name.to_string())
}

/// Restart the Neuro daemon service.
///
/// Queues the restart through `systemd-run` so the job lives **outside** this
/// process's control group. A bare `systemctl restart` spawned from inside the
/// unit gets SIGTERM mid-stop (`KillMode=control-group`) and the daemon never
/// comes back — `/restart` then looks like a no-op.
///
/// The scope is probed from disk, not cached: a host running the system-scope
/// install (`/etc/systemd/system/neuro.service`) is driven through the system
/// manager, which needs no session bus and no `--user`.
///
/// `--on-active=1s` gives the caller time to finish sending a reply.
pub fn restart_neuro_async() -> Result<String> {
    enqueue_neuro_restart().context("failed to queue Neuro restart")?;
    Ok("Restarting Neuro daemon…".into())
}

/// `systemd-run` argv that schedules a restart outside the `neuro.service`
/// cgroup. Kept as a table so tests can lock the contract.
///
/// `system_scope` selects between the user manager (needs the session bus) and
/// the system manager (always running).
fn systemd_run_restart_args(system_scope: bool) -> &'static [&'static str] {
    if system_scope {
        &[
            "--no-block",
            "--collect",
            "--quiet",
            "--on-active=1s",
            "--",
            "systemctl",
            "restart",
            "neuro.service",
        ]
    } else {
        &[
            "--user",
            "--no-block",
            "--collect",
            "--quiet",
            "--on-active=1s",
            "--",
            "systemctl",
            "--user",
            "restart",
            "neuro.service",
        ]
    }
}

fn enqueue_neuro_restart() -> Result<()> {
    let system_scope = crate::service::is_system_scope_install();
    match Command::new("systemd-run")
        .args(systemd_run_restart_args(system_scope))
        .output()
    {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!(
                "systemd-run restart failed ({status}): {err}",
                status = out.status,
                err = err.trim()
            );
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // macOS / hosts without systemd-run: best-effort in-process spawn.
            spawn_systemctl_restart_fallback(system_scope);
            Ok(())
        }
        Err(e) => Err(e).context("failed to spawn systemd-run"),
    }
}

fn spawn_systemctl_restart_fallback(system_scope: bool) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        // Never escalate privileges here: the unit is installed either as
        // `systemctl --user` or as a root-owned system unit, and a mismatched
        // scope would look for a unit that does not exist and silently fail.
        let args: &[&str] = if system_scope {
            &["restart", "neuro.service"]
        } else {
            &["--user", "restart", "neuro.service"]
        };
        let _ = Command::new("systemctl").args(args).status();
    });
}

/// Reboot the host (`systemctl reboot`). Requires passwordless sudo for the
/// service user. Spawns after a short delay so the caller can reply first.
pub fn restart_host_async() -> Result<String> {
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(2));
        let _ = Command::new("sudo").args(["systemctl", "reboot"]).status();
    });
    Ok("Rebooting the host…".into())
}

/// Tailscale CGNAT (100.64.0.0/10) or Tailscale ULA IPv6 (fd7a:115c:a1e0::/48).
pub fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 0x40
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// Loopback or Tailscale — allowed sources for `/api/ops/*`.
pub fn is_ops_allowed_ip(ip: IpAddr) -> bool {
    ip.is_loopback() || is_tailscale_ip(ip)
}

// ── Stats / usage reports ─────────────────────────────────────────────

fn human_duration(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3600;
    let mins = (secs % 3600) / 60;
    let s = secs % 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {s}s")
    } else {
        format!("{s}s")
    }
}

fn format_usd(v: f64) -> String {
    if v < 0.01 && v > 0.0 {
        format!("${v:.4}")
    } else {
        format!("${v:.2}")
    }
}

/// Startup / post-restart report: version, previous session, offline gap.
/// Telegram HTML; the channel sends it with [`crate::telegram_ui::startup_inline_keyboard`].
pub fn format_startup_report(config: &Config, lang: BotUiLanguage) -> String {
    let copy = crate::telegram_ui::startup_copy(lang);
    let lifecycle = crate::cron::read_lifecycle_state(config);
    let prev = crate::cron::read_last_session_stats(config);

    let gap_label = |gap: i64| {
        if gap > 0 {
            human_duration(u64::try_from(gap).unwrap_or(0))
        } else {
            "—".into()
        }
    };
    let offline = match (&lifecycle, &prev) {
        (Some(life), Some(prev)) => gap_label(life.last_start_epoch - prev.stopped_at_epoch),
        (Some(life), None) => life
            .last_stop_epoch
            .map(|stop| gap_label(life.last_start_epoch - stop))
            .unwrap_or_else(|| copy.unknown.into()),
        _ => copy.unknown.into(),
    };

    let mut out = format!(
        "🟢 <b>{}</b> <code>v{}</code>\n\n⏱ {}: <code>{offline}</code>",
        copy.title,
        env!("CARGO_PKG_VERSION"),
        copy.offline,
    );
    if let Some(prev) = prev {
        out.push_str(&format!(
            "\n🕐 {}: <code>{}</code>\n\
             💬 {}: <code>{}</code>\n\
             🔢 {}: <code>{}</code>",
            copy.last_session,
            human_duration(prev.uptime_secs),
            copy.requests,
            prev.llm_requests,
            copy.tokens,
            compact_count(prev.total_tokens),
        ));
    } else {
        out.push_str(&format!("\n{}", copy.no_previous));
    }
    out
}

/// Live `/stat` card for the current daemon lifetime.
pub fn format_stat_report(config: &Config) -> String {
    format_stat_report_with_language(config, BotUiLanguage::En)
}

fn format_stat_report_with_language(config: &Config, lang: BotUiLanguage) -> String {
    let labels = crate::telegram_ui::stat_field_labels(lang);
    let lifecycle = crate::cron::read_lifecycle_state(config);
    let uptime = lifecycle
        .as_ref()
        .map(|l| {
            let now = chrono::Utc::now().timestamp();
            human_duration(u64::try_from((now - l.last_start_epoch).max(0)).unwrap_or(0))
        })
        .unwrap_or_else(|| "—".into());

    let (requests, tokens, session_cost, daily_cost, monthly_cost) = cost_rollups(config);

    format!(
        "{}\n\n\
         ⏱ {}: <code>{uptime}</code>\n\
         💬 {}: <code>{requests}</code>\n\
         🔢 {}: <code>{tokens}</code>\n\
         💵 {}: <code>{}</code>\n\
         📅 {}: <code>{}</code>\n\
         🗓 {}: <code>{}</code>",
        crate::telegram_ui::stat_report_header(lang),
        labels.uptime,
        labels.requests,
        labels.tokens,
        labels.session,
        format_usd(session_cost),
        labels.today,
        format_usd(daily_cost),
        labels.month,
        format_usd(monthly_cost),
    )
}

/// Telegram `/stat` — one compact card: key balance, usage, bot memory (localized).
pub async fn format_telegram_stat_report(config: &Config, lang: BotUiLanguage) -> String {
    let labels = crate::telegram_ui::stat_field_labels(lang);
    let remote = fetch_knopka_stat(config).await;

    let mut out = String::from(crate::telegram_ui::stat_report_header(lang));
    out.push_str("\n\n");

    match &remote {
        Ok(r) => {
            out.push_str(&format_stat_balance(r.key.as_ref(), &labels));
            out.push_str("\n\n");
            out.push_str(&format_stat_period(labels.today, &r.day));
            out.push_str("\n\n");
            out.push_str(&format_stat_period(labels.month, &r.month));
        }
        Err(e) => {
            out.push_str(&format!(
                "⚠️ {}: <code>{}</code>",
                labels.knopka_err_prefix,
                html_escape(&e.to_string())
            ));
        }
    }

    out.push_str("\n\n");
    out.push_str(&format_stat_bot(config, &labels));
    out
}

/// Inline keyboard under the `/stat` card: top up + refresh in place.
pub fn stat_inline_keyboard(lang: BotUiLanguage) -> serde_json::Value {
    let labels = crate::telegram_ui::stat_field_labels(lang);
    serde_json::json!({
        "inline_keyboard": [[
            { "text": labels.btn_topup, "url": crate::aiworkers_onboard::MINI_APP_URL },
            { "text": labels.btn_refresh, "callback_data": "stat:refresh" },
        ]]
    })
}

/// Everything the remote half of `/stat` needs, fetched concurrently.
struct KnopkaStat {
    day: serde_json::Value,
    month: serde_json::Value,
    /// `None` when the key profile is unavailable — usage is still shown.
    key: Option<crate::aiworkers_onboard::KeyProfile>,
}

fn knopka_base_url(config: &Config) -> String {
    config
        .providers
        .models
        .iter_entries()
        .find(|(family, _, _)| *family == "aiworkers")
        .map(|(_, _, base)| base)
        .and_then(|entry| entry.uri.clone())
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "https://api.knopka.click/v1".to_string())
        .trim_end_matches('/')
        .to_string()
}

/// Day usage, month usage and key profile in parallel — latency is the slowest
/// single call rather than their sum. The key profile is best-effort.
async fn fetch_knopka_stat(config: &Config) -> Result<KnopkaStat> {
    let api_key = provider_family_api_key(config, "aiworkers")?;
    let base = knopka_base_url(config);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()?;

    let day_url = format!("{base}/usage?period=day");
    let month_url = format!("{base}/usage?period=month");
    let (day, month, key) = tokio::join!(
        knopka_get_usage_json(&client, &day_url, &api_key),
        knopka_get_usage_json(&client, &month_url, &api_key),
        crate::aiworkers_onboard::key_profile(&api_key),
    );
    Ok(KnopkaStat {
        day: day.with_context(|| format!("knopka GET {day_url}"))?,
        month: month.with_context(|| format!("knopka GET {month_url}"))?,
        key: key.ok(),
    })
}

/// `1234` → `1.2K`, `3_225_036` → `3.2M`.
fn compact_count(n: u64) -> String {
    let f = n as f64;
    if n >= 1_000_000_000 {
        format!("{:.1}B", f / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.1}M", f / 1e6)
    } else if n >= 10_000 {
        format!("{:.0}K", f / 1e3)
    } else if n >= 1_000 {
        format!("{:.1}K", f / 1e3)
    } else {
        n.to_string()
    }
}

fn human_bytes(b: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let f = b as f64;
    if f >= 1024.0 * MB {
        format!("{:.1} GB", f / (1024.0 * MB))
    } else {
        format!("{:.0} MB", f / MB)
    }
}

/// `▓▓▓▓░░░░░░` for a 0..=1 fraction.
fn bar(fraction: f64) -> String {
    const CELLS: usize = 10;
    let filled = ((fraction.clamp(0.0, 1.0) * CELLS as f64).round() as usize).min(CELLS);
    format!("{}{}", "▓".repeat(filled), "░".repeat(CELLS - filled))
}

fn format_stat_balance(
    key: Option<&crate::aiworkers_onboard::KeyProfile>,
    labels: &crate::telegram_ui::StatFieldLabels,
) -> String {
    let mut lines = vec![format!("💰 <b>{}</b>", labels.balance)];
    let Some(k) = key else {
        lines.push(format!("<i>{}</i>", labels.balance_unknown));
        return lines.join("\n");
    };
    match (k.max_budget, k.spend) {
        (Some(max), spend) if max > 0.0 => {
            let spent = spend.unwrap_or(0.0);
            let left = (max - spent).max(0.0);
            lines.push(format!(
                "{}: <code>{}</code> / {}",
                labels.left,
                format_usd(left),
                format_usd(max)
            ));
            lines.push(format!(
                "<code>{}</code> {:.0}%",
                bar(left / max),
                left / max * 100.0
            ));
        }
        (_, Some(spent)) => {
            lines.push(format!(
                "{}: <code>{}</code> ({})",
                labels.spent,
                format_usd(spent),
                labels.no_limit
            ));
        }
        _ => lines.push(format!("<i>{}</i>", labels.no_limit)),
    }
    if let Some(exp) = &k.expires {
        lines.push(format!(
            "{}: <code>{}</code>",
            labels.expires,
            crate::aiworkers_onboard::expiry_date(exp)
        ));
    }
    lines.join("\n")
}

fn format_stat_period(title: &str, v: &serde_json::Value) -> String {
    let num = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
    let cost = v.get("cost_usd").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let mut lines = vec![format!(
        "📈 <b>{title}</b> · <code>{}</code> · <code>{}</code> tok · <code>{}</code>",
        compact_count(num("requests")),
        compact_count(num("total_tokens")),
        format_usd(cost),
    )];
    if let Some(models) = v.get("by_model").and_then(|x| x.as_array()) {
        for m in models
            .iter()
            .filter(|m| {
                m.get("model")
                    .and_then(|x| x.as_str())
                    .is_some_and(|n| !n.is_empty())
                    && m.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(0) > 0
            })
            .take(3)
        {
            let name = m.get("model").and_then(|x| x.as_str()).unwrap_or("?");
            let short = name.rsplit('/').next().unwrap_or(name);
            lines.push(format!(
                "  · {}: {} tok, {}",
                html_escape(short),
                compact_count(m.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(0)),
                format_usd(m.get("cost_usd").and_then(|x| x.as_f64()).unwrap_or(0.0)),
            ));
        }
    }
    lines.join("\n")
}

/// Uptime, session counters and memory of the bot process / host.
fn format_stat_bot(config: &Config, labels: &crate::telegram_ui::StatFieldLabels) -> String {
    let uptime = crate::cron::read_lifecycle_state(config)
        .map(|l| {
            let now = chrono::Utc::now().timestamp();
            human_duration(u64::try_from((now - l.last_start_epoch).max(0)).unwrap_or(0))
        })
        .unwrap_or_else(|| "—".into());
    let (requests, tokens, session_cost, _, _) = cost_rollups(config);
    let mut lines = vec![
        format!("🤖 <b>{}</b>", labels.bot),
        format!(
            "⏱ {}: <code>{uptime}</code> · 💬 <code>{requests}</code> · 🔢 <code>{}</code> · <code>{}</code>",
            labels.uptime,
            compact_count(tokens),
            format_usd(session_cost),
        ),
    ];
    let ps = crate::process_stats::sample();
    if ps.rss_bytes > 0 {
        let mut mem = format!(
            "🧠 {}: <code>{}</code>",
            labels.memory,
            human_bytes(ps.rss_bytes)
        );
        if ps.system_ram_total_bytes > 0 {
            mem.push_str(&format!(
                " / {} ({:.1}%)",
                human_bytes(ps.system_ram_total_bytes),
                ps.rss_bytes as f64 / ps.system_ram_total_bytes as f64 * 100.0
            ));
        }
        lines.push(mem);
    }
    lines.join("\n")
}

/// `/usage` card — local ledger plus optional Knopka billing snapshot.
pub async fn format_usage_report(config: &Config) -> String {
    let (requests, tokens, session_cost, daily_cost, monthly_cost) = cost_rollups(config);

    let mut out = format!(
        "💳 <b>Usage</b>\n\n\
         <b>Local ledger</b>\n\
         • requests (session): <code>{requests}</code>\n\
         • tokens (session): <code>{tokens}</code>\n\
         • session: <code>{}</code>\n\
         • today: <code>{}</code>\n\
         • month: <code>{}</code>\n",
        format_usd(session_cost),
        format_usd(daily_cost),
        format_usd(monthly_cost),
    );

    match fetch_knopka_usage(config).await {
        Ok(Some(remote)) => {
            out.push_str("\n<b>Knopka (api.knopka.click)</b>\n");
            out.push_str(&remote);
        }
        Ok(None) => {
            out.push_str("\n<i>Knopka /v1/usage returned 404 — local ledger only.</i>");
        }
        Err(e) => {
            out.push_str(&format!(
                "\n⚠️ Knopka usage: <code>{}</code>",
                html_escape(&e.to_string())
            ));
        }
    }

    out
}

fn cost_rollups(config: &Config) -> (u64, u64, f64, f64, f64) {
    let Some(tracker) =
        crate::cost::CostTracker::get_or_init_global(config.cost.clone(), &config.data_dir)
    else {
        return (0, 0, 0.0, 0.0, 0.0);
    };
    match tracker.get_summary() {
        Ok(s) => (
            s.request_count as u64,
            s.total_tokens,
            s.session_cost_usd,
            s.daily_cost_usd,
            s.monthly_cost_usd,
        ),
        Err(_) => (0, 0, 0.0, 0.0, 0.0),
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Resolve provider API key to plaintext (handles `enc2:` at rest).
fn resolve_provider_api_key(config: &Config, raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("aiworkers api_key is empty");
    }
    if !neuro_config::secrets::SecretStore::is_encrypted(raw) {
        return Ok(raw.to_string());
    }
    let neuro_dir = config
        .config_path
        .parent()
        .context("config_path has no parent")?;
    let store = neuro_config::secrets::SecretStore::new(neuro_dir, config.secrets.encrypt);
    store
        .decrypt(raw)
        .context("failed to decrypt aiworkers api_key")
}

/// Fetch usage from Knopka `GET /v1/usage` (day + month).
async fn fetch_knopka_usage(config: &Config) -> Result<Option<String>> {
    let api_key = provider_family_api_key(config, "aiworkers")?;

    let base = knopka_base_url(config);

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;

    let mut sections = Vec::new();
    for period in ["day", "month"] {
        let url = format!("{base}/usage?period={period}");
        let v = knopka_get_usage_json(&client, &url, &api_key)
            .await
            .with_context(|| format!("knopka GET {url}"))?;
        sections.push(format_knopka_period(period, &v));
    }
    Ok(Some(sections.join("\n\n")))
}

/// GET usage JSON with retries — Caddy intermittently returns 404 for `/v1/usage`.
async fn knopka_get_usage_json(
    client: &reqwest::Client,
    url: &str,
    api_key: &str,
) -> Result<serde_json::Value> {
    let mut last_status = reqwest::StatusCode::INTERNAL_SERVER_ERROR;
    let mut last_body = String::new();

    for attempt in 1..=5 {
        let resp = client
            .get(url)
            .bearer_auth(api_key)
            .header("accept", "application/json")
            .send()
            .await
            .with_context(|| format!("attempt {attempt}"))?;

        last_status = resp.status();
        if last_status == reqwest::StatusCode::NOT_FOUND {
            // Flaky route registration behind Caddy — retry.
            last_body = resp.text().await.unwrap_or_default();
            tokio::time::sleep(std::time::Duration::from_millis(150 * attempt)).await;
            continue;
        }
        if last_status == reqwest::StatusCode::UNAUTHORIZED {
            let body = resp.text().await.unwrap_or_default();
            bail!("unauthorized (check api_key): {body}");
        }
        if !last_status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("HTTP {last_status}: {body}");
        }
        return resp.json().await.context("decode usage JSON");
    }

    bail!("HTTP {last_status} after retries: {last_body}")
}

fn format_knopka_period(label: &str, v: &serde_json::Value) -> String {
    let title = match label {
        "day" => "Today",
        "month" => "Month",
        "all" => "All time",
        other => other,
    };
    let requests = v.get("requests").and_then(|x| x.as_u64()).unwrap_or(0);
    let total_tokens = v.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
    let input_tokens = v.get("input_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
    let output_tokens = v.get("output_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
    let cost = v.get("cost_usd").and_then(|x| x.as_f64()).unwrap_or(0.0);

    let mut lines = vec![
        format!("<b>{title}</b>"),
        format!("• requests: <code>{requests}</code>"),
        format!(
            "• tokens: <code>{total_tokens}</code> (in <code>{input_tokens}</code> / out <code>{output_tokens}</code>)"
        ),
        format!("• cost: <code>{}</code>", format_usd(cost)),
    ];

    if let Some(models) = v.get("by_model").and_then(|x| x.as_array()) {
        for m in models.iter().take(5) {
            let model = m.get("model").and_then(|x| x.as_str()).unwrap_or("?");
            let m_tokens = m.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
            let m_cost = m.get("cost_usd").and_then(|x| x.as_f64()).unwrap_or(0.0);
            lines.push(format!(
                "  · <code>{}</code>: {} tok, {}",
                html_escape(model),
                m_tokens,
                format_usd(m_cost)
            ));
        }
        if models.len() > 5 {
            lines.push(format!("  · … +{} models", models.len() - 5));
        }
    }

    lines.join("\n")
}

/// On Linux, replacing the binary in place (as `neuro update` does) unlinks the
/// original inode. The kernel then reports the still-running process's
/// `/proc/self/exe` — and thus `std::env::current_exe()` — as
/// `"/path/to/neuro (deleted)"`. Spawning that literal path fails with
/// "No such file or directory".
fn strip_deleted_suffix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    match raw.split_once(" (deleted)") {
        Some((head, rest)) if rest.trim().is_empty() => PathBuf::from(head),
        _ => path.to_path_buf(),
    }
}

fn path_has_deleted_marker(path: &Path) -> bool {
    path.to_string_lossy().contains("(deleted)")
}

/// Path to exec for `neuro update` from inside a running daemon.
///
/// On Linux this is `/proc/self/exe`: that symlink stays resolvable even after
/// the on-disk file was unlinked, so `/update` does not fail with
/// `failed to spawn …/neuro (deleted)`.
pub fn resolve_neuro_cli_exe() -> Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        let proc_exe = PathBuf::from("/proc/self/exe");
        if proc_exe.exists() {
            return Ok(proc_exe);
        }
    }
    resolve_neuro_install_path()
}

/// On-disk install path. Never `/proc/self/exe`, never a `" (deleted)"` phantom.
pub fn resolve_neuro_install_path() -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        candidates.push(strip_deleted_suffix(&exe));
    }
    if let Some(arg0) = std::env::args_os().next() {
        let p = PathBuf::from(arg0);
        if p.is_absolute() {
            candidates.push(strip_deleted_suffix(&p));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".cargo/bin/neuro"));
    }
    for candidate in candidates {
        if path_has_deleted_marker(&candidate) {
            continue;
        }
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Ok(PathBuf::from("neuro"))
}

/// NDJSON events from `neuro update --json`. Source of truth is the CLI
/// emitter in `src/commands/update.rs` — this struct deserializes that stream.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum UpdateProgressEvent {
    Checking,
    Available { current: String, latest: String },
    AlreadyCurrent { version: String },
    ForcingReinstall { current: String, latest: String },
    Downloading { current: String, latest: String },
    Installing { latest: String },
    Success { version: String },
    Error { error: String },
}

/// Outcome of a Telegram/ops self-update. Success is **not** claimed from the
/// CLI "updated" line — the caller persists a notice and confirms after restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelfUpdateOutcome {
    AlreadyCurrent { version: String },
    CheckAvailable { current: String, latest: String },
    Applied { from: String, to: String },
    Failed { error: String },
}

/// Pending post-restart announcement. Source of truth for "we just updated and
/// are about to restart" — created here, consumed once after boot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingUpdateNotice {
    pub from: String,
    pub to: String,
    pub chat_id: String,
    pub thread_id: Option<String>,
    pub message_id: i64,
    pub channel_alias: String,
    pub created_at_epoch: i64,
}

const PENDING_UPDATE_NOTICE_MAX_AGE_SECS: i64 = 6 * 60 * 60;

fn pending_update_notice_path(config: &Config) -> PathBuf {
    config
        .data_dir
        .join("state")
        .join("pending-update-notice.json")
}

pub fn save_pending_update_notice(config: &Config, notice: &PendingUpdateNotice) -> Result<()> {
    let path = pending_update_notice_path(config);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(notice)? + "\n")
        .with_context(|| format!("failed to write {}", path.display()))
}

/// Consume the pending update notice if it belongs to `channel_alias`.
/// Stale files (>6h) are dropped so a later unrelated boot does not lie.
pub fn take_pending_update_notice(
    config: &Config,
    channel_alias: &str,
) -> Option<PendingUpdateNotice> {
    let path = pending_update_notice_path(config);
    let raw = std::fs::read_to_string(&path).ok()?;
    let notice: PendingUpdateNotice = match serde_json::from_str(&raw) {
        Ok(n) => n,
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    if notice.channel_alias != channel_alias {
        return None;
    }
    let _ = std::fs::remove_file(&path);
    let age = chrono::Utc::now().timestamp() - notice.created_at_epoch;
    if !(0..=PENDING_UPDATE_NOTICE_MAX_AGE_SECS).contains(&age) {
        return None;
    }
    Some(notice)
}

/// Run `neuro update --json` and stream progress events to `on_event`.
pub async fn run_cli_self_update_with_progress(
    check_only: bool,
    mut on_event: impl FnMut(UpdateProgressEvent) + Send,
) -> SelfUpdateOutcome {
    match run_cli_self_update_with_progress_inner(check_only, &mut on_event).await {
        Ok(outcome) => outcome,
        Err(e) => {
            let event = UpdateProgressEvent::Error {
                error: e.to_string(),
            };
            on_event(event.clone());
            SelfUpdateOutcome::Failed {
                error: e.to_string(),
            }
        }
    }
}

async fn run_cli_self_update_with_progress_inner(
    check_only: bool,
    on_event: &mut impl FnMut(UpdateProgressEvent),
) -> Result<SelfUpdateOutcome> {
    let exe = resolve_neuro_cli_exe()?;
    let mut cmd = tokio::process::Command::new(&exe);
    cmd.arg("update").arg("--json");
    if check_only {
        cmd.arg("--check");
    }
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {}", exe.display()))?;
    let stdout = child.stdout.take().context("neuro update stdout missing")?;
    let stderr = child.stderr.take().context("neuro update stderr missing")?;

    let mut lines = BufReader::new(stdout).lines();
    let stderr_task = neuro_spawn::spawn!(async move {
        let mut err_lines = BufReader::new(stderr).lines();
        let mut buf = String::new();
        while let Ok(Some(line)) = err_lines.next_line().await {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(&line);
        }
        buf
    });

    let mut from = None;
    let mut to = None;
    let mut already_current = None;
    let mut saw_success = false;
    let mut last_error = None;

    while let Some(line) = lines.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let event: UpdateProgressEvent = match serde_json::from_str(line) {
            Ok(ev) => ev,
            Err(_) => continue,
        };
        match &event {
            UpdateProgressEvent::Available { current, latest }
            | UpdateProgressEvent::ForcingReinstall { current, latest }
            | UpdateProgressEvent::Downloading { current, latest } => {
                from = Some(current.clone());
                to = Some(latest.clone());
            }
            UpdateProgressEvent::Installing { latest } => {
                to = Some(latest.clone());
            }
            UpdateProgressEvent::AlreadyCurrent { version } => {
                already_current = Some(version.clone());
            }
            UpdateProgressEvent::Success { version } => {
                to = Some(version.clone());
                saw_success = true;
            }
            UpdateProgressEvent::Error { error } => {
                last_error = Some(error.clone());
            }
            UpdateProgressEvent::Checking => {}
        }
        on_event(event);
    }

    let status = child.wait().await.context("neuro update wait failed")?;
    let stderr_text = stderr_task.await.unwrap_or_default();

    if let Some(version) = already_current {
        return Ok(SelfUpdateOutcome::AlreadyCurrent { version });
    }
    if check_only && let (Some(current), Some(latest)) = (from.clone(), to.clone()) {
        return Ok(SelfUpdateOutcome::CheckAvailable { current, latest });
    }
    if !status.success() || !saw_success {
        let error = last_error
            .or_else(|| {
                let trimmed = stderr_text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            })
            .unwrap_or_else(|| "neuro update failed".to_string());
        return Ok(SelfUpdateOutcome::Failed { error });
    }

    Ok(SelfUpdateOutcome::Applied {
        from: from.unwrap_or_else(|| "unknown".to_string()),
        to: to.unwrap_or_else(|| "unknown".to_string()),
    })
}

/// Run `neuro update` in a child process (reuses the CLI self-update pipeline).
pub async fn run_cli_self_update(check_only: bool) -> Result<String> {
    match run_cli_self_update_with_progress(check_only, |_| {}).await {
        SelfUpdateOutcome::AlreadyCurrent { version } => {
            Ok(format!("Already up to date (v{version})."))
        }
        SelfUpdateOutcome::CheckAvailable { current, latest } => {
            Ok(format!("Update available: v{current} -> v{latest}"))
        }
        SelfUpdateOutcome::Applied { to, .. } => Ok(format!("Successfully updated to v{to}!")),
        SelfUpdateOutcome::Failed { error } => bail!(error),
    }
}

/// Resolve Telegram announce target from peer groups (`telegram.*`).
pub fn telegram_announce_target(config: &Config) -> Option<(String, String)> {
    for group in config.peer_groups.values() {
        let channel = group.channel.to_string();
        if channel.starts_with("telegram.")
            && let Some(peer) = group.external_peers.first()
        {
            return Some((channel, peer.to_string()));
        }
    }
    None
}

/// Default destination for a connect-form API key: Knopka
/// (`api.knopka.click`) under the `aiworkers` family, alias `default`.
pub const DEFAULT_TWA_PROVIDER_FAMILY: &str = "aiworkers";
pub const DEFAULT_TWA_PROVIDER_ALIAS: &str = "default";

/// How long Telegram `initData` stays valid.
pub const TWA_INIT_DATA_MAX_AGE_SECS: i64 = 3600;

/// Connect-key ticket lifetime. Short on purpose: the URL is a capability.
pub const PROVIDER_KEY_TICKET_TTL_SECS: i64 = 15 * 60;

/// Verified Telegram Mini App user (from `initData`, not a cached copy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelegramWebAppUser {
    pub id: String,
    pub username: Option<String>,
    pub telegram_alias: String,
}

/// Public origin of this gateway (http or https).
///
/// Source of truth is `mcp.oauth_public_base_url` — the same origin already
/// used for phone-reachable OAuth. When it is unset, fall back to the gateway's
/// own bind address so the Telegram Mini App forms still open from a phone on
/// a host that never needed the OAuth redirect override.
#[must_use]
pub fn public_https_origin(config: &Config) -> Option<String> {
    if let Some(base) = neuro_tools::mcp_oauth::oauth_public_base(config) {
        return Some(base);
    }
    let host = config.gateway.host.trim();
    if host.is_empty() {
        return None;
    }
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Some(format!("http://{host}:{}", config.gateway.port))
}

/// Mini App URL for connecting a provider API key on `agent`.
///
/// Telegram `web_app` button (inline keyboard Mini App). Auth is a
/// short-lived HMAC ticket bound to `user_id` plus Mini App `initData`.
/// `None` when no public origin, no user id, bot token missing, or the
/// user is not in `peer_groups`.
#[must_use]
pub fn provider_key_connect_url(
    config: &Config,
    agent: &str,
    telegram_alias: &str,
    user_id: &str,
) -> Option<String> {
    if !telegram_webapp_user_allowed(config, telegram_alias, user_id, None) {
        return None;
    }
    let origin = public_https_origin(config)?;
    let ticket = mint_provider_key_ticket(config, telegram_alias, user_id, agent)?;
    let prefix = config.gateway.path_prefix.as_deref().unwrap_or("");
    let family = agent_provider_family(config, agent).unwrap_or(DEFAULT_TWA_PROVIDER_FAMILY);
    Some(format!(
        "{origin}{prefix}/twa/provider-key/{}?tg={}&family={}&t={}",
        percent_encode_query(agent),
        percent_encode_query(telegram_alias),
        percent_encode_query(family),
        percent_encode_query(&ticket),
    ))
}

/// Mini App URL for pasting a builtin MCP env secret (e.g. `AIWORKERS_API_KEY`).
///
/// Falls back to the gateway's own public origin when
/// `mcp.oauth_public_base_url` is unset, so the Mini App button is not lost on
/// a host that never needed the OAuth redirect override.
#[must_use]
pub fn mcp_key_connect_url(
    config: &Config,
    agent: &str,
    server: &str,
    telegram_alias: &str,
    user_id: &str,
) -> Option<String> {
    if !telegram_webapp_user_allowed(config, telegram_alias, user_id, None) {
        return None;
    }
    if !config.agents.contains_key(agent) {
        return None;
    }
    let canonical = neuro_config::builtin_mcp::canonical_mcp_name(server);
    let builtin = neuro_config::builtin_mcp::builtin_by_name(&canonical)?;
    if builtin.auth != neuro_config::builtin_mcp::BuiltinMcpAuth::Env {
        return None;
    }
    let origin = public_https_origin(config)?;
    let ticket = mint_mcp_key_ticket(config, telegram_alias, user_id, agent, &canonical)?;
    let prefix = config.gateway.path_prefix.as_deref().unwrap_or("");
    Some(format!(
        "{origin}{prefix}/twa/mcp-key/{}?agent={}&tg={}&t={}",
        percent_encode_query(&canonical),
        percent_encode_query(agent),
        percent_encode_query(telegram_alias),
        percent_encode_query(&ticket),
    ))
}

/// Mint a time-limited HMAC ticket: `mcp1.{tg}.{uid}.{agent}.{server}.{exp}.{mac}`.
#[must_use]
pub fn mint_mcp_key_ticket(
    config: &Config,
    telegram_alias: &str,
    user_id: &str,
    agent: &str,
    server: &str,
) -> Option<String> {
    if !ticket_part_ok(telegram_alias)
        || !ticket_part_ok(user_id)
        || !ticket_part_ok(agent)
        || !ticket_part_ok(server)
    {
        return None;
    }
    let token = telegram_bot_token(config, telegram_alias)?;
    let exp = unix_now().saturating_add(PROVIDER_KEY_TICKET_TTL_SECS);
    let mac = mcp_key_ticket_mac(&token, telegram_alias, user_id, agent, server, exp);
    Some(format!(
        "mcp1.{telegram_alias}.{user_id}.{agent}.{server}.{exp}.{}",
        hex::encode(mac)
    ))
}

/// Verify an MCP-secret ticket. Returns (user, agent, server).
pub fn authenticate_mcp_key_ticket(
    config: &Config,
    ticket: &str,
) -> Result<(TelegramWebAppUser, String, String)> {
    let ticket = ticket.trim();
    let mut parts = ticket.split('.');
    let ver = parts.next().context("invalid ticket")?;
    if ver != "mcp1" {
        bail!("unsupported ticket version");
    }
    let tg_alias = parts.next().context("invalid ticket")?;
    let user_id = parts.next().context("invalid ticket")?;
    let agent = parts.next().context("invalid ticket")?;
    let server = parts.next().context("invalid ticket")?;
    let exp_raw = parts.next().context("invalid ticket")?;
    let mac_hex = parts.next().context("invalid ticket")?;
    if parts.next().is_some() {
        bail!("invalid ticket");
    }
    if !ticket_part_ok(tg_alias)
        || !ticket_part_ok(user_id)
        || !ticket_part_ok(agent)
        || !ticket_part_ok(server)
    {
        bail!("invalid ticket");
    }
    let exp: i64 = exp_raw.parse().context("ticket exp")?;
    let now = unix_now();
    if now > exp {
        bail!("ticket expired");
    }
    if exp - now > PROVIDER_KEY_TICKET_TTL_SECS + 60 {
        bail!("ticket exp too far in the future");
    }
    let token = telegram_bot_token(config, tg_alias).context("unknown telegram channel")?;
    let expected = mcp_key_ticket_mac(&token, tg_alias, user_id, agent, server, exp);
    let got = hex::decode(mac_hex).context("ticket mac is not hex")?;
    if !constant_time_bytes_eq(&expected, &got) {
        bail!("ticket mac mismatch");
    }
    if !telegram_webapp_user_allowed(config, tg_alias, user_id, None) {
        bail!("telegram user is not allowed");
    }
    Ok((
        TelegramWebAppUser {
            id: user_id.to_string(),
            username: None,
            telegram_alias: tg_alias.to_string(),
        },
        agent.to_string(),
        server.to_string(),
    ))
}

fn mcp_key_ticket_mac(
    bot_token: &str,
    telegram_alias: &str,
    user_id: &str,
    agent: &str,
    server: &str,
    exp: i64,
) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(bot_token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"neuro-twa-mcp-key\n");
    mac.update(telegram_alias.as_bytes());
    mac.update(b"\n");
    mac.update(user_id.as_bytes());
    mac.update(b"\n");
    mac.update(agent.as_bytes());
    mac.update(b"\n");
    mac.update(server.as_bytes());
    mac.update(b"\n");
    mac.update(exp.to_string().as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Write the primary env secret for a builtin MCP as an overlay stub.
/// Does not copy catalog command/url into TOML.
///
/// An empty `api_key` means "reuse the model-provider key": the catalog's
/// [`neuro_config::builtin_mcp::BuiltinMcp::env_fallback_from_provider`] names
/// the provider family, and the value is resolved from
/// `providers.models.<family>.<alias>.api_key` at this point — the provider
/// entry stays the single source of truth, nothing is copied.
pub async fn connect_mcp_server_secret(
    config: &mut Config,
    server: &str,
    api_key: &str,
) -> Result<String> {
    let canonical = neuro_config::builtin_mcp::canonical_mcp_name(server);
    let Some(builtin) = neuro_config::builtin_mcp::builtin_by_name(&canonical) else {
        bail!("unknown builtin MCP '{server}'");
    };
    if builtin.auth != neuro_config::builtin_mcp::BuiltinMcpAuth::Env {
        bail!("MCP '{canonical}' does not take a pasted secret");
    }
    let Some(env_key) = builtin.required_env.first().copied() else {
        bail!("MCP '{canonical}' has no required env key");
    };
    let pasted = api_key.trim();
    let key = if pasted.is_empty() {
        let family = builtin.env_fallback_from_provider.context(format!(
            "MCP '{canonical}' needs a token — the field cannot be left empty"
        ))?;
        provider_family_api_key(config, family).with_context(|| {
            format!(
                "no {family} model provider key to reuse — paste a token or configure \
                 providers.models.{family}"
            )
        })?
    } else {
        pasted.to_string()
    };
    if key.len() < 8 || key.len() > 4096 {
        bail!("api_key must be 8–4096 characters");
    }
    if key.contains('\n') || key.contains('\r') {
        bail!("api_key must be a single line");
    }

    if !config.mcp.servers.iter().any(|s| s.name == canonical) {
        match config.create_map_key("mcp.servers", &canonical) {
            Ok(_) => {}
            Err(e) => bail!("failed to create mcp.servers.{canonical}: {e}"),
        }
        config.mark_dirty(&format!("mcp.servers.{canonical}"));
    }
    if !config.mcp.enabled {
        config
            .set_prop_persistent("mcp.enabled", "true")
            .context("failed to enable mcp.enabled")?;
    }
    let path = format!("mcp.servers.{canonical}.env.{env_key}");
    config
        .set_prop_persistent(&path, &key)
        .with_context(|| format!("failed to store {path}"))?;
    config
        .save_dirty()
        .await
        .context("failed to persist MCP secret")?;
    // Respawn so a running server picks up the new env on its next call.
    sync_mcp_liveness(config).await;
    if let Some(sup) = crate::tools::process_supervisor() {
        sup.sleep_now(&canonical).await;
    }
    Ok(canonical)
}

/// What happened to an MCP server's stored token.
#[derive(Debug, PartialEq, Eq)]
pub enum McpTokenRemoval {
    /// Revoked on the server and cleared locally.
    Revoked,
    /// The server already rejected it; cleared locally.
    AlreadyInvalid,
    /// Not a parent token (nothing to revoke remotely); cleared locally.
    ClearedLocal,
}

/// Delete the token stored for a builtin MCP: a parent `awp_` token is first
/// invalidated on the server, then the local copy is cleared. The local copy is
/// kept when the server refuses, so the operator can retry.
pub async fn remove_mcp_server_token(config: &mut Config, server: &str) -> Result<McpTokenRemoval> {
    let canonical = neuro_config::builtin_mcp::canonical_mcp_name(server);
    let builtin = neuro_config::builtin_mcp::builtin_by_name(&canonical)
        .with_context(|| format!("unknown builtin MCP '{server}'"))?;
    let env_key = builtin
        .required_env
        .first()
        .copied()
        .with_context(|| format!("MCP '{canonical}' has no token"))?;
    let raw = config
        .mcp
        .servers
        .iter()
        .find(|s| s.name == canonical)
        .and_then(|s| s.env.get(env_key))
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .with_context(|| format!("MCP '{canonical}' has no stored token"))?;
    let token = resolve_provider_api_key(config, &raw)?;
    let outcome = if canonical == "aiworkers" && token.starts_with("awp_") {
        match crate::aiworkers_onboard::self_revoke(&token).await? {
            crate::aiworkers_onboard::SelfRevoke::Revoked => McpTokenRemoval::Revoked,
            crate::aiworkers_onboard::SelfRevoke::AlreadyInvalid => McpTokenRemoval::AlreadyInvalid,
        }
    } else {
        McpTokenRemoval::ClearedLocal
    };
    let path = format!("mcp.servers.{canonical}.env.{env_key}");
    config
        .set_prop_persistent(&path, "")
        .with_context(|| format!("failed to clear {path}"))?;
    config
        .save_dirty()
        .await
        .context("failed to persist MCP token removal")?;
    sync_mcp_liveness(config).await;
    if let Some(sup) = crate::tools::process_supervisor() {
        sup.sleep_now(&canonical).await;
    }
    Ok(outcome)
}

/// Plaintext `api_key` of the first provider in `family`
/// (`providers.models.<family>.<alias>.api_key`) that actually stores one,
/// decrypted at rest.
///
/// Entries iterate in alias order, and the alphabetically first entry may
/// legitimately carry no key (e.g. an alias authenticating through the MCP
/// plugin instead), so keyless entries are skipped rather than failing the
/// lookup. Resolved on demand — the provider entry is the source of truth, so
/// this is never cached into a second field.
fn provider_family_api_key(config: &Config, family: &str) -> Result<String> {
    let mut any_entry = false;
    let raw = config
        .providers
        .models
        .iter_entries()
        .filter(|(fam, _, _)| *fam == family)
        .find_map(|(_, _, base)| {
            any_entry = true;
            base.api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    let raw = match raw {
        Some(raw) => raw,
        None if any_entry => bail!("{} api_key is empty", family),
        None => bail!("no {} provider configured", family),
    };
    resolve_provider_api_key(config, raw)
}

/// Whether this MCP should go through OAuth (HTTP/SSE oauth builtins and
/// custom HTTP/SSE servers). Stdio builtins never do.
#[must_use]
pub fn mcp_server_uses_oauth(config: &Config, name: &str) -> bool {
    use neuro_config::schema::McpTransport;
    let Some(server) = config.effective_mcp_server(name) else {
        return false;
    };
    if !matches!(server.transport, McpTransport::Http | McpTransport::Sse) {
        return false;
    }
    neuro_config::builtin_mcp::builtin_by_name(&server.name)
        .map(|b| b.auth == neuro_config::builtin_mcp::BuiltinMcpAuth::Oauth)
        .unwrap_or(true)
}

/// Mint a time-limited HMAC ticket: `v1.{tg}.{uid}.{agent}.{exp}.{mac}`.
/// Source of truth is the bot token (no extra stored state).
#[must_use]
pub fn mint_provider_key_ticket(
    config: &Config,
    telegram_alias: &str,
    user_id: &str,
    agent: &str,
) -> Option<String> {
    if !ticket_part_ok(telegram_alias) || !ticket_part_ok(user_id) || !ticket_part_ok(agent) {
        return None;
    }
    let token = telegram_bot_token(config, telegram_alias)?;
    let exp = unix_now().saturating_add(PROVIDER_KEY_TICKET_TTL_SECS);
    let mac = provider_key_ticket_mac(&token, telegram_alias, user_id, agent, exp);
    Some(format!(
        "v1.{telegram_alias}.{user_id}.{agent}.{exp}.{}",
        hex::encode(mac)
    ))
}

/// Verify a connect-key ticket against a telegram bot token + peer_groups.
pub fn authenticate_provider_key_ticket(
    config: &Config,
    ticket: &str,
) -> Result<(TelegramWebAppUser, String)> {
    let ticket = ticket.trim();
    let mut parts = ticket.split('.');
    let ver = parts.next().context("invalid ticket")?;
    if ver != "v1" {
        bail!("unsupported ticket version");
    }
    let tg_alias = parts.next().context("invalid ticket")?;
    let user_id = parts.next().context("invalid ticket")?;
    let agent = parts.next().context("invalid ticket")?;
    let exp_raw = parts.next().context("invalid ticket")?;
    let mac_hex = parts.next().context("invalid ticket")?;
    if parts.next().is_some() {
        bail!("invalid ticket");
    }
    if !ticket_part_ok(tg_alias) || !ticket_part_ok(user_id) || !ticket_part_ok(agent) {
        bail!("invalid ticket");
    }
    let exp: i64 = exp_raw.parse().context("ticket exp")?;
    let now = unix_now();
    if now > exp {
        bail!("ticket expired");
    }
    if exp - now > PROVIDER_KEY_TICKET_TTL_SECS + 60 {
        bail!("ticket exp too far in the future");
    }
    let token = telegram_bot_token(config, tg_alias).context("unknown telegram channel")?;
    let expected = provider_key_ticket_mac(&token, tg_alias, user_id, agent, exp);
    let got = hex::decode(mac_hex).context("ticket mac is not hex")?;
    if !constant_time_bytes_eq(&expected, &got) {
        bail!("ticket mac mismatch");
    }
    if !telegram_webapp_user_allowed(config, tg_alias, user_id, None) {
        bail!("telegram user is not allowed");
    }
    Ok((
        TelegramWebAppUser {
            id: user_id.to_string(),
            username: None,
            telegram_alias: tg_alias.to_string(),
        },
        agent.to_string(),
    ))
}

/// Telegram in-app browser User-Agent (Android / iOS / Desktop WebView).
/// Source of truth is the UA string on the request — not a cached copy.
#[must_use]
pub fn is_telegram_in_app_browser(user_agent: &str) -> bool {
    user_agent.to_ascii_lowercase().contains("telegram")
}

fn ticket_part_ok(s: &str) -> bool {
    !s.is_empty() && !s.contains('.') && s.len() <= 64
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn telegram_bot_token(config: &Config, telegram_alias: &str) -> Option<String> {
    let raw = config
        .channels
        .telegram
        .get(telegram_alias)?
        .bot_token
        .clone();
    decrypt_secret_value(config, &raw)
        .ok()
        .filter(|t| !t.is_empty())
}

fn provider_key_ticket_mac(
    bot_token: &str,
    telegram_alias: &str,
    user_id: &str,
    agent: &str,
    exp: i64,
) -> Vec<u8> {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let mut mac =
        Hmac::<Sha256>::new_from_slice(bot_token.as_bytes()).expect("HMAC accepts any key length");
    mac.update(b"neuro-twa-key\n");
    mac.update(telegram_alias.as_bytes());
    mac.update(b"\n");
    mac.update(user_id.as_bytes());
    mac.update(b"\n");
    mac.update(agent.as_bytes());
    mac.update(b"\n");
    mac.update(exp.to_string().as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn constant_time_bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Family of `agents.<alias>.model_provider`, if the dotted ref is well-formed.
#[must_use]
pub fn agent_provider_family<'a>(config: &'a Config, agent: &str) -> Option<&'a str> {
    let reference = config.agents.get(agent)?.model_provider.as_str();
    if reference.is_empty() {
        return None;
    }
    reference.split_once('.').map(|(family, _)| family)
}

/// Whether the agent's current provider entry (or `aiworkers.default` when
/// unset) already has an API key. Never returns the secret.
#[must_use]
pub fn agent_provider_has_key(config: &Config, agent: &str) -> bool {
    let (family, alias) = config
        .agents
        .get(agent)
        .map(|a| a.model_provider.to_string())
        .filter(|s| !s.is_empty())
        .and_then(|r| {
            r.split_once('.')
                .map(|(f, a)| (f.to_string(), a.to_string()))
        })
        .unwrap_or_else(|| {
            (
                DEFAULT_TWA_PROVIDER_FAMILY.to_string(),
                DEFAULT_TWA_PROVIDER_ALIAS.to_string(),
            )
        });
    provider_entry_has_key(config, &family, &alias)
}

#[must_use]
pub fn provider_entry_has_key(config: &Config, family: &str, alias: &str) -> bool {
    config
        .providers
        .models
        .find(family, alias)
        .and_then(|base| base.api_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty())
}

/// Write `api_key` into `providers.models.<family>.<alias>` and point the
/// agent at that dotted ref. Default family/alias is Knopka
/// (`aiworkers.default`). Persisted via `set_prop_persistent`; `save_dirty`
/// encrypts secret fields at rest.
pub async fn connect_provider_api_key(
    config: &mut Config,
    agent: &str,
    family: Option<&str>,
    alias: Option<&str>,
    api_key: &str,
    model: Option<&str>,
) -> Result<String> {
    if !config.agents.contains_key(agent) {
        bail!("agent '{agent}' does not exist");
    }
    let family = family
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TWA_PROVIDER_FAMILY);
    let alias = alias
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TWA_PROVIDER_ALIAS);
    if !neuro_config::providers::ModelProviders::slot_names().contains(&family) {
        bail!("unknown model provider family '{family}'");
    }
    if let Err(e) = neuro_config::helpers::validate_alias_key(alias) {
        bail!("invalid provider alias '{alias}': {e}");
    }
    let key = api_key.trim();
    if key.len() < 8 || key.len() > 4096 {
        bail!("api_key must be 8–4096 characters");
    }
    if key.contains('\n') || key.contains('\r') {
        bail!("api_key must be a single line");
    }

    let section = format!("providers.models.{family}");
    neuro_config::alias_refs::create_map_key_checked(config, &section, alias)
        .map_err(|e| anyhow::Error::msg(e.to_string()))?;

    let key_path = format!("providers.models.{family}.{alias}.api_key");
    config
        .set_prop_persistent(&key_path, key)
        .with_context(|| format!("failed to store {key_path}"))?;

    if let Some(model) = model.map(str::trim).filter(|s| !s.is_empty()) {
        if model.len() > 200 {
            bail!("model id is too long");
        }
        config.set_prop_persistent(&format!("providers.models.{family}.{alias}.model"), model)?;
    }

    let dotted = format!("{family}.{alias}");
    config.set_prop_persistent(&format!("agents.{agent}.model_provider"), &dotted)?;
    config
        .save_dirty()
        .await
        .context("failed to persist provider API key")?;
    Ok(dotted)
}

// ── Agent config tab ─────────────────────────────────────────────────────────

/// One editable `agents.<alias>.<field>` value for the profile «Config» tab.
#[derive(Debug, Clone)]
pub struct AgentConfigField {
    /// Field name relative to `agents.<alias>.` (one of `AGENT_CONFIG_BASICS`).
    pub field: String,
    /// Current value for display; `<unset>`-style when absent.
    pub display: String,
    pub kind: neuro_config::traits::PropKind,
    /// Valid variants for enum fields, empty otherwise.
    pub variants: Vec<String>,
    pub description: String,
}

/// The everyday `agents.<alias>.*` fields the Config tab exposes. Channels,
/// model providers, delegation, workspace, identity and A2A stay out of the
/// chat UI (providers live under «Key & model», policy under «Security»).
const AGENT_CONFIG_BASICS: &[&str] = &[
    "enabled",
    "skill_bundles",
    "knowledge_bundles",
    "mcp_bundles",
    "cron_jobs",
    "tts_provider",
    "transcription_provider",
    "memory.backend",
];

/// Basic, non-secret fields of `agents.<agent>`, resolved live from the
/// config (nothing cached). Unset optional fields are included so the operator
/// can add values, not only edit existing ones.
#[must_use]
pub fn agent_config_fields(config: &Config, agent: &str) -> Vec<AgentConfigField> {
    use neuro_config::traits::PropKind;
    let prefix = format!("agents.{agent}.");
    let mut out: Vec<AgentConfigField> = config
        .prop_fields()
        .into_iter()
        .filter(|f| !f.is_secret && !f.derived_from_secret)
        .filter_map(|f| {
            let field = f.name.strip_prefix(&prefix)?;
            if !AGENT_CONFIG_BASICS.contains(&field) {
                return None;
            }
            if !matches!(
                f.kind,
                PropKind::String
                    | PropKind::Bool
                    | PropKind::Integer
                    | PropKind::Float
                    | PropKind::Enum
                    | PropKind::AliasRef
                    | PropKind::StringArray
            ) {
                return None;
            }
            Some(AgentConfigField {
                field: field.to_string(),
                display: f.display_value.clone(),
                kind: f.kind,
                variants: f.enum_variants.map(|v| v()).unwrap_or_default(),
                description: f.description.to_string(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.field.cmp(&b.field));
    out
}

/// Set `agents.<agent>.<field>` (empty value unsets an optional field),
/// validate the whole config, persist, and only then commit to `config`.
pub async fn set_agent_config_value(
    config: &mut Config,
    agent: &str,
    field: &str,
    value: &str,
) -> Result<()> {
    if !config.agents.contains_key(agent) {
        bail!("agent '{agent}' does not exist");
    }
    let field = field.trim().replace('-', "_");
    if !agent_config_fields(config, agent)
        .iter()
        .any(|f| f.field == field)
    {
        bail!("unknown or non-editable agent field '{field}'");
    }
    let mut next = config.clone();
    next.set_prop_persistent(&format!("agents.{agent}.{field}"), value.trim())
        .with_context(|| format!("invalid value for '{field}'"))?;
    next.validate().context("config would be invalid")?;
    next.save_dirty()
        .await
        .context("failed to persist agent config")?;
    *config = next;
    Ok(())
}

// ── Agent security (risk profile) ────────────────────────────────────────────

/// Boolean policy switches on the agent's risk profile: `(callback key, field)`.
pub const SECURITY_BOOLS: &[(&str, &str)] = &[
    ("ws", "workspace_only"),
    ("med", "require_approval_for_medium_risk"),
    ("hi", "block_high_risk_commands"),
];

/// Editable policy lists on the risk profile: `(callback key, field)`.
/// `allowed_commands` is the shell allowlist; the others narrow or gate it
/// (`excluded_tools` blocks tools, `forbidden_paths` blocks paths,
/// `always_ask` forces approval, `auto_approve` skips it).
pub const SECURITY_LISTS: &[(&str, &str)] = &[
    ("cmd", "allowed_commands"),
    ("path", "forbidden_paths"),
    ("tool", "excluded_tools"),
    ("ask", "always_ask"),
    ("auto", "auto_approve"),
];

fn security_bool_field(key: &str) -> Option<&'static str> {
    SECURITY_BOOLS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, f)| *f)
}

fn security_list_field(key: &str) -> Option<&'static str> {
    SECURITY_LISTS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, f)| *f)
}

/// Autonomy levels as written in config, least to most permissive.
#[must_use]
pub fn autonomy_levels() -> Vec<String> {
    use neuro_config::autonomy::AutonomyLevel;
    [
        AutonomyLevel::ReadOnly,
        AutonomyLevel::Supervised,
        AutonomyLevel::Full,
    ]
    .iter()
    .filter_map(|l| serde_json::to_value(l).ok())
    .filter_map(|v| v.as_str().map(str::to_string))
    .collect()
}

/// Name of the risk profile the agent resolves to (`default` when unset).
#[must_use]
pub fn agent_risk_profile(config: &Config, agent: &str) -> String {
    config
        .agents
        .get(agent)
        .map(|a| a.risk_profile.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string())
}

/// Live snapshot of the agent's policy for the «Security» page.
#[derive(Debug, Clone)]
pub struct SecurityView {
    pub profile: String,
    /// Other agents that resolve to the same profile (edits affect them too).
    pub shared_with: Vec<String>,
    pub level: String,
    /// `(callback key, field, value)` per boolean switch.
    pub bools: Vec<(&'static str, &'static str, bool)>,
    /// `(callback key, field, item count)` per list.
    pub list_counts: Vec<(&'static str, &'static str, usize)>,
}

fn risk_profile_or_default(
    config: &Config,
    profile: &str,
) -> neuro_config::schema::RiskProfileConfig {
    config
        .risk_profiles
        .get(profile)
        .cloned()
        .unwrap_or_default()
}

fn security_list_items(p: &neuro_config::schema::RiskProfileConfig, field: &str) -> Vec<String> {
    match field {
        "allowed_commands" => p.allowed_commands.clone(),
        "forbidden_paths" => p.forbidden_paths.clone(),
        "excluded_tools" => p.excluded_tools.clone(),
        "always_ask" => p.always_ask.clone(),
        "auto_approve" => p.auto_approve.clone(),
        _ => Vec::new(),
    }
}

#[must_use]
pub fn security_view(config: &Config, agent: &str) -> SecurityView {
    let profile = agent_risk_profile(config, agent);
    let p = risk_profile_or_default(config, &profile);
    let mut shared_with: Vec<String> = config
        .agents
        .keys()
        .filter(|name| name.as_str() != agent && agent_risk_profile(config, name) == profile)
        .cloned()
        .collect();
    shared_with.sort();
    let bool_value = |field: &str| match field {
        "workspace_only" => p.workspace_only,
        "require_approval_for_medium_risk" => p.require_approval_for_medium_risk,
        _ => p.block_high_risk_commands,
    };
    SecurityView {
        level: serde_json::to_value(p.level)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default(),
        bools: SECURITY_BOOLS
            .iter()
            .map(|(k, f)| (*k, *f, bool_value(f)))
            .collect(),
        list_counts: SECURITY_LISTS
            .iter()
            .map(|(k, f)| (*k, *f, security_list_items(&p, f).len()))
            .collect(),
        profile,
        shared_with,
    }
}

/// Items of the policy list behind callback key `key`.
pub fn security_list(config: &Config, agent: &str, key: &str) -> Result<Vec<String>> {
    let field = security_list_field(key).context("unknown policy list")?;
    let profile = agent_risk_profile(config, agent);
    Ok(security_list_items(
        &risk_profile_or_default(config, &profile),
        field,
    ))
}

/// Whether applying `value` to switch `key` lowers protection (the UI asks for
/// a second tap first). `key == "level"` takes a level name.
#[must_use]
pub fn security_change_is_risky(key: &str, value: &str) -> bool {
    match key {
        "level" => value == "full",
        "ws" | "med" | "hi" => value == "false",
        _ => false,
    }
}

/// Write one `risk_profiles.<profile>.<field>`, validate, persist, commit.
async fn set_risk_profile_prop(
    config: &mut Config,
    agent: &str,
    field: &str,
    value: &str,
) -> Result<()> {
    if !config.agents.contains_key(agent) {
        bail!("agent '{agent}' does not exist");
    }
    let profile = agent_risk_profile(config, agent);
    let mut next = config.clone();
    if !next.risk_profiles.contains_key(&profile) {
        neuro_config::alias_refs::create_map_key_checked(&mut next, "risk_profiles", &profile)
            .map_err(|e| anyhow::Error::msg(e.to_string()))?;
    }
    next.set_prop_persistent(&format!("risk_profiles.{profile}.{field}"), value)
        .with_context(|| format!("invalid value for '{field}'"))?;
    next.validate().context("config would be invalid")?;
    next.save_dirty()
        .await
        .context("failed to persist security settings")?;
    *config = next;
    Ok(())
}

/// Set the autonomy level (`key == "level"`) or one boolean switch.
pub async fn set_security_value(
    config: &mut Config,
    agent: &str,
    key: &str,
    value: &str,
) -> Result<()> {
    if key == "level" {
        if !autonomy_levels().iter().any(|l| l == value) {
            bail!("unknown autonomy level '{value}'");
        }
        return set_risk_profile_prop(config, agent, "level", value).await;
    }
    let field = security_bool_field(key).context("unknown security switch")?;
    if value != "true" && value != "false" {
        bail!("value must be true or false");
    }
    set_risk_profile_prop(config, agent, field, value).await
}

fn clean_policy_item(raw: &str) -> Option<String> {
    let item = raw.trim();
    (!item.is_empty() && item.len() <= 200 && !item.contains(char::is_whitespace))
        .then(|| item.to_string())
}

/// Append comma- or newline-separated items to a policy list (duplicates are
/// skipped). Returns how many were added.
pub async fn security_list_add(
    config: &mut Config,
    agent: &str,
    key: &str,
    raw: &str,
) -> Result<usize> {
    let field = security_list_field(key).context("unknown policy list")?;
    let mut items = security_list(config, agent, key)?;
    let before = items.len();
    for piece in raw.split([',', '\n']) {
        if piece.trim().is_empty() {
            continue;
        }
        let Some(item) = clean_policy_item(piece) else {
            bail!(
                "'{}' is not a valid entry (no spaces, ≤200 chars)",
                piece.trim()
            );
        };
        if !items.contains(&item) {
            items.push(item);
        }
    }
    let added = items.len() - before;
    if added > 0 {
        set_risk_profile_prop(config, agent, field, &items.join(",")).await?;
    }
    Ok(added)
}

/// Remove the item at `idx` from a policy list; returns the removed item.
pub async fn security_list_remove(
    config: &mut Config,
    agent: &str,
    key: &str,
    idx: usize,
) -> Result<String> {
    let field = security_list_field(key).context("unknown policy list")?;
    let mut items = security_list(config, agent, key)?;
    if idx >= items.len() {
        bail!("that entry no longer exists");
    }
    let removed = items.remove(idx);
    set_risk_profile_prop(config, agent, field, &items.join(",")).await?;
    Ok(removed)
}

/// A provider entry that holds an API key, for the «Key & model» picker.
#[derive(Debug, Clone)]
pub struct KeyedProvider {
    /// Dotted `family.alias` reference.
    pub reference: String,
    pub model: String,
    /// Other agents whose `model_provider` points at the same entry.
    pub shared_with: Vec<String>,
}

/// Every provider entry with a stored key, sorted by reference.
#[must_use]
pub fn keyed_providers(config: &Config, agent: &str) -> Vec<KeyedProvider> {
    let mut out: Vec<KeyedProvider> = config
        .providers
        .models
        .iter_entries()
        .filter(|(_, _, base)| {
            base.api_key
                .as_deref()
                .is_some_and(|k| !k.trim().is_empty())
        })
        .map(|(family, alias, base)| {
            let reference = format!("{family}.{alias}");
            let mut shared_with: Vec<String> = config
                .agents
                .iter()
                .filter(|(name, a)| {
                    name.as_str() != agent && a.model_provider.as_str() == reference
                })
                .map(|(name, _)| name.clone())
                .collect();
            shared_with.sort();
            KeyedProvider {
                reference,
                model: base.model.clone().unwrap_or_default(),
                shared_with,
            }
        })
        .collect();
    out.sort_by(|a, b| a.reference.cmp(&b.reference));
    out
}

/// Dotted provider ref the agent resolves to (default when unset).
#[must_use]
pub fn agent_provider_ref(config: &Config, agent: &str) -> String {
    config
        .agents
        .get(agent)
        .map(|a| a.model_provider.to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{DEFAULT_TWA_PROVIDER_FAMILY}.{DEFAULT_TWA_PROVIDER_ALIAS}"))
}

/// Pin `agent` to an existing keyed provider entry (`family.alias`).
pub async fn pin_agent_provider(config: &mut Config, agent: &str, reference: &str) -> Result<()> {
    if !config.agents.contains_key(agent) {
        bail!("agent '{agent}' does not exist");
    }
    let (family, alias) = reference
        .split_once('.')
        .context("provider ref must look like <family>.<alias>")?;
    let has_key = config
        .providers
        .models
        .find(family, alias)
        .and_then(|b| b.api_key.as_deref())
        .is_some_and(|k| !k.trim().is_empty());
    if !has_key {
        bail!("provider '{reference}' has no API key");
    }
    config.set_prop_persistent(&format!("agents.{agent}.model_provider"), reference)?;
    config
        .save_dirty()
        .await
        .context("failed to persist provider pin")?;
    Ok(())
}

/// Set the model id on the provider entry the agent currently resolves to.
/// Returns the dotted ref that was edited.
pub async fn set_agent_provider_model(
    config: &mut Config,
    agent: &str,
    model: &str,
) -> Result<String> {
    let reference = agent_provider_ref(config, agent);
    let (family, alias) = reference
        .split_once('.')
        .context("agent provider ref is malformed")?;
    if config.providers.models.find(family, alias).is_none() {
        bail!("provider '{reference}' is not configured");
    }
    let model = model.trim();
    if model.is_empty() || model.len() > 200 || model.contains(char::is_whitespace) {
        bail!("model id must be 1–200 characters without spaces");
    }
    config.set_prop_persistent(&format!("providers.models.{family}.{alias}.model"), model)?;
    config
        .save_dirty()
        .await
        .context("failed to persist model")?;
    Ok(reference)
}

/// Gateway profile (allowed models, expiry) of the key the agent currently
/// uses. `Ok(None)` when the agent is not on an `aiworkers` provider with a key.
pub async fn agent_key_profile(
    config: &Config,
    agent: &str,
) -> Result<Option<crate::aiworkers_onboard::KeyProfile>> {
    let Some((ty, _, entry)) = config.resolved_model_provider_for_agent(agent) else {
        return Ok(None);
    };
    if ty != "aiworkers" {
        return Ok(None);
    }
    let Some(raw) = entry
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    else {
        return Ok(None);
    };
    let key = resolve_provider_api_key(config, raw)?;
    crate::aiworkers_onboard::key_profile(&key).await.map(Some)
}

/// Verify Telegram Mini App `initData` against a bot token (HMAC-SHA256).
///
/// Algorithm: <https://core.telegram.org/bots/webapps#validating-data-received-via-the-mini-app>
pub fn verify_telegram_webapp_init_data(
    bot_token: &str,
    init_data: &str,
    max_age_secs: i64,
) -> Result<(String, Option<String>)> {
    let token = bot_token.trim();
    if token.is_empty() {
        bail!("bot token is empty");
    }
    if init_data.len() > 16_384 {
        bail!("initData is too large");
    }
    let pairs = parse_query_pairs(init_data);
    let hash = pairs
        .iter()
        .find(|(k, _)| k == "hash")
        .map(|(_, v)| v.as_str())
        .filter(|h| !h.is_empty())
        .context("initData missing hash")?;
    let auth_date: i64 = pairs
        .iter()
        .find(|(k, _)| k == "auth_date")
        .map(|(_, v)| v.as_str())
        .context("initData missing auth_date")?
        .parse()
        .context("initData auth_date is not a number")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    if auth_date > now + 60 {
        bail!("initData auth_date is in the future");
    }
    if now.saturating_sub(auth_date) > max_age_secs {
        bail!("initData expired");
    }

    let mut check: Vec<(&str, &str)> = pairs
        .iter()
        .filter(|(k, _)| k != "hash")
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    check.sort_by(|a, b| a.0.cmp(b.0));
    let data_check_string = check
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("\n");

    let expected = hex::decode(hash).context("initData hash is not hex")?;
    if !telegram_webapp_hmac_ok(token, data_check_string.as_bytes(), &expected) {
        bail!("initData hash mismatch");
    }

    let user_raw = pairs
        .iter()
        .find(|(k, _)| k == "user")
        .map(|(_, v)| v.as_str())
        .context("initData missing user")?;
    let user: serde_json::Value =
        serde_json::from_str(user_raw).context("initData user is not JSON")?;
    let id = user
        .get("id")
        .and_then(|v| {
            v.as_i64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_string))
        })
        .filter(|s| !s.is_empty())
        .context("initData user.id missing")?;
    let username = user
        .get("username")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((id, username))
}

/// Find the Telegram channel whose bot token validates `initData`, then
/// check the user against that channel's peer_groups (source of truth).
pub fn authenticate_telegram_webapp(
    config: &Config,
    init_data: &str,
    hinted_alias: Option<&str>,
) -> Result<TelegramWebAppUser> {
    let mut aliases: Vec<String> = Vec::new();
    if let Some(hint) = hinted_alias.map(str::trim).filter(|s| !s.is_empty())
        && config.channels.telegram.contains_key(hint)
    {
        aliases.push(hint.to_string());
    }
    for alias in config.channels.telegram.keys() {
        if !aliases.iter().any(|a| a == alias) {
            aliases.push(alias.clone());
        }
    }
    if aliases.is_empty() {
        bail!("no telegram channel configured");
    }

    let mut last_err: Option<anyhow::Error> = None;
    for alias in &aliases {
        let Some(entry) = config.channels.telegram.get(alias) else {
            continue;
        };
        let token = match decrypt_secret_value(config, &entry.bot_token) {
            Ok(t) if !t.is_empty() => t,
            _ => continue,
        };
        match verify_telegram_webapp_init_data(&token, init_data, TWA_INIT_DATA_MAX_AGE_SECS) {
            Ok((id, username)) => {
                if !telegram_webapp_user_allowed(config, alias, &id, username.as_deref()) {
                    bail!("telegram user is not allowed");
                }
                return Ok(TelegramWebAppUser {
                    id,
                    username,
                    telegram_alias: alias.clone(),
                });
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::Error::msg("initData hash mismatch")))
}

/// Allowlist for the Mini App: `peer_groups` external + operator peers for
/// this telegram alias. Same identities the channel uses at message-time.
#[must_use]
pub fn telegram_webapp_user_allowed(
    config: &Config,
    telegram_alias: &str,
    user_id: &str,
    username: Option<&str>,
) -> bool {
    let mut peers = config.channel_external_peers("telegram", telegram_alias);
    peers.extend(config.channel_operator_peers("telegram", telegram_alias));
    if peers.iter().any(|p| p == "*") {
        return true;
    }
    let candidates = [
        Some(user_id),
        username,
        username.map(|u| u.trim_start_matches('@')),
    ];
    for peer in &peers {
        let peer = peer.trim().trim_start_matches('@');
        if peer.is_empty() {
            continue;
        }
        for candidate in candidates.into_iter().flatten() {
            if peer == candidate.trim() {
                return true;
            }
        }
    }
    false
}

fn telegram_webapp_hmac_ok(bot_token: &str, data_check_string: &[u8], expected: &[u8]) -> bool {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    type HmacSha256 = Hmac<Sha256>;
    let Ok(mut secret_mac) = HmacSha256::new_from_slice(b"WebAppData") else {
        return false;
    };
    secret_mac.update(bot_token.as_bytes());
    let secret = secret_mac.finalize().into_bytes();
    let Ok(mut mac) = HmacSha256::new_from_slice(&secret) else {
        return false;
    };
    mac.update(data_check_string);
    mac.verify_slice(expected).is_ok()
}

fn decrypt_secret_value(config: &Config, raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("secret is empty");
    }
    let neuro_dir = config
        .config_path
        .parent()
        .context("config_path has no parent")?;
    let store = neuro_config::secrets::SecretStore::new(neuro_dir, config.secrets.encrypt);
    // `decrypt_if_encrypted` owns the "is this ciphertext?" decision — see
    // its doc comment. Re-implementing the prefix check here would be a
    // second source of truth for the encrypted-value format.
    store
        .decrypt_if_encrypted(raw)
        .context("failed to decrypt secret")
}

fn parse_query_pairs(input: &str) -> Vec<(String, String)> {
    input
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            Some((percent_decode_query(k), percent_decode_query(v)))
        })
        .collect()
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode_query(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) =
                (from_hex_nibble(bytes[i + 1]), from_hex_nibble(bytes[i + 2]))
            {
                out.push((h << 4) | l);
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_compact_numbers_and_bar() {
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(3_225_036), "3.2M");
        assert_eq!(compact_count(276_025_941), "276.0M");
        assert_eq!(bar(0.4), "▓▓▓▓░░░░░░");
        assert_eq!(bar(2.0), "▓▓▓▓▓▓▓▓▓▓");
    }

    #[test]
    fn stat_period_lists_top_models_without_empty_ones() {
        let v = serde_json::json!({
            "requests": 33, "total_tokens": 3225036, "cost_usd": 0.11,
            "by_model": [
                {"model": "deepseek/deepseek-v4-flash", "total_tokens": 3225036, "cost_usd": 0.11},
                {"model": "", "total_tokens": 0, "cost_usd": 0.0},
                {"model": "openai/dall-e-3", "total_tokens": 0, "cost_usd": 0.0}
            ]
        });
        let out = format_stat_period("Today", &v);
        assert!(out.contains("3.2M"));
        assert!(out.contains("deepseek-v4-flash"));
        assert!(!out.contains("dall-e"));
    }

    #[test]
    fn stat_balance_shows_remaining_of_budget() {
        let labels = crate::telegram_ui::stat_field_labels(BotUiLanguage::En);
        let key = crate::aiworkers_onboard::KeyProfile {
            max_budget: Some(10.0),
            spend: Some(2.5),
            ..Default::default()
        };
        let out = format_stat_balance(Some(&key), &labels);
        assert!(out.contains("$7.50"));
        assert!(out.contains("75%"));
    }

    fn parse_config(toml: &str) -> Config {
        toml::from_str(toml).expect("config should parse")
    }

    #[test]
    fn family_api_key_skips_keyless_first_entry() {
        // `adam` sorts first and carries no key (MCP-plugin alias); the
        // lookup must fall through to the next entry instead of failing.
        let cfg = parse_config(
            "[providers.models.aiworkers.adam]\n\
             model = \"auto\"\n\
             \n\
             [providers.models.aiworkers.ops]\n\
             model = \"deepseek-chat\"\n\
             api_key = \"sk-ops\"\n",
        );
        assert_eq!(
            provider_family_api_key(&cfg, "aiworkers").expect("key should resolve"),
            "sk-ops"
        );
    }

    #[test]
    fn family_api_key_reports_empty_when_no_entry_has_key() {
        let cfg = parse_config(
            "[providers.models.aiworkers.adam]\n\
             model = \"auto\"\n\
             api_key = \"   \"\n\
             \n\
             [providers.models.aiworkers.zeta]\n\
             model = \"deepseek-chat\"\n\
             api_key = \"\"\n",
        );
        let err = provider_family_api_key(&cfg, "aiworkers").unwrap_err();
        assert!(err.to_string().contains("aiworkers api_key is empty"));
    }

    #[test]
    fn family_api_key_reports_missing_family() {
        let cfg = parse_config("");
        let err = provider_family_api_key(&cfg, "aiworkers").unwrap_err();
        assert!(err.to_string().contains("no aiworkers provider configured"));
    }

    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn detects_tailscale_cgnat() {
        assert!(is_tailscale_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(is_tailscale_ip(IpAddr::V4(Ipv4Addr::new(
            100, 127, 255, 255
        ))));
        assert!(!is_tailscale_ip(IpAddr::V4(Ipv4Addr::new(100, 63, 0, 1))));
        assert!(!is_tailscale_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
    }

    #[test]
    fn detects_tailscale_ula() {
        assert!(is_tailscale_ip(IpAddr::V6(Ipv6Addr::new(
            0xfd7a, 0x115c, 0xa1e0, 0, 0, 0, 0, 1
        ))));
        assert!(!is_tailscale_ip(IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn ops_allows_loopback() {
        assert!(is_ops_allowed_ip(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }

    #[test]
    fn strip_deleted_suffix_removes_linux_marker() {
        assert_eq!(
            strip_deleted_suffix(Path::new("/home/admin/.cargo/bin/neuro (deleted)")),
            PathBuf::from("/home/admin/.cargo/bin/neuro")
        );
        assert_eq!(
            strip_deleted_suffix(Path::new("/home/admin/.cargo/bin/neuro (deleted) ")),
            PathBuf::from("/home/admin/.cargo/bin/neuro")
        );
        // Paths without the marker are returned unchanged.
        assert_eq!(
            strip_deleted_suffix(Path::new("/home/admin/.cargo/bin/neuro")),
            PathBuf::from("/home/admin/.cargo/bin/neuro")
        );
        // A literal "(deleted)" that is part of the name (no leading space) stays.
        assert_eq!(
            strip_deleted_suffix(Path::new("/opt/neuro(deleted)")),
            PathBuf::from("/opt/neuro(deleted)")
        );
    }

    #[test]
    fn resolve_neuro_install_path_never_returns_deleted_marker() {
        let path = resolve_neuro_install_path().unwrap();
        assert!(
            !path.to_string_lossy().contains("(deleted)"),
            "install path leaked deleted marker: {}",
            path.display()
        );
    }

    #[test]
    fn systemd_run_restart_escapes_the_service_cgroup() {
        let args = systemd_run_restart_args(false);
        assert!(args.contains(&"--user"));
        assert!(args.contains(&"--no-block"));
        assert!(args.contains(&"--on-active=1s"));
        assert!(args.contains(&"restart"));
        assert!(args.contains(&"neuro.service"));
        // The payload after `--` is what actually runs, outside neuro.service.
        let split = args.iter().position(|a| *a == "--").expect("payload sep");
        assert_eq!(
            &args[split + 1..],
            ["systemctl", "--user", "restart", "neuro.service"]
        );
    }

    /// System-scope hosts must not pass `--user`: the unit lives in
    /// `/etc/systemd/system/` and is driven by the system manager, which needs
    /// no session bus. Passing `--user` there would target a unit that does not
    /// exist and the restart would silently do nothing.
    #[test]
    fn systemd_run_restart_omits_user_flag_for_system_scope() {
        let args = systemd_run_restart_args(true);
        assert!(
            !args.contains(&"--user"),
            "system-scope restart must not target the user manager: {args:?}"
        );
        assert!(args.contains(&"--no-block"));
        assert!(args.contains(&"--on-active=1s"));
        let split = args.iter().position(|a| *a == "--").expect("payload sep");
        assert_eq!(
            &args[split + 1..],
            ["systemctl", "restart", "neuro.service"],
            "system-scope payload must call plain systemctl restart"
        );
    }

    #[test]
    fn update_progress_json_matches_cli_events() {
        let available: UpdateProgressEvent =
            serde_json::from_str(r#"{"event":"available","current":"1.0.19","latest":"1.1.19"}"#)
                .unwrap();
        assert_eq!(
            available,
            UpdateProgressEvent::Available {
                current: "1.0.19".into(),
                latest: "1.1.19".into(),
            }
        );
        let already: UpdateProgressEvent =
            serde_json::from_str(r#"{"event":"already_current","version":"1.1.19"}"#).unwrap();
        assert_eq!(
            already,
            UpdateProgressEvent::AlreadyCurrent {
                version: "1.1.19".into()
            }
        );
        let err: UpdateProgressEvent =
            serde_json::from_str(r#"{"event":"error","error":"checksum mismatch"}"#).unwrap();
        assert_eq!(
            err,
            UpdateProgressEvent::Error {
                error: "checksum mismatch".into()
            }
        );
        let success: UpdateProgressEvent =
            serde_json::from_str(r#"{"event":"success","version":"1.1.19"}"#).unwrap();
        assert_eq!(
            success,
            UpdateProgressEvent::Success {
                version: "1.1.19".into()
            }
        );
    }

    #[test]
    fn choose_model_cycles_and_points_to_mini_app_when_not_enabled() {
        let list = vec!["auto".to_string(), "chat".to_string()];
        assert_eq!(
            choose_model(&list, "auto", "toggle", "chat").unwrap(),
            "chat"
        );
        assert_eq!(choose_model(&list, "chat", "AUTO", "chat").unwrap(), "auto");
        let err = choose_model(&list, "auto", "gpt-9", "chat")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not enabled") && err.contains("t.me/aiworkersbot"),
            "{err}"
        );
        let err = choose_model(&[], "x", "toggle", "image")
            .unwrap_err()
            .to_string();
        assert!(err.contains("t.me/aiworkersbot"), "{err}");
    }

    #[test]
    fn proactive_toggle_adds_and_removes_single_job_per_chat() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().join("data");
        config.config_path = dir.path().join("config.toml");

        assert!(
            !with_proactive_state(settings_snapshot(&config, ""), &config, "7").proactive_enabled
        );
        assert!(set_proactive_for_telegram(&config, "n1", "7", Some(true)).unwrap());
        assert!(set_proactive_for_telegram(&config, "n1", "7", Some(true)).unwrap());
        let jobs = crate::cron::list_jobs(&config).unwrap();
        assert_eq!(jobs.len(), 1, "enabling twice keeps one job");
        assert_eq!(
            jobs[0].schedule,
            crate::cron::Schedule::AfterLastMessage {
                idle_minutes: PROACTIVE_IDLE_MINUTES
            }
        );
        assert!(
            with_proactive_state(settings_snapshot(&config, ""), &config, "7").proactive_enabled
        );
        assert!(
            !with_proactive_state(settings_snapshot(&config, ""), &config, "8").proactive_enabled
        );

        // `None` toggles: on -> off.
        assert!(!set_proactive_for_telegram(&config, "n1", "7", None).unwrap());
        assert!(crate::cron::list_jobs(&config).unwrap().is_empty());
    }

    #[test]
    fn pending_update_notice_roundtrip_is_consumed_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        let notice = PendingUpdateNotice {
            from: "1.0.19".into(),
            to: "1.1.19".into(),
            chat_id: "123".into(),
            thread_id: Some("9".into()),
            message_id: 42,
            channel_alias: "tg".into(),
            created_at_epoch: chrono::Utc::now().timestamp(),
        };
        save_pending_update_notice(&config, &notice).unwrap();
        assert!(take_pending_update_notice(&config, "other").is_none());
        let taken = take_pending_update_notice(&config, "tg").expect("notice");
        assert_eq!(taken.message_id, 42);
        assert!(take_pending_update_notice(&config, "tg").is_none());
    }

    #[test]
    fn pending_update_notice_drops_stale_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().to_path_buf();
        let notice = PendingUpdateNotice {
            from: "1.0.19".into(),
            to: "1.1.19".into(),
            chat_id: "123".into(),
            thread_id: None,
            message_id: 1,
            channel_alias: "tg".into(),
            created_at_epoch: chrono::Utc::now().timestamp() - 7 * 60 * 60,
        };
        save_pending_update_notice(&config, &notice).unwrap();
        assert!(take_pending_update_notice(&config, "tg").is_none());
    }

    #[tokio::test]
    async fn tool_calls_toggle_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.config_path = path.clone();
        assert!(!config.channels.show_tool_calls);

        let settings = apply_setting(&mut config, "tool_calls", "on")
            .await
            .unwrap();
        assert!(settings.show_tool_calls);
        assert!(config.channels.show_tool_calls);
    }

    #[tokio::test]
    async fn verbose_errors_toggle_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.config_path = path.clone();
        assert!(!config.channels.verbose_errors);

        let settings = apply_setting(&mut config, "verbose_errors", "toggle")
            .await
            .unwrap();
        assert!(settings.verbose_errors);
        assert!(config.channels.verbose_errors);

        let settings = apply_setting(&mut config, "verbose_errors", "off")
            .await
            .unwrap();
        assert!(!settings.verbose_errors);
        assert!(!config.channels.verbose_errors);
    }

    #[tokio::test]
    async fn msg_buffer_toggle_cycles_presets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.config_path = path.clone();
        config.channels.debounce_ms = 0;

        let s1 = apply_setting(&mut config, "msg_buffer", "toggle")
            .await
            .unwrap();
        assert_eq!(s1.message_buffer_secs, 3);
        assert_eq!(config.channels.debounce_ms, 3000);

        let s2 = apply_setting(&mut config, "msg_buffer", "toggle")
            .await
            .unwrap();
        assert_eq!(s2.message_buffer_secs, 30);
        assert_eq!(config.channels.debounce_ms, 30_000);
    }

    #[tokio::test]
    async fn voice_echo_toggle_persists_on_telegram_alias() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.config_path = path.clone();
        config.channels.telegram.insert(
            "tg".into(),
            neuro_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                echo_voice_transcript: true,
                ..Default::default()
            },
        );

        let settings = apply_setting_for_telegram(&mut config, "voice_echo", "off", Some("tg"))
            .await
            .unwrap();
        assert!(!settings.echo_voice_transcript);
        assert_eq!(settings.telegram_alias, "tg");
        assert!(!config.channels.telegram["tg"].echo_voice_transcript);
    }

    #[tokio::test]
    async fn rich_messages_toggle_switches_message_format_and_defaults_to_classic() {
        use neuro_config::schema::TelegramMessageFormat;
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.config_path = dir.path().join("config.toml");
        config.channels.telegram.insert(
            "tg".into(),
            neuro_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        assert!(!settings_snapshot_for_telegram(&config, "", Some("tg")).rich_messages);

        let on = apply_setting_for_telegram(&mut config, "rich_messages", "toggle", Some("tg"))
            .await
            .unwrap();
        assert!(on.rich_messages);
        assert_eq!(
            config.channels.telegram["tg"].message_format,
            TelegramMessageFormat::Rich
        );

        let off = apply_setting_for_telegram(&mut config, "rich_messages", "off", Some("tg"))
            .await
            .unwrap();
        assert!(!off.rich_messages);
        assert_eq!(
            config.channels.telegram["tg"].message_format,
            TelegramMessageFormat::Classic
        );
    }

    /// Build a config with a shared `telegram.tg` channel and two agents; the
    /// `owner` agent owns the channel (i.e. is active).
    fn config_with_two_agents(path: std::path::PathBuf, owner: &str) -> Config {
        use neuro_config::providers::{ChannelRef, ModelProviderRef};
        use neuro_config::schema::{AliasedAgentConfig, TelegramConfig};

        let mut config = Config {
            config_path: path,
            ..Default::default()
        };
        config.channels.telegram.insert(
            "tg".into(),
            TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        for alias in ["alpha", "beta"] {
            let channels = if alias == owner {
                vec![ChannelRef::from("telegram.tg")]
            } else {
                Vec::new()
            };
            config.agents.insert(
                alias.into(),
                AliasedAgentConfig {
                    enabled: true,
                    channels,
                    model_provider: ModelProviderRef::from("anthropic.default"),
                    ..Default::default()
                },
            );
        }
        config
    }

    #[test]
    fn active_agent_and_snapshot_reflect_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_two_agents(dir.path().join("config.toml"), "alpha");

        assert_eq!(
            active_agent_alias(&config, Some("tg")).as_deref(),
            Some("alpha")
        );

        let snap = agents_snapshot(&config, Some("tg"));
        assert_eq!(snap.len(), 2);
        // Sorted by alias: alpha first.
        assert_eq!(snap[0].alias, "alpha");
        assert!(snap[0].active);
        assert!(!snap[0].bound);
        assert_eq!(snap[1].alias, "beta");
        assert!(!snap[1].active);
        assert!(!snap[1].bound);
    }

    /// Regression: when agents exist but every one of them is bound to a
    /// *different* channel, the Telegram channel has no owner. `/mcp` used to
    /// fall back to the channel alias, which is never a key in `config.agents`,
    /// so the card silently vanished instead of reporting the problem.
    #[test]
    fn channel_bound_elsewhere_never_resolves_to_its_own_alias() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        // `alpha` owns a different Telegram bot; `telegram.tg` is unowned.
        config.agents.get_mut("alpha").unwrap().channels =
            vec![neuro_config::providers::ChannelRef::from("telegram.other")];

        assert_eq!(active_agent_alias(&config, Some("tg")), None);
        // The channel alias is not an agent alias, so it must not be returned.
        assert!(!config.agents.contains_key("tg"));
    }

    /// Regression: a disabled agent must not be picked as the channel owner, so
    /// `/mcp` reports "no agent" instead of building a card for a dead alias.
    #[test]
    fn disabled_agent_is_not_the_channel_owner() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        config.agents.get_mut("alpha").unwrap().enabled = false;
        // Keep a non-empty binding on the disabled agent so the runtime-default
        // fallback in `agent_for_channel` does not kick in.
        config.agents.get_mut("alpha").unwrap().channels =
            vec![neuro_config::providers::ChannelRef::from("telegram.tg")];

        assert_eq!(active_agent_alias(&config, Some("tg")), None);
    }

    /// The runtime default agent is the documented fallback when no agent
    /// declares any channel binding at all.
    #[test]
    fn unbound_agents_fall_back_to_runtime_default() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        for agent in config.agents.values_mut() {
            agent.channels.clear();
        }

        assert_eq!(
            active_agent_alias(&config, Some("tg")).as_deref(),
            Some("alpha")
        );
        assert_eq!(config.resolved_runtime_agent_alias(), Some("alpha"));
    }

    #[tokio::test]
    async fn set_active_agent_moves_channel_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");

        set_active_agent(&mut config, "beta", Some("tg"))
            .await
            .unwrap();

        assert_eq!(
            active_agent_alias(&config, Some("tg")).as_deref(),
            Some("beta")
        );
        // The channel ref is removed from alpha and added to beta — no duplicate.
        let alpha = &config.agents["alpha"];
        assert!(alpha.channels.iter().all(|c| c != "telegram.tg"));
        let beta = &config.agents["beta"];
        assert!(beta.channels.iter().any(|c| c == "telegram.tg"));
    }

    /// Regression: switching the active agent must survive a disk round-trip.
    ///
    /// `set_active_agent` writes `agents.<alias>.channels` through
    /// `set_prop_persistent` + `save_dirty`, which takes the *incremental*
    /// writer path when the file already exists. The incremental writer
    /// resolves each dotted segment against the in-memory table, so a
    /// map-keyed segment (`agents.<alias>`) must resolve verbatim. If it
    /// does not, the write is misclassified as a delete and the switch
    /// silently reverts on the next daemon restart — the exact symptom
    /// reported from the `/agents` card.
    #[tokio::test]
    async fn set_active_agent_survives_disk_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = config_with_two_agents(path.clone(), "alpha");

        // Seed an on-disk file so `save_dirty` takes the incremental path
        // instead of falling back to a full `save` (which would mask the bug).
        config.save().await.unwrap();
        assert!(path.exists());

        set_active_agent(&mut config, "beta", Some("tg"))
            .await
            .unwrap();

        // Re-read from disk: the switch must be durable. Parse the written
        // TOML directly rather than going through `load_or_init`, which
        // resolves its path from `NEURO_*` env vars and would not read this
        // tempdir.
        let written = std::fs::read_to_string(&path).unwrap();
        let reloaded: Config = toml::from_str(&written)
            .unwrap_or_else(|e| panic!("on-disk config must re-parse: {e}\n{written}"));
        assert_eq!(
            active_agent_alias(&reloaded, Some("tg")).as_deref(),
            Some("beta"),
            "active agent must survive a disk round-trip; on-disk file reads:\n{written}"
        );
        assert!(
            reloaded.agents["beta"]
                .channels
                .iter()
                .any(|c| c == "telegram.tg"),
            "beta must own telegram.tg on disk; got:\n{written}"
        );
        assert!(
            reloaded.agents["alpha"]
                .channels
                .iter()
                .all(|c| c != "telegram.tg"),
            "alpha must no longer own telegram.tg on disk; got:\n{written}"
        );
    }

    #[test]
    fn suggested_bot_username_sanitizes_and_suffixes() {
        assert_eq!(suggested_bot_username("n1"), "n1bot");
        assert_eq!(suggested_bot_username("Seller"), "sellerbot");
        assert_eq!(suggested_bot_username("Cool AI"), "cool_aibot");
        assert_eq!(suggested_bot_username("alreadybot"), "alreadybot");
        assert_eq!(suggested_bot_username(""), "agentbot");
        assert!(suggested_bot_username("n1").ends_with("bot"));
        assert!(suggested_bot_username(&"x".repeat(40)).len() <= 32);
    }

    #[test]
    fn managed_bot_url_uses_official_path() {
        let url = managed_bot_creation_url("MgrBot", "n1bot", "Cool Agent");
        assert_eq!(url, "https://t.me/newbot/MgrBot/n1bot?name=Cool+Agent");
    }

    #[test]
    fn unbound_agent_matches_suggested_username() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        assert_eq!(
            unbound_agent_for_suggested_bot(&config, "tg", "betabot").as_deref(),
            Some("beta")
        );
        assert_eq!(
            unbound_agent_for_suggested_bot(&config, "tg", "@BetaBot").as_deref(),
            Some("beta")
        );
        // alpha already owns the operator channel, not a dedicated bind target
        // via suggested name only when unbound — alpha has no dedicated bot,
        // so "alphabot" still matches alpha.
        assert_eq!(
            unbound_agent_for_suggested_bot(&config, "tg", "alphabot").as_deref(),
            Some("alpha")
        );
        assert!(unbound_agent_for_suggested_bot(&config, "tg", "nopebot").is_none());
    }

    #[tokio::test]
    async fn bind_dedicated_does_not_steal_operator_channel() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");

        bind_dedicated_telegram(&mut config, "beta", "tg", "123:ABC")
            .await
            .unwrap();

        assert_eq!(
            active_agent_alias(&config, Some("tg")).as_deref(),
            Some("alpha")
        );
        assert_eq!(
            dedicated_telegram_alias(&config, "beta", "tg").as_deref(),
            Some("beta")
        );
        assert!(config.channels.telegram["beta"].enabled);
        assert_eq!(config.channels.telegram["beta"].bot_token, "123:ABC");
        let alpha = &config.agents["alpha"];
        assert!(alpha.channels.iter().any(|c| c == "telegram.tg"));
        let beta = &config.agents["beta"];
        assert!(beta.channels.iter().any(|c| c == "telegram.beta"));
        assert!(beta.channels.iter().all(|c| c != "telegram.tg"));
        assert!(is_dedicated_telegram_channel(&config, "beta"));
        assert!(!is_dedicated_telegram_channel(&config, "tg"));
        let snap = agents_snapshot(&config, Some("tg"));
        let beta_row = snap.iter().find(|a| a.alias == "beta").unwrap();
        assert!(beta_row.bound);
        assert!(!beta_row.active);
    }

    #[test]
    fn self_named_sole_telegram_channel_is_operator_not_dedicated() {
        use neuro_config::providers::{ChannelRef, ModelProviderRef};
        use neuro_config::schema::{AliasedAgentConfig, TelegramConfig};

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            ..Default::default()
        };
        config.channels.telegram.insert(
            "1".into(),
            TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        config.agents.insert(
            "1".into(),
            AliasedAgentConfig {
                enabled: true,
                channels: vec![ChannelRef::from("telegram.1")],
                model_provider: ModelProviderRef::from("anthropic.default"),
                ..Default::default()
            },
        );
        config.agents.insert(
            "n1".into(),
            AliasedAgentConfig {
                enabled: true,
                channels: Vec::new(),
                model_provider: ModelProviderRef::from("anthropic.default"),
                ..Default::default()
            },
        );
        assert_eq!(operator_telegram_alias(&config).as_deref(), Some("1"));
        assert!(
            !is_dedicated_telegram_channel(&config, "1"),
            "lone telegram.1 owned by agent 1 is the operator"
        );
        assert!(!is_dedicated_telegram_channel(&config, "n1"));
    }

    #[tokio::test]
    async fn dedicated_bind_beside_self_named_operator() {
        use neuro_config::providers::{ChannelRef, ModelProviderRef};
        use neuro_config::schema::{AliasedAgentConfig, TelegramConfig};

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            ..Default::default()
        };
        config.channels.telegram.insert(
            "1".into(),
            TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        config.agents.insert(
            "1".into(),
            AliasedAgentConfig {
                enabled: true,
                channels: vec![ChannelRef::from("telegram.1")],
                model_provider: ModelProviderRef::from("anthropic.default"),
                ..Default::default()
            },
        );
        config.agents.insert(
            "n1".into(),
            AliasedAgentConfig {
                enabled: true,
                channels: Vec::new(),
                model_provider: ModelProviderRef::from("anthropic.default"),
                ..Default::default()
            },
        );

        bind_dedicated_telegram(&mut config, "n1", "1", "123:ABC")
            .await
            .unwrap();

        assert_eq!(operator_telegram_alias(&config).as_deref(), Some("1"));
        assert!(!is_dedicated_telegram_channel(&config, "1"));
        assert!(is_dedicated_telegram_channel(&config, "n1"));
    }

    #[tokio::test]
    async fn bind_self_named_operator_uses_agent_bot_slot() {
        use neuro_config::providers::{ChannelRef, ModelProviderRef};
        use neuro_config::schema::{AliasedAgentConfig, TelegramConfig};

        let dir = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: dir.path().join("config.toml"),
            ..Default::default()
        };
        config.channels.telegram.insert(
            "1".into(),
            TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        config.agents.insert(
            "1".into(),
            AliasedAgentConfig {
                enabled: true,
                channels: vec![ChannelRef::from("telegram.1")],
                model_provider: ModelProviderRef::from("anthropic.default"),
                ..Default::default()
            },
        );

        let slot = bind_dedicated_telegram(&mut config, "1", "1", "999:XYZ")
            .await
            .unwrap();
        assert_eq!(slot, "1_bot");
        assert_eq!(
            dedicated_telegram_alias(&config, "1", "1").as_deref(),
            Some("1_bot")
        );
        assert_eq!(operator_telegram_alias(&config).as_deref(), Some("1"));
        assert!(!is_dedicated_telegram_channel(&config, "1"));
        assert!(is_dedicated_telegram_channel(&config, "1_bot"));
        assert_eq!(config.channels.telegram["1"].bot_token, "tok");
        assert_eq!(config.channels.telegram["1_bot"].bot_token, "999:XYZ");
        let agent = &config.agents["1"];
        assert!(agent.channels.iter().any(|c| c == "telegram.1"));
        assert!(agent.channels.iter().any(|c| c == "telegram.1_bot"));
    }

    #[tokio::test]
    async fn onboard_telegram_binds_channel_and_authorizes_peer() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");

        let alias = attach_onboard_telegram(&mut config, "beta", "123:ABC", Some("6397769150"))
            .await
            .unwrap();

        assert_eq!(alias, "beta");
        assert!(config.channels.telegram["beta"].enabled);
        assert_eq!(config.channels.telegram["beta"].bot_token, "123:ABC");
        assert!(
            config.agents["beta"]
                .channels
                .iter()
                .any(|c| c == "telegram.beta")
        );
        let group = &config.peer_groups["telegram_beta"];
        assert_eq!(group.external_peers.len(), 1);
        assert_eq!(group.external_peers[0].as_str(), "6397769150");
        assert!(group.operator_peers.is_empty(), "must not grant host shell");
    }

    #[tokio::test]
    async fn active_agent_follows_selection_with_self_named_channel() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "beta");
        // Onboard layout: the only channel is named after the agent that owns it.
        config.channels.telegram.clear();
        config.channels.telegram.insert(
            "beta".into(),
            neuro_config::schema::TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        config.agents.get_mut("beta").unwrap().channels = vec!["telegram.beta".into()];

        assert_eq!(
            active_agent_alias(&config, Some("beta")).as_deref(),
            Some("beta")
        );
        set_active_agent(&mut config, "alpha", Some("beta"))
            .await
            .unwrap();
        assert_eq!(
            active_agent_alias(&config, Some("beta")).as_deref(),
            Some("alpha")
        );
        let snap = agents_snapshot(&config, Some("beta"));
        assert!(snap.iter().find(|a| a.alias == "alpha").unwrap().active);
        assert!(!snap.iter().find(|a| a.alias == "beta").unwrap().active);
    }

    #[tokio::test]
    async fn set_active_agent_keeps_dedicated_ref() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        bind_dedicated_telegram(&mut config, "beta", "tg", "123:ABC")
            .await
            .unwrap();

        set_active_agent(&mut config, "beta", Some("tg"))
            .await
            .unwrap();

        let beta = &config.agents["beta"];
        assert!(beta.channels.iter().any(|c| c == "telegram.tg"));
        assert!(beta.channels.iter().any(|c| c == "telegram.beta"));
        assert_eq!(
            dedicated_telegram_alias(&config, "beta", "tg").as_deref(),
            Some("beta")
        );
    }

    #[tokio::test]
    async fn unbind_dedicated_disables_channel_and_keeps_operator() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        bind_dedicated_telegram(&mut config, "beta", "tg", "123:ABC")
            .await
            .unwrap();
        unbind_dedicated_telegram(&mut config, "beta", "tg")
            .await
            .unwrap();

        assert!(dedicated_telegram_alias(&config, "beta", "tg").is_none());
        assert!(!config.channels.telegram["beta"].enabled);
        assert_eq!(
            active_agent_alias(&config, Some("tg")).as_deref(),
            Some("alpha")
        );
    }

    #[tokio::test]
    async fn create_agent_adds_inactive_agent_with_personality() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");

        let name = create_agent(
            &mut config,
            "gamma",
            None,
            Some("Custom soul body"),
            None,
            Some("tg"),
        )
        .await
        .unwrap();
        assert_eq!(name, "gamma");

        // Present, inactive (no channels), inherits the template provider.
        let gamma = &config.agents["gamma"];
        assert!(gamma.channels.is_empty());
        assert_eq!(gamma.model_provider.to_string(), "anthropic.default");
        assert_eq!(
            active_agent_alias(&config, Some("tg")).as_deref(),
            Some("alpha")
        );

        // Custom SOUL.md persisted; AGENTS.md rendered from the default template.
        let ws = config.agent_workspace_dir("gamma");
        assert_eq!(
            std::fs::read_to_string(ws.join("SOUL.md")).unwrap(),
            "Custom soul body"
        );
        assert!(ws.join("AGENTS.md").exists());
    }

    fn config_with_mcp_server(path: std::path::PathBuf) -> Config {
        use neuro_config::providers::{ChannelRef, ModelProviderRef};
        use neuro_config::schema::{AliasedAgentConfig, McpServerConfig, TelegramConfig};

        let mut config = Config {
            config_path: path,
            ..Default::default()
        };
        config.mcp.enabled = true;
        config.mcp.servers.push(McpServerConfig {
            name: "aiworkers".into(),
            env: {
                let mut env = std::collections::HashMap::new();
                env.insert("AIWORKERS_API_KEY".into(), "awp_testkey99".into());
                env
            },
            ..Default::default()
        });
        config.channels.telegram.insert(
            "tg".into(),
            TelegramConfig {
                enabled: true,
                bot_token: "tok".into(),
                ..Default::default()
            },
        );
        config.agents.insert(
            "alpha".into(),
            AliasedAgentConfig {
                enabled: true,
                channels: vec![ChannelRef::from("telegram.tg")],
                model_provider: ModelProviderRef::from("anthropic.default"),
                ..Default::default()
            },
        );
        config
    }

    #[tokio::test]
    async fn mcp_grant_then_revoke_round_trips_via_agent_bundle() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));

        assert!(config.mcp_servers_for_agent("alpha").is_empty());

        set_agent_mcp_server_grant(&mut config, "alpha", "aiworkers", true)
            .await
            .unwrap();
        let granted = config.mcp_servers_for_agent("alpha");
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].name, "aiworkers");
        assert_eq!(
            config.agents["alpha"].mcp_bundles,
            vec!["alpha".to_string()]
        );

        set_agent_mcp_enabled(&mut config, "alpha", false)
            .await
            .unwrap();
        assert!(config.mcp_servers_for_agent("alpha").is_empty());
        assert!(config.agents["alpha"].mcp_bundles.is_empty());
    }

    #[tokio::test]
    async fn mcp_grant_rejects_unknown_server() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        let err = set_agent_mcp_server_grant(&mut config, "alpha", "nope", true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown MCP server"));
    }

    #[tokio::test]
    async fn mcp_server_rows_surfaces_bundle_name_that_resolves_to_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        // A bundle referencing a name with no catalog entry and no
        // `[[mcp.servers]]` row: the grant drops it, the card must show it.
        config.mcp_bundles.insert(
            "alpha".into(),
            neuro_config::schema::McpBundleConfig {
                servers: vec!["elevenlabs".into()],
                exclude: Vec::new(),
            },
        );
        config.agents.get_mut("alpha").expect("alpha").mcp_bundles = vec!["alpha".into()];

        assert!(
            config.mcp_servers_for_agent("alpha").is_empty(),
            "grant stays fail-closed"
        );

        let rows = mcp_server_rows(&config, "alpha").await;
        let dead = rows
            .iter()
            .find(|r| r.name == "elevenlabs")
            .expect("dead bundle reference must appear in the card");
        assert!(dead.unresolved);
        assert!(!dead.granted);
        assert!(!dead.spawn_ready);
    }

    #[tokio::test]
    async fn mcp_server_rows_marks_resolved_server_as_not_unresolved() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_mcp_server(dir.path().join("config.toml"));
        let rows = mcp_server_rows(&config, "alpha").await;
        let aiworkers = rows
            .iter()
            .find(|r| r.name == "aiworkers")
            .expect("catalog server is always listed");
        assert!(!aiworkers.unresolved);
    }

    #[tokio::test]
    async fn ensure_catalog_aiworkers_does_not_materialize_launch_def() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.clear();

        let name = ensure_mcp_server(&mut config, "Нейросотрудники")
            .await
            .unwrap();
        assert_eq!(name, "aiworkers");
        assert!(
            config.mcp.servers.is_empty(),
            "catalog launch must not be copied into TOML"
        );
        let effective = config.effective_mcp_server("aiworkers").unwrap();
        assert_eq!(effective.command, "aiworkers-mcp");

        set_agent_mcp_server_grant(&mut config, "alpha", "aiworkers", true)
            .await
            .unwrap();
        assert_eq!(config.mcp_servers_for_agent("alpha")[0].name, "aiworkers");
    }

    #[tokio::test]
    async fn ensure_mcp_rejects_unknown_hosted_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.clear();
        let err = ensure_mcp_server(&mut config, "elevenlabs")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown MCP server"));
    }

    #[tokio::test]
    async fn catalog_aiworkers_grant_without_config_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.clear();
        set_agent_mcp_server_grant(&mut config, "alpha", "aiworkers", true)
            .await
            .unwrap();
        let granted = config.mcp_servers_for_agent("alpha");
        assert_eq!(granted.len(), 1);
        assert_eq!(granted[0].name, "aiworkers");
        assert_eq!(granted[0].command, "aiworkers-mcp");
        assert!(config.mcp.servers.is_empty());
    }

    #[tokio::test]
    async fn connect_mcp_server_secret_writes_overlay_env_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.clear();
        let name = connect_mcp_server_secret(&mut config, "aiworkers", "awp_testkey99")
            .await
            .unwrap();
        assert_eq!(name, "aiworkers");
        assert_eq!(config.mcp.servers.len(), 1);
        assert!(config.mcp.servers[0].command.is_empty());
        assert_eq!(
            config.mcp.servers[0]
                .env
                .get("AIWORKERS_API_KEY")
                .map(String::as_str),
            Some("awp_testkey99")
        );
        let effective = config.effective_mcp_server("aiworkers").unwrap();
        assert_eq!(effective.command, "aiworkers-mcp");
        assert_eq!(
            effective.env.get("AIWORKERS_API_KEY").map(String::as_str),
            Some("awp_testkey99")
        );
    }

    #[tokio::test]
    async fn connect_mcp_server_secret_reuses_provider_key_when_empty() {
        use neuro_config::schema::{AiworkersModelProviderConfig, ModelProviderConfig};

        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.clear();
        config.providers.models.aiworkers.insert(
            "default".into(),
            AiworkersModelProviderConfig {
                base: ModelProviderConfig {
                    api_key: Some("awp_from_llm_provider".into()),
                    ..Default::default()
                },
            },
        );

        let name = connect_mcp_server_secret(&mut config, "aiworkers", "  ")
            .await
            .unwrap();
        assert_eq!(name, "aiworkers");
        assert_eq!(
            config.mcp.servers[0]
                .env
                .get("AIWORKERS_API_KEY")
                .map(String::as_str),
            Some("awp_from_llm_provider"),
            "empty input must resolve the key from providers.models.aiworkers"
        );
    }

    #[tokio::test]
    async fn connect_mcp_server_secret_without_provider_key_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.clear();
        let err = connect_mcp_server_secret(&mut config, "aiworkers", "")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("aiworkers"),
            "error must name the provider family to configure: {err}"
        );
        assert!(config.mcp.servers.is_empty());
    }

    #[test]
    fn mcp_stdio_builtin_does_not_use_oauth() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_with_mcp_server(dir.path().join("config.toml"));
        assert!(!mcp_server_uses_oauth(&config, "aiworkers"));
        assert!(!mcp_server_uses_oauth(&config, "ghost-mcp"));
    }

    #[test]
    fn custom_http_server_uses_oauth() {
        use neuro_config::schema::{McpServerConfig, McpTransport};
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.push(McpServerConfig {
            name: "remote-fs".into(),
            transport: McpTransport::Http,
            url: Some("https://mcp.example.com/v1/mcp".into()),
            ..Default::default()
        });
        assert!(mcp_server_uses_oauth(&config, "remote-fs"));
    }

    #[tokio::test]
    async fn ensure_mcp_rejects_unknown_non_catalog_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        let err = ensure_mcp_server(&mut config, "nope").await.unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("unknown MCP server"));
        assert!(msg.contains("aiworkers"));
    }

    #[tokio::test]
    async fn update_mcp_server_rejects_unknown_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        let err = update_mcp_server(&mut config, "nope").await.unwrap_err();
        assert!(err.to_string().contains("unknown MCP server"));
    }

    #[tokio::test]
    async fn update_mcp_server_rejects_non_git_pinned_server() {
        use neuro_config::schema::{McpServerConfig, McpTransport};
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        config.mcp.servers.push(McpServerConfig {
            name: "remote-fs".into(),
            transport: McpTransport::Http,
            url: Some("https://mcp.example.com/v1/mcp".into()),
            ..Default::default()
        });
        let err = update_mcp_server(&mut config, "remote-fs")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no update mechanism"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn update_mcp_server_rejects_aiworkers_with_custom_command_override() {
        // An operator who already pointed `command` at their own binary is
        // managing it outside uv/git — `pinned_rev` is meaningless there.
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_mcp_server(dir.path().join("config.toml"));
        let row = config
            .mcp
            .servers
            .iter_mut()
            .find(|s| s.name == "aiworkers")
            .expect("config_with_mcp_server seeds an aiworkers row");
        row.command = "/opt/custom/aiworkers-mcp".into();
        let err = update_mcp_server(&mut config, "aiworkers")
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("no update mechanism"),
            "got: {err}"
        );
    }

    fn sign_telegram_init_data(bot_token: &str, pairs: &[(&str, &str)]) -> String {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        type HmacSha256 = Hmac<Sha256>;
        let mut sorted: Vec<(&str, &str)> = pairs.to_vec();
        sorted.sort_by(|a, b| a.0.cmp(b.0));
        let data_check_string = sorted
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut secret_mac = HmacSha256::new_from_slice(b"WebAppData").unwrap();
        secret_mac.update(bot_token.as_bytes());
        let secret = secret_mac.finalize().into_bytes();
        let mut mac = HmacSha256::new_from_slice(&secret).unwrap();
        mac.update(data_check_string.as_bytes());
        let hash = hex::encode(mac.finalize().into_bytes());
        let mut encoded: Vec<String> = pairs
            .iter()
            .map(|(k, v)| format!("{}={}", percent_encode_query(k), percent_encode_query(v)))
            .collect();
        encoded.push(format!("hash={hash}"));
        encoded.join("&")
    }

    #[test]
    fn telegram_webapp_init_data_round_trip() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let user = r#"{"id":6397769150,"first_name":"Op","username":"op"}"#;
        let init =
            sign_telegram_init_data("123:ABC", &[("auth_date", now.as_str()), ("user", user)]);
        let (id, username) = verify_telegram_webapp_init_data("123:ABC", &init, 600).unwrap();
        assert_eq!(id, "6397769150");
        assert_eq!(username.as_deref(), Some("op"));
        assert!(verify_telegram_webapp_init_data("999:WRONG", &init, 600).is_err());
    }

    #[test]
    fn telegram_webapp_allowlist_matches_id_or_username() {
        use neuro_config::multi_agent::{PeerGroupConfig, PeerUsername};
        let mut config = Config::default();
        config.peer_groups.insert(
            "ops".into(),
            PeerGroupConfig {
                channel: "telegram.tg".into(),
                external_peers: vec![PeerUsername::new("6397769150")],
                ..Default::default()
            },
        );
        assert!(telegram_webapp_user_allowed(
            &config,
            "tg",
            "6397769150",
            Some("op")
        ));
        assert!(!telegram_webapp_user_allowed(
            &config,
            "tg",
            "1",
            Some("op")
        ));
    }

    #[test]
    fn provider_key_connect_url_uses_signed_ticket_not_miniapp() {
        use neuro_config::multi_agent::{PeerGroupConfig, PeerUsername};
        let mut config = config_with_two_agents(
            std::path::PathBuf::from("/tmp/neuro-twa-test.toml"),
            "alpha",
        );
        assert!(provider_key_connect_url(&config, "alpha", "tg", "1").is_none());
        config.mcp.oauth_public_base_url = Some("http://katya.vps.webdock.cloud".into());
        config.peer_groups.insert(
            "ops".into(),
            PeerGroupConfig {
                channel: "telegram.tg".into(),
                external_peers: vec![PeerUsername::new("6397769150")],
                ..Default::default()
            },
        );
        assert!(
            provider_key_connect_url(&config, "alpha", "tg", "1").is_none(),
            "non-allowlisted telegram user must not get a connect URL"
        );
        let url = provider_key_connect_url(&config, "alpha", "tg", "6397769150").unwrap();
        assert!(url.starts_with("http://katya.vps.webdock.cloud/twa/provider-key/alpha?"));
        assert!(url.contains("t=v1."));
        assert!(!url.contains("\"url\""));
        let ticket = url
            .split("&t=")
            .nth(1)
            .and_then(|s| s.split('&').next())
            .map(percent_decode_query)
            .unwrap();
        let (user, agent) = authenticate_provider_key_ticket(&config, &ticket).unwrap();
        assert_eq!(user.id, "6397769150");
        assert_eq!(agent, "alpha");
        assert!(authenticate_provider_key_ticket(&config, "v1.tg.1.alpha.1.00").is_err());
    }

    #[test]
    fn mcp_key_ticket_binds_server_in_mac() {
        use neuro_config::multi_agent::{PeerGroupConfig, PeerUsername};
        let mut config = config_with_two_agents(
            std::path::PathBuf::from("/tmp/neuro-twa-mcp-test.toml"),
            "alpha",
        );
        config.mcp.oauth_public_base_url = Some("https://neuro.example.com".into());
        config.peer_groups.insert(
            "ops".into(),
            PeerGroupConfig {
                channel: "telegram.tg".into(),
                external_peers: vec![PeerUsername::new("6397769150")],
                ..Default::default()
            },
        );
        let url = mcp_key_connect_url(&config, "alpha", "aiworkers", "tg", "6397769150").unwrap();
        assert!(url.contains("/twa/mcp-key/aiworkers"));
        assert!(url.contains("t=mcp1."));
        let ticket = url
            .split("&t=")
            .nth(1)
            .and_then(|s| s.split('&').next())
            .map(percent_decode_query)
            .unwrap();
        let (user, agent, server) = authenticate_mcp_key_ticket(&config, &ticket).unwrap();
        assert_eq!(user.id, "6397769150");
        assert_eq!(agent, "alpha");
        assert_eq!(server, "aiworkers");
        assert!(authenticate_mcp_key_ticket(&config, "mcp1.tg.1.alpha.aiworkers.1.00").is_err());
        let swapped = ticket.replace(".aiworkers.", ".ghost-mcp.");
        assert_ne!(swapped, ticket);
        assert!(authenticate_mcp_key_ticket(&config, &swapped).is_err());
    }

    #[test]
    fn mcp_key_connect_url_falls_back_to_gateway_origin() {
        use neuro_config::multi_agent::{PeerGroupConfig, PeerUsername};
        let mut config = config_with_two_agents(
            std::path::PathBuf::from("/tmp/neuro-twa-mcp-origin-test.toml"),
            "alpha",
        );
        config.mcp.oauth_public_base_url = None;
        config.gateway.host = "127.0.0.1".into();
        config.gateway.port = 42617;
        config.peer_groups.insert(
            "ops".into(),
            PeerGroupConfig {
                channel: "telegram.tg".into(),
                external_peers: vec![PeerUsername::new("6397769150")],
                ..Default::default()
            },
        );
        let url = mcp_key_connect_url(&config, "alpha", "aiworkers", "tg", "6397769150").unwrap();
        assert!(
            url.starts_with("http://127.0.0.1:42617/twa/mcp-key/aiworkers"),
            "gateway origin must stand in when oauth_public_base_url is unset: {url}"
        );

        config.mcp.oauth_public_base_url = Some("https://neuro.example.com".into());
        let url = mcp_key_connect_url(&config, "alpha", "aiworkers", "tg", "6397769150").unwrap();
        assert!(url.starts_with("https://neuro.example.com/twa/mcp-key/aiworkers"));
    }

    #[test]
    fn telegram_in_app_browser_ua_detects_official_clients() {
        assert!(is_telegram_in_app_browser(
            "Mozilla/5.0 (Linux; Android 13) Chrome/122.0.0.0 Mobile Safari/537.36 Telegram-Android/11.2.0"
        ));
        assert!(is_telegram_in_app_browser(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 Mobile/15E148 Telegram"
        ));
        assert!(is_telegram_in_app_browser(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/122.0.0.0 Safari/537.36 TelegramDesktop/5.8.3"
        ));
        assert!(!is_telegram_in_app_browser(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/122.0.0.0 Safari/537.36"
        ));
        assert!(!is_telegram_in_app_browser(""));
    }

    #[tokio::test]
    async fn connect_provider_api_key_defaults_to_aiworkers() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        let dotted =
            connect_provider_api_key(&mut config, "alpha", None, None, "sk-test-knopka-key", None)
                .await
                .unwrap();
        assert_eq!(dotted, "aiworkers.default");
        assert_eq!(
            config.agents["alpha"].model_provider.to_string(),
            "aiworkers.default"
        );
        assert!(agent_provider_has_key(&config, "alpha"));
        let stored = config
            .providers
            .models
            .find("aiworkers", "default")
            .and_then(|b| b.api_key.clone())
            .expect("aiworkers.default.api_key");
        assert!(!stored.is_empty());
    }

    #[tokio::test]
    async fn connect_provider_api_key_rejects_unknown_family() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config_with_two_agents(dir.path().join("config.toml"), "alpha");
        let err = connect_provider_api_key(
            &mut config,
            "alpha",
            Some("not-a-family"),
            None,
            "sk-test-key",
            None,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("unknown model provider family"));
    }

    #[tokio::test]
    async fn agent_security_edits_risk_profile_lists_and_switches() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().join("data");
        config.config_path = dir.path().join("config.toml");
        neuro_config::alias_refs::create_map_key_checked(&mut config, "agents", "bob").unwrap();
        connect_provider_api_key(
            &mut config,
            "bob",
            Some("aiworkers"),
            Some("bob"),
            "sk-test-12345678",
            Some("m1"),
        )
        .await
        .unwrap();

        neuro_config::alias_refs::create_map_key_checked(&mut config, "risk_profiles", "default")
            .unwrap();
        config
            .set_prop_persistent("agents.bob.risk_profile", "default")
            .unwrap();

        let view = security_view(&config, "bob");
        assert_eq!(view.profile, "default");
        assert_eq!(view.level, "supervised");

        let before = security_list(&config, "bob", "cmd").unwrap().len();
        assert_eq!(
            security_list_add(&mut config, "bob", "cmd", "zzcmd, zzcmd2")
                .await
                .unwrap(),
            2
        );
        assert_eq!(
            security_list_add(&mut config, "bob", "cmd", "zzcmd")
                .await
                .unwrap(),
            0
        );
        let list = security_list(&config, "bob", "cmd").unwrap();
        assert_eq!(list.len(), before + 2);
        let idx = list.iter().position(|c| c == "zzcmd").unwrap();
        assert_eq!(
            security_list_remove(&mut config, "bob", "cmd", idx)
                .await
                .unwrap(),
            "zzcmd"
        );
        assert!(
            security_list_add(&mut config, "bob", "cmd", "has space")
                .await
                .is_err()
        );

        set_security_value(&mut config, "bob", "level", "full")
            .await
            .unwrap();
        set_security_value(&mut config, "bob", "ws", "false")
            .await
            .unwrap();
        let view = security_view(&config, "bob");
        assert_eq!(view.level, "full");
        assert!(view.bools.iter().any(|(k, _, v)| *k == "ws" && !*v));
        assert!(
            set_security_value(&mut config, "bob", "level", "root")
                .await
                .is_err()
        );
        assert!(security_change_is_risky("level", "full"));
        assert!(!security_change_is_risky("ws", "true"));
    }

    #[tokio::test]
    async fn agent_config_tab_lists_edits_and_pins() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.data_dir = dir.path().join("data");
        config.config_path = dir.path().join("config.toml");
        neuro_config::alias_refs::create_map_key_checked(&mut config, "agents", "bob").unwrap();

        let fields = agent_config_fields(&config, "bob");
        assert!(fields.iter().any(|f| f.field == "enabled"), "{fields:?}");
        assert!(
            !fields
                .iter()
                .any(|f| f.field == "model_provider" || f.field == "channels"),
            "advanced fields stay hidden"
        );
        assert!(
            set_agent_config_value(&mut config, "bob", "nope", "x")
                .await
                .is_err()
        );
        connect_provider_api_key(
            &mut config,
            "bob",
            Some("aiworkers"),
            Some("bob"),
            "sk-test-12345678",
            Some("m1"),
        )
        .await
        .unwrap();
        set_agent_config_value(&mut config, "bob", "enabled", "false")
            .await
            .unwrap();
        assert!(!config.agents["bob"].enabled);

        assert_eq!(agent_provider_ref(&config, "bob"), "aiworkers.bob");
        let reference = set_agent_provider_model(&mut config, "bob", "m2")
            .await
            .unwrap();
        assert_eq!(reference, "aiworkers.bob");
        assert_eq!(keyed_providers(&config, "bob")[0].model, "m2");
        assert!(
            pin_agent_provider(&mut config, "bob", "aiworkers.missing")
                .await
                .is_err()
        );
    }
}

#[cfg(test)]
mod external_bot_tests {
    use super::*;

    #[test]
    fn parses_username_forms() {
        for ok in [
            "@Some_bot",
            "t.me/Some_bot",
            "https://t.me/Some_bot",
            "http://telegram.me/Some_bot?start=x",
            "https://t.me/@Some_bot/",
            "  @Some_bot ",
        ] {
            assert_eq!(
                parse_external_bot_ref(ok).as_deref(),
                Some("Some_bot"),
                "{ok}"
            );
        }
    }

    #[test]
    fn rejects_non_bots_and_invites() {
        for bad in [
            "salesbot",
            "Маркетолог",
            "@alice",
            "@bot",
            "@a b_bot",
            "https://t.me/+AbCdEf",
            "https://t.me/joinchat/xyz",
            "https://example.com/some_bot",
            "",
        ] {
            assert_eq!(parse_external_bot_ref(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn add_list_remove_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config {
            config_path: tmp.path().join("config.toml"),
            ..Config::default()
        };
        let bot = add_external_bot(&mut config, "@Friend_Bot").await.unwrap();
        assert_eq!(bot.url(), "https://t.me/Friend_Bot");
        assert!(
            add_external_bot(&mut config, "t.me/friend_bot")
                .await
                .is_err()
        );
        assert_eq!(external_bots_snapshot(&config).len(), 1);
        assert!(
            config.agents.is_empty(),
            "external bot must not become an agent"
        );
        remove_external_bot(&mut config, &bot.alias).await.unwrap();
        assert!(external_bots_snapshot(&config).is_empty());
        assert!(remove_external_bot(&mut config, &bot.alias).await.is_err());
    }
}

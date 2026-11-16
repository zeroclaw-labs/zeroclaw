//! Telegram `/task` — paginated cron job browser with an optional LLM overview.

use super::{CronJob, JobType, Schedule, list_jobs};
use anyhow::{Context, Result};
use neuro_config::schema::{BotUiLanguage, Config};
use neuro_providers::{ModelProviderRuntimeOptions, create_resilient_model_provider_from_ref};
use std::time::Duration;

const TELEGRAM_TEXT_LIMIT: usize = 3900;

#[derive(Debug, Clone)]
pub struct CronTaskPage {
    pub text: String,
    pub keyboard: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskNav {
    Refresh,
    Goto(usize),
}

/// Parse inline-keyboard callback data (`task:n:0`, `task:p:2`, `task:r:0`).
pub fn parse_task_callback(data: &str) -> Option<TaskNav> {
    let rest = data.strip_prefix("task:")?;
    if rest.starts_with("r:") || rest == "r" {
        return Some(TaskNav::Refresh);
    }
    let (dir, page_str) = rest.split_once(':')?;
    let page: usize = page_str.parse().ok()?;
    match dir {
        "n" => Some(TaskNav::Goto(page.saturating_add(1))),
        "p" => Some(TaskNav::Goto(page.saturating_sub(1))),
        "g" => Some(TaskNav::Goto(page)),
        _ => None,
    }
}

fn labels(lang: BotUiLanguage) -> TaskLabels {
    match lang {
        BotUiLanguage::Ru => TaskLabels {
            title: "📋 Задачи cron",
            scheduler_off: "⏸ Планировщик выключен (<code>scheduler.enabled=false</code>).",
            empty: "Нет запланированных задач.\n\nДобавьте через <code>neuro cron add</code> или инструмент <code>cron_add</code>.",
            overview: "Обзор",
            job_page: "Задача",
            of: "из",
            enabled: "включена",
            disabled: "выключена",
            next: "Следующий запуск",
            last: "Последний запуск",
            never: "никогда",
            status: "Статус",
            agent: "Агент",
            schedule: "Расписание",
            command: "Команда",
            prompt: "Промпт",
            delivery: "Доставка",
            ai_heading: "🤖 Сводка",
            ai_unavailable: "AI-сводка недоступна (нет настроенного агента или провайдера).",
            stats_total: "Всего",
            stats_enabled: "активных",
            stats_disabled: "выключено",
            stats_failed: "с ошибкой в последнем запуске",
            prev: "◀️",
            next_btn: "▶️",
            refresh: "🔄",
        },
        BotUiLanguage::Uk => TaskLabels {
            title: "📋 Завдання cron",
            scheduler_off: "⏸ Планувальник вимкнено (<code>scheduler.enabled=false</code>).",
            empty: "Немає запланованих завдань.\n\nДодайте через <code>neuro cron add</code> або інструмент <code>cron_add</code>.",
            overview: "Огляд",
            job_page: "Завдання",
            of: "з",
            enabled: "увімкнено",
            disabled: "вимкнено",
            next: "Наступний запуск",
            last: "Останній запуск",
            never: "ніколи",
            status: "Статус",
            agent: "Агент",
            schedule: "Розклад",
            command: "Команда",
            prompt: "Промпт",
            delivery: "Доставка",
            ai_heading: "🤖 Зведення",
            ai_unavailable: "AI-зведення недоступне (немає налаштованого агента або провайдера).",
            stats_total: "Усього",
            stats_enabled: "активних",
            stats_disabled: "вимкнено",
            stats_failed: "з помилкою в останньому запуску",
            prev: "◀️",
            next_btn: "▶️",
            refresh: "🔄",
        },
        BotUiLanguage::En => TaskLabels {
            title: "📋 Cron tasks",
            scheduler_off: "⏸ Scheduler is disabled (<code>scheduler.enabled=false</code>).",
            empty: "No scheduled jobs.\n\nAdd one via <code>neuro cron add</code> or the <code>cron_add</code> tool.",
            overview: "Overview",
            job_page: "Task",
            of: "of",
            enabled: "enabled",
            disabled: "disabled",
            next: "Next run",
            last: "Last run",
            never: "never",
            status: "Status",
            agent: "Agent",
            schedule: "Schedule",
            command: "Command",
            prompt: "Prompt",
            delivery: "Delivery",
            ai_heading: "🤖 Summary",
            ai_unavailable: "AI summary unavailable (no configured agent or provider).",
            stats_total: "Total",
            stats_enabled: "enabled",
            stats_disabled: "disabled",
            stats_failed: "failed last run",
            prev: "◀️",
            next_btn: "▶️",
            refresh: "🔄",
        },
    }
}

struct TaskLabels {
    title: &'static str,
    scheduler_off: &'static str,
    empty: &'static str,
    overview: &'static str,
    job_page: &'static str,
    of: &'static str,
    enabled: &'static str,
    disabled: &'static str,
    next: &'static str,
    last: &'static str,
    never: &'static str,
    status: &'static str,
    agent: &'static str,
    schedule: &'static str,
    command: &'static str,
    prompt: &'static str,
    delivery: &'static str,
    ai_heading: &'static str,
    ai_unavailable: &'static str,
    stats_total: &'static str,
    stats_enabled: &'static str,
    stats_disabled: &'static str,
    stats_failed: &'static str,
    prev: &'static str,
    next_btn: &'static str,
    refresh: &'static str,
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub fn format_schedule(schedule: &Schedule) -> String {
    match schedule {
        Schedule::Cron { expr, tz: Some(tz) } => format!("cron {expr} ({tz})"),
        Schedule::Cron { expr, tz: None } => format!("cron {expr}"),
        Schedule::At { at } => format!("at {}", at.to_rfc3339()),
        Schedule::Every { every_ms } => format!("every {}s", every_ms / 1000),
        Schedule::AfterRestart { after_seconds } => format!("after restart +{after_seconds}s"),
        Schedule::AfterLastMessage { idle_minutes } => {
            format!("{idle_minutes}min after last message")
        }
    }
}

fn deterministic_stats(jobs: &[CronJob], lang: BotUiLanguage) -> String {
    let l = labels(lang);
    let enabled = jobs.iter().filter(|j| j.enabled).count();
    let disabled = jobs.len().saturating_sub(enabled);
    let failed = jobs
        .iter()
        .filter(|j| {
            j.last_status.as_deref().is_some_and(|s| {
                !s.eq_ignore_ascii_case("ok") && !s.eq_ignore_ascii_case("success")
            })
        })
        .count();
    let mut out = format!(
        "📌 {l_stats}: <b>{}</b> ({enabled} {l_en}, {disabled} {l_dis}",
        jobs.len(),
        l_stats = l.stats_total,
        l_en = l.stats_enabled,
        l_dis = l.stats_disabled,
    );
    if failed > 0 {
        out.push_str(&format!(", {failed} {fail}", fail = l.stats_failed));
    }
    out.push(')');
    if let Some(next_job) = jobs.iter().filter(|j| j.enabled).min_by_key(|j| j.next_run) {
        let name = next_job
            .name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&next_job.id);
        out.push_str(&format!(
            "\n⏭ {next_l}: <code>{}</code> — {}",
            html_escape(name),
            next_job.next_run.format("%Y-%m-%d %H:%M UTC"),
            next_l = l.next,
        ));
    }
    out
}

fn job_title(job: &CronJob) -> String {
    job.name
        .as_deref()
        .filter(|n| !n.is_empty())
        .unwrap_or(&job.id)
        .to_string()
}

fn format_job_detail(job: &CronJob, lang: BotUiLanguage) -> String {
    let l = labels(lang);
    let state = if job.enabled { l.enabled } else { l.disabled };
    let last_run = job
        .last_run
        .map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
        .unwrap_or_else(|| l.never.to_string());
    let last_status = job.last_status.as_deref().unwrap_or("—");
    let job_type = match job.job_type {
        JobType::Shell => "shell",
        JobType::Agent => "agent",
    };

    let mut out = format!(
        "<b>{}</b> · {state}\n\
         <code>{}</code> · {job_type}\n\n\
         🤖 {agent}: <code>{}</code>\n\
         🗓 {sched}: <code>{}</code>\n\
         ⏭ {next}: <code>{}</code>\n\
         🕐 {last}: <code>{last_run}</code>\n\
         📊 {status}: <code>{}</code>\n",
        html_escape(&job_title(job)),
        html_escape(&job.id),
        html_escape(&job.agent_alias),
        html_escape(&format_schedule(&job.schedule)),
        job.next_run.format("%Y-%m-%d %H:%M UTC"),
        html_escape(last_status),
        agent = l.agent,
        sched = l.schedule,
        next = l.next,
        last = l.last,
        status = l.status,
    );

    if !job.command.is_empty() {
        out.push_str(&format!(
            "\n💻 {cmd}: <code>{}</code>",
            html_escape(&truncate(&job.command, 500)),
            cmd = l.command,
        ));
    }
    if let Some(prompt) = &job.prompt {
        out.push_str(&format!(
            "\n📝 {prompt_l}: <code>{}</code>",
            html_escape(&truncate(prompt, 500)),
            prompt_l = l.prompt,
        ));
    }
    if job.delivery.mode != "none" {
        let channel = job.delivery.channel.as_deref().unwrap_or("—");
        let to = job.delivery.to.as_deref().unwrap_or("—");
        out.push_str(&format!(
            "\n📣 {del}: <code>{}</code> → <code>{}</code>",
            html_escape(channel),
            html_escape(to),
            del = l.delivery,
        ));
    }
    if let Some(output) = &job.last_output {
        out.push_str(&format!(
            "\n\n<b>last output</b>\n<pre>{}</pre>",
            html_escape(&truncate(output, 800))
        ));
    }
    out
}

fn page_count(jobs: &[CronJob]) -> usize {
    if jobs.is_empty() { 1 } else { 1 + jobs.len() }
}

fn task_keyboard(page: usize, total_pages: usize, lang: BotUiLanguage) -> serde_json::Value {
    let l = labels(lang);
    let mut row: Vec<serde_json::Value> = Vec::new();
    if page > 0 {
        row.push(serde_json::json!({
            "text": l.prev,
            "callback_data": format!("task:p:{page}"),
        }));
    }
    if page == 0 {
        row.push(serde_json::json!({
            "text": l.refresh,
            "callback_data": format!("task:r:{page}"),
        }));
    }
    if page + 1 < total_pages {
        row.push(serde_json::json!({
            "text": l.next_btn,
            "callback_data": format!("task:n:{page}"),
        }));
    }
    if row.is_empty() {
        serde_json::json!({ "inline_keyboard": [] })
    } else {
        serde_json::json!({ "inline_keyboard": [row] })
    }
}

fn clamp_page(page: usize, total_pages: usize) -> usize {
    if total_pages == 0 {
        0
    } else {
        page.min(total_pages - 1)
    }
}

/// Build a paginated cron task card. Page 0 = stats + optional AI summary; pages 1..N = jobs.
pub fn build_cron_task_page(
    jobs: &[CronJob],
    lang: BotUiLanguage,
    page: usize,
    ai_summary: Option<&str>,
) -> CronTaskPage {
    let l = labels(lang);
    let total_pages = page_count(jobs);
    let page = clamp_page(page, total_pages);

    let footer = if total_pages <= 1 {
        String::new()
    } else {
        format!(
            "\n\n<i>{section} {cur} {of} {total}</i>",
            section = if page == 0 { l.overview } else { l.job_page },
            cur = page + 1,
            of = l.of,
            total = total_pages,
        )
    };

    let body = if jobs.is_empty() {
        l.empty.to_string()
    } else if page == 0 {
        let mut text = format!(
            "{title}\n\n{stats}",
            title = l.title,
            stats = deterministic_stats(jobs, lang),
        );
        text.push_str("\n\n");
        text.push_str(l.ai_heading);
        text.push('\n');
        match ai_summary {
            Some(s) if !s.trim().is_empty() => text.push_str(s.trim()),
            Some(_) => text.push_str(l.ai_unavailable),
            None => {}
        }
        text
    } else {
        let job = &jobs[page - 1];
        format!(
            "{title}\n\n{detail}",
            title = l.title,
            detail = format_job_detail(job, lang),
        )
    };

    let mut text = format!("{body}{footer}");
    if text.len() > TELEGRAM_TEXT_LIMIT {
        text.truncate(TELEGRAM_TEXT_LIMIT.saturating_sub(20));
        text.push_str("\n… [truncated]");
    }

    CronTaskPage {
        text,
        keyboard: task_keyboard(page, total_pages, lang),
    }
}

fn jobs_digest_for_llm(jobs: &[CronJob]) -> String {
    let rows: Vec<serde_json::Value> = jobs
        .iter()
        .map(|j| {
            serde_json::json!({
                "id": j.id,
                "name": j.name,
                "type": j.job_type,
                "enabled": j.enabled,
                "agent": j.agent_alias,
                "schedule": format_schedule(&j.schedule),
                "next_run": j.next_run.to_rfc3339(),
                "last_run": j.last_run.map(|t| t.to_rfc3339()),
                "last_status": j.last_status,
            })
        })
        .collect();
    serde_json::to_string(&rows).unwrap_or_else(|_| "[]".into())
}

fn summary_system_prompt(lang: BotUiLanguage) -> &'static str {
    match lang {
        BotUiLanguage::Ru => {
            "Ты ops-ассистент. Дай краткую сводку (3–5 пунктов) по списку cron-задач JSON. \
             Отметь ближайшие запуски, выключенные задачи, ошибки последних запусков и перегрузку расписания. \
             Пиши только сводку, без вводных фраз. Язык: русский."
        }
        BotUiLanguage::Uk => {
            "Ти ops-асистент. Дай коротке зведення (3–5 пунктів) за списком cron-завдань JSON. \
             Відзнач найближчі запуски, вимкнені завдання, помилки останніх запусків і перевантаження розкладу. \
             Пиши лише зведення, без вступів. Мова: українська."
        }
        BotUiLanguage::En => {
            "You are an ops assistant. Give a brief summary (3–5 bullets) of the cron job JSON list. \
             Note upcoming runs, disabled jobs, recent failures, and schedule density. \
             Output only the summary, no preamble. Language: English."
        }
    }
}

fn pick_llm_route(config: &Config) -> Option<(String, String)> {
    let (alias, agent) = config.agents.iter().find(|(_, a)| a.enabled)?;
    let provider_ref = agent.model_provider.to_string();
    let (_, _, entry) = config.resolved_model_provider_for_agent(alias)?;
    let model = entry.model.clone().filter(|m| !m.trim().is_empty())?;
    Some((provider_ref, model))
}

/// Generate an LLM overview of cron jobs (best-effort; returns None on failure).
pub async fn generate_cron_ai_summary(
    config: &Config,
    jobs: &[CronJob],
    lang: BotUiLanguage,
) -> Option<String> {
    if jobs.is_empty() {
        return None;
    }
    let (provider_ref, model) = pick_llm_route(config)?;
    let reliability = config.reliability.clone();
    let options = ModelProviderRuntimeOptions::default();
    let provider = create_resilient_model_provider_from_ref(
        config,
        &provider_ref,
        None,
        None,
        &reliability,
        &options,
    )
    .ok()?;

    let digest = jobs_digest_for_llm(jobs);
    let message = format!("Cron jobs:\n{digest}");

    let result = tokio::time::timeout(
        Duration::from_secs(25),
        provider.chat_with_system(
            Some(summary_system_prompt(lang)),
            &message,
            &model,
            Some(0.2),
        ),
    )
    .await
    .ok()?
    .ok()?;

    Some(truncate(&result, 1200))
}

/// Load jobs and build the requested page (without AI on non-zero pages unless provided).
pub fn cron_task_page_from_config(
    config: &Config,
    lang: BotUiLanguage,
    page: usize,
    ai_summary: Option<&str>,
) -> Result<CronTaskPage> {
    if !config.scheduler.enabled {
        let l = labels(lang);
        return Ok(CronTaskPage {
            text: format!("{}\n\n{}", l.title, l.scheduler_off),
            keyboard: serde_json::json!({ "inline_keyboard": [] }),
        });
    }
    let jobs = list_jobs(config).context("list cron jobs")?;
    Ok(build_cron_task_page(&jobs, lang, page, ai_summary))
}

/// Full `/task` flow for page 0 including AI summary.
pub async fn cron_task_page_with_ai(
    config: &Config,
    lang: BotUiLanguage,
    page: usize,
) -> Result<CronTaskPage> {
    if !config.scheduler.enabled {
        return cron_task_page_from_config(config, lang, page, None);
    }
    let jobs = list_jobs(config).context("list cron jobs")?;
    let ai = if page == 0 {
        generate_cron_ai_summary(config, &jobs, lang).await
    } else {
        None
    };
    Ok(build_cron_task_page(&jobs, lang, page, ai.as_deref()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_task_navigation_callbacks() {
        assert_eq!(parse_task_callback("task:n:0"), Some(TaskNav::Goto(1)));
        assert_eq!(parse_task_callback("task:p:2"), Some(TaskNav::Goto(1)));
        assert_eq!(parse_task_callback("task:r:0"), Some(TaskNav::Refresh));
        assert!(parse_task_callback("settings:refresh").is_none());
    }

    #[test]
    fn empty_jobs_overview_page() {
        let page = build_cron_task_page(&[], BotUiLanguage::Ru, 0, None);
        assert!(page.text.contains("Нет запланированных"));
    }

    #[test]
    fn pagination_keyboard_has_next_on_overview() {
        let jobs = vec![sample_job("a"), sample_job("b")];
        let page = build_cron_task_page(&jobs, BotUiLanguage::En, 0, Some("All good."));
        let rows = page.keyboard["inline_keyboard"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        let buttons = rows[0].as_array().unwrap();
        assert!(buttons.iter().any(|b| b["callback_data"] == "task:n:0"));
    }

    fn sample_job(id: &str) -> CronJob {
        CronJob {
            id: id.into(),
            expression: "0 9 * * *".into(),
            schedule: Schedule::Cron {
                expr: "0 9 * * *".into(),
                tz: None,
            },
            command: "echo hi".into(),
            prompt: None,
            name: Some(format!("Job {id}")),
            job_type: JobType::Shell,
            session_target: Default::default(),
            model: None,
            agent_alias: "n1".into(),
            enabled: true,
            delivery: Default::default(),
            delete_after_run: false,
            allowed_tools: None,
            uses_memory: true,
            shell_output_format: Default::default(),
            source: "test".into(),
            created_at: chrono::Utc::now(),
            next_run: chrono::Utc::now(),
            last_run: None,
            last_status: None,
            last_output: None,
        }
    }
}

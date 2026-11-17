//! Telegram `/knopka` — inline keyboard of user workspace skills.

use crate::skills::{Skill, load_skills_for_agent, load_skills_from_directory};
use neuro_config::schema::{BotUiLanguage, Config};
use std::path::Path;

const SKILLS_PER_PAGE: usize = 8;
const TELEGRAM_COMMAND_NAME_MAX_LEN: usize = 32;
const CALLBACK_PREFIX: &str = "knopka:";

#[derive(Debug, Clone)]
pub struct KnopkaPage {
    pub text: String,
    pub keyboard: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnopkaAction {
    ShowHelp,
    Menu(usize),
    NextPage(usize),
    PrevPage(usize),
    RunSkill(String),
}

/// Sanitize a skill name into a Telegram-safe slug (matches bot command names).
pub fn sanitize_skill_slug(raw: &str) -> String {
    let mut result = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            result.push(lower);
        } else if !result.ends_with('_') {
            result.push('_');
        }
    }
    let trimmed = result.trim_matches('_');
    if trimmed.len() <= TELEGRAM_COMMAND_NAME_MAX_LEN {
        trimmed.to_string()
    } else {
        trimmed[..TELEGRAM_COMMAND_NAME_MAX_LEN]
            .trim_end_matches('_')
            .to_string()
    }
}

/// Skills every workspace starts with: `(directory, SKILL.md)`. The first one
/// teaches the agent to author further skills and doubles as their template.
const DEFAULT_SKILLS: &[(&str, &str)] = &[(
    "create-skill",
    include_str!("knopka_defaults/create-skill.md"),
)];

/// Write the default skills into `workspace/skills/` when their `SKILL.md` is
/// missing. Existing files are never touched, so user edits survive.
pub fn ensure_default_skills(workspace_dir: &Path) {
    for (dir, body) in DEFAULT_SKILLS {
        let skill_dir = workspace_dir.join("skills").join(dir);
        let manifest = skill_dir.join("SKILL.md");
        if manifest.exists() {
            continue;
        }
        if std::fs::create_dir_all(&skill_dir).is_ok() {
            let _ = std::fs::write(&manifest, body);
        }
    }
}

/// Load skills authored under `workspace/skills/` (user workspace only),
/// seeding the default skills first.
pub fn load_user_workspace_skills(workspace_dir: &Path, allow_scripts: bool) -> Vec<Skill> {
    ensure_default_skills(workspace_dir);
    let skills_dir = workspace_dir.join("skills");
    load_skills_from_directory(&skills_dir, allow_scripts).0
}

/// Skills behind the `/knopka` buttons for one agent.
///
/// Seeds the default skills, then, when the owning agent is known, returns what
/// that agent actually loads (workspace plus assigned or implicit-default
/// bundles) through the canonical resolver, minus built-in, open-skills and
/// plugin skills, which are not user-authored buttons. Without an agent or
/// config it falls back to [`load_user_workspace_skills`].
pub fn load_agent_button_skills(
    config: Option<&Config>,
    agent_alias: Option<&str>,
    workspace_dir: &Path,
    allow_scripts: bool,
) -> Vec<Skill> {
    ensure_default_skills(workspace_dir);
    let (Some(config), Some(alias)) = (config, agent_alias) else {
        return load_user_workspace_skills(workspace_dir, allow_scripts);
    };
    if config.agent(alias).is_none() {
        return load_user_workspace_skills(workspace_dir, allow_scripts);
    }
    load_skills_for_agent(workspace_dir, config, alias)
        .into_iter()
        .filter(is_button_skill)
        .collect()
}

fn is_button_skill(skill: &Skill) -> bool {
    // Built-ins are embedded in the binary and have no filesystem location.
    skill.location.is_some()
        && !skill.name.starts_with("plugin:")
        && !skill
            .tags
            .iter()
            .any(|t| t == "open-skills" || t.starts_with("plugin:"))
}

pub fn parse_knopka_callback(data: &str) -> Option<KnopkaAction> {
    let rest = data.strip_prefix(CALLBACK_PREFIX)?;
    if rest == "help" {
        return Some(KnopkaAction::ShowHelp);
    }
    let (kind, arg) = rest.split_once(':')?;
    match kind {
        "menu" => {
            let page: usize = arg.parse().unwrap_or(0);
            Some(KnopkaAction::Menu(page))
        }
        "n" => {
            let page: usize = arg.parse().ok()?;
            Some(KnopkaAction::NextPage(page.saturating_add(1)))
        }
        "p" => {
            let page: usize = arg.parse().ok()?;
            Some(KnopkaAction::PrevPage(page.saturating_sub(1)))
        }
        "go" => Some(KnopkaAction::RunSkill(arg.to_string())),
        _ => None,
    }
}

/// Message body to inject when a skill button is tapped.
pub fn skill_invoke_content(skill: &Skill) -> String {
    if skill.slash_options.is_empty() {
        let slug = sanitize_skill_slug(&skill.name);
        if slug.is_empty() {
            format!("Use the '{}' skill for this request.", skill.name)
        } else {
            format!("/{slug}")
        }
    } else {
        format!("Use the '{}' skill for this request.", skill.name)
    }
}

pub fn find_skill_by_slug<'a>(skills: &'a [Skill], slug: &str) -> Option<&'a Skill> {
    skills.iter().find(|s| sanitize_skill_slug(&s.name) == slug)
}

fn page_count(skill_count: usize) -> usize {
    if skill_count == 0 {
        1
    } else {
        skill_count.div_ceil(SKILLS_PER_PAGE)
    }
}

fn clamp_page(page: usize, total: usize) -> usize {
    if total == 0 { 0 } else { page.min(total - 1) }
}

fn button_label(skill: &Skill) -> String {
    if let Some(label) = skill.button_label.as_deref().filter(|l| !l.is_empty()) {
        return label.to_string();
    }
    let title = skill.name.chars().take(24).collect::<String>();
    if title.is_empty() {
        "skill".into()
    } else {
        title
    }
}

pub fn build_knopka_page(skills: &[Skill], lang: BotUiLanguage, page: usize) -> KnopkaPage {
    let l = labels(lang);
    let total_pages = page_count(skills.len());
    let page = clamp_page(page, total_pages);

    let text = if skills.is_empty() {
        format!("{title}\n\n{empty}", title = l.title, empty = l.empty)
    } else {
        let start = page * SKILLS_PER_PAGE;
        let end = (start + SKILLS_PER_PAGE).min(skills.len());
        let mut body = format!("{title}\n\n", title = l.title);
        for skill in &skills[start..end] {
            let desc = if skill.description.is_empty() {
                "—".to_string()
            } else {
                skill.description.chars().take(80).collect()
            };
            body.push_str(&format!(
                "• <b>{}</b> — {}\n",
                html_escape(&skill.name),
                html_escape(&desc),
            ));
        }
        if total_pages > 1 {
            body.push_str(&format!(
                "\n<i>{page_l} {} {of} {total}</i>",
                page + 1,
                page_l = l.page,
                of = l.of,
                total = total_pages,
            ));
        }
        body.push_str(&format!("\n\n{hint}", hint = l.tap_hint));
        body
    };

    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    if !skills.is_empty() {
        let start = page * SKILLS_PER_PAGE;
        let end = (start + SKILLS_PER_PAGE).min(skills.len());
        let chunk = &skills[start..end];
        for pair in chunk.chunks(2) {
            let mut row = Vec::new();
            for skill in pair {
                let slug = sanitize_skill_slug(&skill.name);
                if slug.is_empty() {
                    continue;
                }
                row.push(serde_json::json!({
                    "text": button_label(skill),
                    "callback_data": format!("{CALLBACK_PREFIX}go:{slug}"),
                }));
            }
            if !row.is_empty() {
                rows.push(row);
            }
        }
    }

    let mut nav = Vec::new();
    if page > 0 {
        nav.push(serde_json::json!({
            "text": l.prev,
            "callback_data": format!("{CALLBACK_PREFIX}p:{page}"),
        }));
    }
    nav.push(serde_json::json!({
        "text": l.help_btn,
        "callback_data": format!("{CALLBACK_PREFIX}help"),
    }));
    if page + 1 < total_pages {
        nav.push(serde_json::json!({
            "text": l.next,
            "callback_data": format!("{CALLBACK_PREFIX}n:{page}"),
        }));
    }
    rows.push(nav);

    KnopkaPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

pub fn format_knopka_help(lang: BotUiLanguage) -> String {
    match lang {
        BotUiLanguage::Ru => "📖 <b>Как создать навык и кнопку</b>\n\n\
             Напишите агенту обычным сообщением — он сам создаст файлы в \
             <code>workspace/skills/</code>, кнопка появится после <code>/knopka</code>.\n\n\
             <b>Шаблон запроса</b>\n\
             <code>Создай навык, который …</code>\n\n\
             <b>Примеры</b>\n\
             • <code>Создай навык-кнопку «Идеи для меня»: смотри контекст переписки, \
             память и мои задачи — предложи 3 навыка или действия, которые могут быть \
             мне интересны прямо сейчас</code>\n\
             • <code>Создай навык daily-brief — утренний дайджест: cron-задачи, \
             погода, что важно на сегодня</code>\n\
             • <code>Создай навык deploy-check — проверка деплоя сайтов и короткий \
             отчёт в Telegram</code>\n\n\
             <b>Cron и задачи</b>\n\
             Чтобы навык запускался по расписанию, попросите: \
             <code>Привяжи навык X к cron — каждый день в 9:00</code> \
             или настройте в <code>/task</code>.\n\n\
             После создания отправьте <code>/knopka</code> — кнопки обновятся без перезапуска."
            .into(),
        BotUiLanguage::Uk => "📖 <b>Як створити навык і кнопку</b>\n\n\
             Напишіть агенту звичайним повідомленням — він сам створить файли в \
             <code>workspace/skills/</code>, кнопка з’явиться після <code>/knopka</code>.\n\n\
             <b>Шаблон запиту</b>\n\
             <code>Створи навык, який …</code>\n\n\
             <b>Приклади</b>\n\
             • <code>Створи навык-кнопку «Ідеї для мене»: дивись контекст переписки, \
             пам’ять і мої завдання — запропонуй 3 навыки або дії, які можуть бути \
             мені цікаві зараз</code>\n\
             • <code>Створи навык daily-brief — ранковий дайджест: cron-завдання, \
             погода, що важливо на сьогодні</code>\n\
             • <code>Створи навык deploy-check — перевірка деплою сайтів і короткий \
             звіт у Telegram</code>\n\n\
             <b>Cron і завдання</b>\n\
             Щоб навык запускався за розкладом, попросіть: \
             <code>Прив’яжи навык X до cron — щодня о 9:00</code> \
             або налаштуйте в <code>/task</code>.\n\n\
             Після створення надішліть <code>/knopka</code> — кнопки оновляться без перезапуску."
            .into(),
        BotUiLanguage::En => "📖 <b>How to create a skill and button</b>\n\n\
             Send the agent a plain message — it creates files under \
             <code>workspace/skills/</code>; the button shows up after <code>/knopka</code>.\n\n\
             <b>Prompt template</b>\n\
             <code>Create a skill that …</code>\n\n\
             <b>Examples</b>\n\
             • <code>Create a skill button “Ideas for me”: read chat context, memory, \
             and my tasks — suggest 3 skills or actions that might interest me right now</code>\n\
             • <code>Create a daily-brief skill — morning digest: cron jobs, weather, \
             what matters today</code>\n\
             • <code>Create a deploy-check skill — verify site deploys and send a short \
             Telegram report</code>\n\n\
             <b>Cron &amp; tasks</b>\n\
             To run a skill on a schedule, ask: \
             <code>Bind skill X to cron — every day at 9:00</code> \
             or configure it in <code>/task</code>.\n\n\
             After creation, send <code>/knopka</code> to refresh buttons without restart."
            .into(),
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

struct KnopkaLabels {
    title: &'static str,
    empty: &'static str,
    page: &'static str,
    of: &'static str,
    tap_hint: &'static str,
    prev: &'static str,
    next: &'static str,
    help_btn: &'static str,
}

fn labels(lang: BotUiLanguage) -> KnopkaLabels {
    match lang {
        BotUiLanguage::Ru => KnopkaLabels {
            title: "🎛 Кнопки навыков",
            empty: "Пока нет навыков в <code>workspace/skills/</code>.\nНажмите «📖 Инструкция», чтобы создать первый.",
            page: "Страница",
            of: "из",
            tap_hint: "Нажмите кнопку навыка, чтобы запустить.",
            prev: "◀️",
            next: "▶️",
            help_btn: "📖 Инструкция",
        },
        BotUiLanguage::Uk => KnopkaLabels {
            title: "🎛 Кнопки навыков",
            empty: "Поки немає навыков у <code>workspace/skills/</code>.\nНатисніть «📖 Інструкція», щоб створити перший.",
            page: "Сторінка",
            of: "з",
            tap_hint: "Натисніть кнопку навыка, щоб запустити.",
            prev: "◀️",
            next: "▶️",
            help_btn: "📖 Інструкція",
        },
        BotUiLanguage::En => KnopkaLabels {
            title: "🎛 Skill buttons",
            empty: "No skills in <code>workspace/skills/</code> yet.\nTap «📖 How-to» to create your first one.",
            page: "Page",
            of: "of",
            tap_hint: "Tap a skill button to run it.",
            prev: "◀️",
            next: "▶️",
            help_btn: "📖 How-to",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_knopka_callbacks() {
        assert_eq!(
            parse_knopka_callback("knopka:help"),
            Some(KnopkaAction::ShowHelp)
        );
        assert_eq!(
            parse_knopka_callback("knopka:n:0"),
            Some(KnopkaAction::NextPage(1))
        );
        assert_eq!(
            parse_knopka_callback("knopka:go:weather"),
            Some(KnopkaAction::RunSkill("weather".into()))
        );
    }

    #[test]
    fn empty_page_has_help_button() {
        let page = build_knopka_page(&[], BotUiLanguage::Ru, 0);
        let rows = page.keyboard["inline_keyboard"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0]["callback_data"], "knopka:help");
    }

    #[test]
    fn default_create_skill_is_seeded_once_and_loads() {
        let dir = tempfile::tempdir().unwrap();
        let skills = load_user_workspace_skills(dir.path(), false);
        let found = find_skill_by_slug(&skills, "create_skill").expect("default skill");
        assert!(found.description.contains("Create a new skill"));

        let manifest = dir.path().join("skills/create-skill/SKILL.md");
        std::fs::write(
            &manifest,
            "---\nname: create-skill\ndescription: custom\n---\n# x\n",
        )
        .unwrap();
        ensure_default_skills(dir.path());
        assert!(
            std::fs::read_to_string(&manifest)
                .unwrap()
                .contains("custom")
        );
    }

    #[test]
    fn agent_buttons_include_bundle_and_workspace_but_not_builtins() {
        let root = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let skill_dir = bundle.path().join("bangkok-weather");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: bangkok-weather\ndescription: weather\n---\n# w\n",
        )
        .unwrap();
        let mut config = Config {
            config_path: root.path().join("config.toml"),
            data_dir: root.path().join("data"),
            ..Default::default()
        };
        config.skills.open_skills_enabled = false;
        config.agents.insert(
            "a".into(),
            neuro_config::schema::AliasedAgentConfig {
                workspace: neuro_config::multi_agent::AgentWorkspaceConfig {
                    path: Some(ws.path().to_path_buf()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        config.skill_bundles.insert(
            "default".into(),
            neuro_config::schema::SkillBundleConfig {
                directory: Some(bundle.path().to_string_lossy().into_owned()),
                ..Default::default()
            },
        );
        let skills = load_agent_button_skills(Some(&config), Some("a"), ws.path(), false);
        let names: Vec<&str> = skills.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"create-skill"), "{names:?}");
        assert!(names.contains(&"bangkok-weather"), "{names:?}");
        assert!(!names.contains(&"neuro-docs"), "{names:?}");

        let fallback = load_agent_button_skills(None, None, ws.path(), false);
        let fallback: Vec<&str> = fallback.iter().map(|s| s.name.as_str()).collect();
        assert!(fallback.contains(&"create-skill"));
        assert!(!fallback.contains(&"bangkok-weather"));
    }

    fn skill_with(name: &str, label: Option<&str>) -> Skill {
        Skill {
            name: name.into(),
            description: "d".into(),
            description_localizations: Default::default(),
            version: "1".into(),
            author: None,
            tags: Vec::new(),
            tools: Vec::new(),
            prompts: Vec::new(),
            slash_options: Vec::new(),
            button_label: label.map(str::to_string),
            always: false,
            location: None,
        }
    }

    #[test]
    fn button_text_uses_label_and_keeps_callback_slug() {
        let skills = vec![
            skill_with("weather", Some("🌤 Погода")),
            skill_with("plain-skill", None),
            skill_with("other", Some("🌤 Погода")),
        ];
        let page = build_knopka_page(&skills, BotUiLanguage::default(), 0);
        let rows = page.keyboard["inline_keyboard"].as_array().unwrap();
        let flat: Vec<&serde_json::Value> =
            rows.iter().flat_map(|r| r.as_array().unwrap()).collect();
        let find = |cb: &str| {
            flat.iter()
                .find(|b| b["callback_data"] == cb)
                .unwrap_or_else(|| panic!("missing {cb}"))
        };
        assert_eq!(find("knopka:go:weather")["text"], "🌤 Погода");
        assert_eq!(find("knopka:go:other")["text"], "🌤 Погода");
        assert_eq!(find("knopka:go:plain_skill")["text"], "plain-skill");
    }
}

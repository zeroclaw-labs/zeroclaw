//! Localized Telegram operator surfaces (command menu, `/help`, `/settings`, `/stat`).
//!
//! Source of truth for supported UI languages is
//! [`neuro_config::schema::BotUiLanguage`] on `channels.telegram.<alias>`.

use crate::ops::{OpsSettings, UpdateProgressEvent};
use neuro_config::schema::{BotUiLanguage, Config};
use neuro_providers::UserFacingErrorKind;

/// Resolve UI language for a Telegram channel alias (defaults to Russian).
pub fn resolve_language(config: &Config, telegram_alias: Option<&str>) -> BotUiLanguage {
    crate::ops::resolve_telegram_alias(config, telegram_alias)
        .and_then(|alias| {
            config
                .channels
                .telegram
                .get(&alias)
                .map(|entry| entry.bot_ui_language)
        })
        .unwrap_or_default()
}

/// Cycle `ru → en → uk → ru` via `/settings` (`bot_lang:toggle`).
pub fn next_bot_ui_language(current: BotUiLanguage) -> BotUiLanguage {
    match current {
        BotUiLanguage::Ru => BotUiLanguage::En,
        BotUiLanguage::En => BotUiLanguage::Uk,
        BotUiLanguage::Uk => BotUiLanguage::Ru,
    }
}

pub fn language_label(lang: BotUiLanguage) -> &'static str {
    match lang {
        BotUiLanguage::Ru => "Русский",
        BotUiLanguage::En => "English",
        BotUiLanguage::Uk => "Українська",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepKind {
    Pending,
    Active,
    Done,
    Failed,
}

/// Live `/update` card. Source of truth for the operator-facing progress text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCardState {
    pub phase: UpdateCardPhase,
    pub from: Option<String>,
    pub to: Option<String>,
    pub running: Option<String>,
    pub error: Option<String>,
    pub failed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCardPhase {
    Checking,
    Downloading,
    Installing,
    Restarting,
    AlreadyCurrent,
    CheckAvailable,
    Applied,
    NotApplied,
}

impl UpdateCardState {
    pub fn checking() -> Self {
        Self {
            phase: UpdateCardPhase::Checking,
            from: None,
            to: None,
            running: None,
            error: None,
            failed: false,
        }
    }

    pub fn apply_event(&mut self, event: &UpdateProgressEvent, check_only: bool) {
        match event {
            UpdateProgressEvent::Checking => {
                if !self.failed {
                    self.phase = UpdateCardPhase::Checking;
                }
            }
            UpdateProgressEvent::Available { current, latest }
            | UpdateProgressEvent::ForcingReinstall { current, latest } => {
                self.from = Some(current.clone());
                self.to = Some(latest.clone());
                if !self.failed {
                    self.phase = if check_only {
                        UpdateCardPhase::CheckAvailable
                    } else {
                        UpdateCardPhase::Downloading
                    };
                }
            }
            UpdateProgressEvent::Downloading { current, latest } => {
                self.from = Some(current.clone());
                self.to = Some(latest.clone());
                if !self.failed && !check_only {
                    self.phase = UpdateCardPhase::Downloading;
                }
            }
            UpdateProgressEvent::Installing { latest } => {
                self.to = Some(latest.clone());
                if !self.failed && !check_only {
                    self.phase = UpdateCardPhase::Installing;
                }
            }
            UpdateProgressEvent::AlreadyCurrent { version } => {
                self.from = Some(version.clone());
                self.to = Some(version.clone());
                self.failed = false;
                self.phase = UpdateCardPhase::AlreadyCurrent;
            }
            UpdateProgressEvent::Success { version } => {
                self.to = Some(version.clone());
                if !self.failed {
                    self.phase = UpdateCardPhase::Installing;
                }
            }
            UpdateProgressEvent::Error { error } => {
                self.failed = true;
                self.error = Some(error.clone());
            }
        }
    }

    pub fn mark_restarting(&mut self) {
        self.failed = false;
        self.phase = UpdateCardPhase::Restarting;
    }

    pub fn mark_applied(&mut self) {
        self.failed = false;
        self.phase = UpdateCardPhase::Applied;
    }

    pub fn mark_not_applied(&mut self, running: &str) {
        self.failed = true;
        self.running = Some(running.to_string());
        self.phase = UpdateCardPhase::NotApplied;
    }

    pub fn mark_failed(&mut self, error: &str) {
        self.failed = true;
        self.error = Some(error.to_string());
    }
}

/// Localized HTML card for `/update` progress, edited in place.
pub fn format_update_card(lang: BotUiLanguage, state: &UpdateCardState) -> String {
    let copy = update_copy(lang);
    match state.phase {
        UpdateCardPhase::AlreadyCurrent => {
            let v = state.to.as_deref().or(state.from.as_deref()).unwrap_or("?");
            format!(
                "✅ <b>{}</b>\n\n{}",
                copy.title_current,
                copy.already_current.replace("{version}", v)
            )
        }
        UpdateCardPhase::CheckAvailable => {
            let versions = version_line(state);
            format!(
                "⬇️ <b>{}</b>\n\n{}\n\n{}",
                copy.title_available, versions, copy.check_hint
            )
        }
        UpdateCardPhase::Applied => {
            let versions = version_line(state);
            let mut out = format!(
                "✅ <b>{}</b>\n\n{}\n\n{}",
                copy.title_applied, versions, copy.restart_reason
            );
            if let Some(notes) = state
                .to
                .as_deref()
                .and_then(|version| release_notes(version, lang))
            {
                out.push_str(&format!("\n\n📰 <b>{}</b>", copy.whats_new));
                for note in notes {
                    out.push_str(&format!("\n• {}", html_esc(note)));
                }
            }
            out
        }
        UpdateCardPhase::NotApplied => {
            let expected = state.to.as_deref().unwrap_or("?");
            let running = state.running.as_deref().unwrap_or("?");
            format!(
                "⚠️ <b>{}</b>\n\n{}\n\n{}",
                copy.title_failed,
                copy.not_applied
                    .replace("{to}", expected)
                    .replace("{running}", running),
                copy.restart_reason
            )
        }
        _ => {
            let title = if state.failed {
                copy.title_failed
            } else {
                copy.title_updating
            };
            let versions = version_line(state);
            let steps = format_update_steps(state, &copy);
            let mut out = format!("🔄 <b>{title}</b>");
            if !versions.is_empty() {
                out.push_str("\n\n");
                out.push_str(&versions);
            }
            out.push_str("\n\n");
            out.push_str(&steps);
            if state.failed
                && let Some(err) = &state.error
            {
                out.push_str("\n\n");
                out.push_str(&format!("<code>{}</code>", html_esc(err)));
            }
            out
        }
    }
}

fn version_line(state: &UpdateCardState) -> String {
    match (state.from.as_deref(), state.to.as_deref()) {
        (Some(from), Some(to)) if from != to => {
            format!("<code>v{from}</code> → <code>v{to}</code>")
        }
        (Some(v), _) | (_, Some(v)) => format!("<code>v{v}</code>"),
        _ => String::new(),
    }
}

fn format_update_steps(state: &UpdateCardState, copy: &UpdateCopy) -> String {
    let (check, download, install, restart) = step_kinds(state);
    [
        render_step(check, copy.step_check),
        render_step(download, copy.step_download),
        render_step(install, copy.step_install),
        render_step(restart, copy.step_restart),
    ]
    .join("\n")
}

fn step_kinds(state: &UpdateCardState) -> (StepKind, StepKind, StepKind, StepKind) {
    let fail = |kind: StepKind| {
        if state.failed && matches!(kind, StepKind::Active) {
            StepKind::Failed
        } else {
            kind
        }
    };
    let kinds = match state.phase {
        UpdateCardPhase::Checking => (
            StepKind::Active,
            StepKind::Pending,
            StepKind::Pending,
            StepKind::Pending,
        ),
        UpdateCardPhase::Downloading => (
            StepKind::Done,
            StepKind::Active,
            StepKind::Pending,
            StepKind::Pending,
        ),
        UpdateCardPhase::Installing => (
            StepKind::Done,
            StepKind::Done,
            StepKind::Active,
            StepKind::Pending,
        ),
        UpdateCardPhase::Restarting => (
            StepKind::Done,
            StepKind::Done,
            StepKind::Done,
            StepKind::Active,
        ),
        _ => (
            StepKind::Pending,
            StepKind::Pending,
            StepKind::Pending,
            StepKind::Pending,
        ),
    };
    (fail(kinds.0), fail(kinds.1), fail(kinds.2), fail(kinds.3))
}

fn render_step(kind: StepKind, label: &str) -> String {
    let icon = match kind {
        StepKind::Pending => "⏳",
        StepKind::Active => "▶️",
        StepKind::Done => "✅",
        StepKind::Failed => "❌",
    };
    format!("{icon} {label}")
}

fn html_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Per-version release notes, embedded at build time from `release-notes.md`.
const RELEASE_NOTES: &str = include_str!("../release-notes.md");

/// Bullets for `version` in `lang` (Ukrainian falls back to English). `None`
/// when the version has no section, so the card simply omits the block.
fn release_notes(version: &str, lang: BotUiLanguage) -> Option<Vec<&'static str>> {
    let version = version.trim().trim_start_matches('v');
    let section = |code: &str| {
        let header = format!("## {version} {code}");
        let mut lines = RELEASE_NOTES.lines();
        lines.find(|line| line.trim() == header)?;
        let bullets: Vec<&'static str> = lines
            .take_while(|line| !line.starts_with("## "))
            .filter_map(|line| line.trim().strip_prefix("- "))
            .collect();
        (!bullets.is_empty()).then_some(bullets)
    };
    match lang {
        BotUiLanguage::Ru => section("ru").or_else(|| section("en")),
        BotUiLanguage::Uk | BotUiLanguage::En => section("en"),
    }
}

/// Telegram folder (addlist) with the project's channels and resources.
pub const NEWS_FOLDER_URL: &str = "https://t.me/addlist/fRqZ7sxNKMQ1MzU1";

/// Callback data of the startup-card buttons; handled by the Telegram channel.
pub const STARTUP_STAT_CALLBACK: &str = "startup:stat";
pub const STARTUP_SETTINGS_CALLBACK: &str = "startup:settings";

/// Localized text of the "Neuro is online" card.
pub struct StartupCopy {
    pub title: &'static str,
    pub last_session: &'static str,
    pub requests: &'static str,
    pub tokens: &'static str,
    pub no_previous: &'static str,
    pub offline: &'static str,
    pub unknown: &'static str,
    btn_stat: &'static str,
    btn_settings: &'static str,
    btn_news: &'static str,
}

pub fn startup_copy(lang: BotUiLanguage) -> StartupCopy {
    match lang {
        BotUiLanguage::Ru => StartupCopy {
            title: "Neuro перезапущен",
            last_session: "Прошлая сессия",
            requests: "Запросов",
            tokens: "Токенов",
            no_previous: "Статистики прошлой сессии пока нет.",
            offline: "Офлайн",
            unknown: "неизвестно",
            btn_stat: "📊 Статистика",
            btn_settings: "⚙️ Настройки",
            btn_news: "📰 Новости",
        },
        BotUiLanguage::Uk => StartupCopy {
            title: "Neuro перезапущено",
            last_session: "Минула сесія",
            requests: "Запитів",
            tokens: "Токенів",
            no_previous: "Статистики минулої сесії поки немає.",
            offline: "Офлайн",
            unknown: "невідомо",
            btn_stat: "📊 Статистика",
            btn_settings: "⚙️ Налаштування",
            btn_news: "📰 Новини",
        },
        BotUiLanguage::En => StartupCopy {
            title: "Neuro restarted",
            last_session: "Last session",
            requests: "Requests",
            tokens: "Tokens",
            no_previous: "No previous session stats yet.",
            offline: "Offline",
            unknown: "unknown",
            btn_stat: "📊 Stats",
            btn_settings: "⚙️ Settings",
            btn_news: "📰 News",
        },
    }
}

/// Inline keyboard under the startup card: stats and settings open in new
/// messages, news links to the project's Telegram folder.
pub fn startup_inline_keyboard(lang: BotUiLanguage) -> serde_json::Value {
    let copy = startup_copy(lang);
    serde_json::json!({
        "inline_keyboard": [
            [
                { "text": copy.btn_stat, "callback_data": STARTUP_STAT_CALLBACK },
                { "text": copy.btn_settings, "callback_data": STARTUP_SETTINGS_CALLBACK },
            ],
            [{ "text": copy.btn_news, "url": NEWS_FOLDER_URL }],
        ]
    })
}

struct UpdateCopy {
    title_updating: &'static str,
    title_applied: &'static str,
    title_failed: &'static str,
    title_current: &'static str,
    title_available: &'static str,
    already_current: &'static str,
    check_hint: &'static str,
    restart_reason: &'static str,
    whats_new: &'static str,
    not_applied: &'static str,
    step_check: &'static str,
    step_download: &'static str,
    step_install: &'static str,
    step_restart: &'static str,
}

fn update_copy(lang: BotUiLanguage) -> UpdateCopy {
    match lang {
        BotUiLanguage::Ru => UpdateCopy {
            title_updating: "Обновление Neuro",
            title_applied: "Neuro обновлён",
            title_failed: "Обновление не удалось",
            title_current: "Уже последняя версия",
            title_available: "Доступно обновление",
            already_current: "Сейчас стоит v{version}. Обновлять нечего.",
            check_hint: "Нажмите /update, чтобы скачать и установить.",
            restart_reason: "Причина перезапуска: обновление.",
            whats_new: "Что нового",
            not_applied: "Ожидалась v{to}, сейчас v{running}.",
            step_check: "Проверяю обновления",
            step_download: "Скачиваю обновление",
            step_install: "Устанавливаю",
            step_restart: "Перезапускаюсь",
        },
        BotUiLanguage::Uk => UpdateCopy {
            title_updating: "Оновлення Neuro",
            title_applied: "Neuro оновлено",
            title_failed: "Оновлення не вдалося",
            title_current: "Вже остання версія",
            title_available: "Доступне оновлення",
            already_current: "Зараз стоїть v{version}. Оновлювати нічого.",
            check_hint: "Натисніть /update, щоб завантажити й установити.",
            restart_reason: "Причина перезапуску: оновлення.",
            whats_new: "Що нового",
            not_applied: "Очікувалась v{to}, зараз v{running}.",
            step_check: "Перевіряю оновлення",
            step_download: "Завантажую оновлення",
            step_install: "Встановлюю",
            step_restart: "Перезапускаюсь",
        },
        BotUiLanguage::En => UpdateCopy {
            title_updating: "Updating Neuro",
            title_applied: "Neuro updated",
            title_failed: "Update failed",
            title_current: "Already up to date",
            title_available: "Update available",
            already_current: "Running v{version}. Nothing to install.",
            check_hint: "Send /update to download and install.",
            restart_reason: "Restart reason: update.",
            whats_new: "What's new",
            not_applied: "Expected v{to}, still running v{running}.",
            step_check: "Checking for updates",
            step_download: "Downloading update",
            step_install: "Installing",
            step_restart: "Restarting",
        },
    }
}

/// Built-in commands registered with Telegram `setMyCommands` (name, description).
pub fn builtin_bot_commands(lang: BotUiLanguage) -> &'static [(&'static str, &'static str)] {
    match lang {
        BotUiLanguage::Ru => &[
            ("start", "Новая сессия"),
            ("stop", "Отменить текущую задачу"),
            ("restart", "Перезапустить Neuro"),
            ("update", "Обновить Neuro"),
            ("stat", "Статистика и расход токенов"),
            ("settings", "Настройки оператора"),
            ("agents", "Агенты: выбрать/создать, профиль бота"),
            ("task", "Cron-задачи (листать стрелками)"),
            ("knopka", "Кнопки навыков"),
            ("help", "Список команд"),
        ],
        BotUiLanguage::En => &[
            ("start", "Start a new session"),
            ("stop", "Cancel the current task"),
            ("restart", "Restart Neuro"),
            ("update", "Update Neuro"),
            ("stat", "Stats and token usage"),
            ("settings", "Operator settings"),
            ("agents", "Agents: select/create, bot profile"),
            ("task", "Cron tasks (use arrow buttons)"),
            ("knopka", "Skill buttons"),
            ("help", "Command list"),
        ],
        BotUiLanguage::Uk => &[
            ("start", "Нова сесія"),
            ("stop", "Скасувати поточне завдання"),
            ("restart", "Перезапустити Neuro"),
            ("update", "Оновити Neuro"),
            ("stat", "Статистика та витрати токенів"),
            ("settings", "Налаштування оператора"),
            ("agents", "Агенти: вибрати/створити, профіль бота"),
            ("task", "Cron-завдання (гортати стрілками)"),
            ("knopka", "Кнопки навыков"),
            ("help", "Список команд"),
        ],
    }
}

/// `/help` body (HTML).
pub fn format_help(lang: BotUiLanguage) -> String {
    let (title, hint) = match lang {
        BotUiLanguage::Ru => (
            "📖 <b>Команды</b>",
            "Нажмите <code>/</code> в поле ввода, чтобы открыть меню.",
        ),
        BotUiLanguage::En => (
            "📖 <b>Commands</b>",
            "Tap <code>/</code> in the input field to open the menu.",
        ),
        BotUiLanguage::Uk => (
            "📖 <b>Команди</b>",
            "Натисніть <code>/</code> у полі вводу, щоб відкрити меню.",
        ),
    };

    let mut out = format!("{title}\n\n");
    for (name, desc) in builtin_bot_commands(lang) {
        out.push_str(&format!("• <code>/{name}</code> — {desc}\n"));
    }
    out.push_str(&format!("\n{hint}"));
    out
}

pub fn new_session_ack(lang: BotUiLanguage) -> String {
    match lang {
        BotUiLanguage::Ru => "🆕 Новая сессия. История очищена.".into(),
        BotUiLanguage::En => "🆕 New session. History cleared.".into(),
        BotUiLanguage::Uk => "🆕 Нова сесія. Історію очищено.".into(),
    }
}

/// Callback data of the "random tip" button under the new-session message.
pub const TIP_CALLBACK: &str = "tip:random";

/// Inline keyboard under the new-session message: one-shot random tip.
pub fn new_session_keyboard(lang: BotUiLanguage) -> serde_json::Value {
    let label = match lang {
        BotUiLanguage::Ru => "💡 Случайный совет",
        BotUiLanguage::En => "💡 Random tip",
        BotUiLanguage::Uk => "💡 Випадкова порада",
    };
    serde_json::json!({ "inline_keyboard": [[{ "text": label, "callback_data": TIP_CALLBACK }]] })
}

const TIPS_RU: &[&str] = &[
    "Ставь задачу вместе с критерием готовности: «Сделай X и покажи, как проверить результат». Агент реже останавливается на полпути.",
    "Большую задачу начни со слов «Сначала составь план». Поправишь план за минуту, а не переделывать готовую работу.",
    "Агент пошёл не туда? Отправь <code>/stop</code>, затем уточни задачу. Это дешевле, чем ждать конца неверного пути.",
    "Попроси «запомни: …», и агент сохранит факт в долгую память. Он вспомнит его в следующих сессиях.",
    "Меняешь тему? Начни новую сессию через <code>/start</code>: чистая история быстрее отвечает и расходует меньше токенов.",
    "Нужно регулярное дело, например утренняя сводка? Скажи агенту «каждый день в 9:00 присылай …». Список задач смотри в <code>/task</code>.",
    "<code>/stat</code> показывает баланс ключа, расход за сегодня и за месяц, а также состояние памяти бота.",
    "<code>/thinking</code> задаёт глубину рассуждений на сессию. Для сложных задач повышай, для простых понижай, это экономит время и токены.",
    "<code>/agents</code> позволяет выбрать другого агента или создать нового под отдельную роль, например «аналитик» и «кодер».",
    "В <code>/settings</code> можно переключить язык бота и формат сообщений (rich), а в <code>/knopka</code> собрать кнопки частых навыков.",
];

const TIPS_EN: &[&str] = &[
    "Give the task together with a definition of done: \"Do X and show how to verify it\". The agent stops halfway less often.",
    "Start a big task with \"First write a plan\". Fixing a plan takes a minute; redoing finished work does not.",
    "Agent heading the wrong way? Send <code>/stop</code>, then clarify the task. Cheaper than waiting for the wrong path to end.",
    "Say \"remember: …\" and the agent saves the fact to long-term memory, so later sessions can recall it.",
    "Switching topics? Start a new session with <code>/start</code>: a clean history answers faster and uses fewer tokens.",
    "Need something recurring, like a morning summary? Tell the agent \"every day at 9:00 send …\". See the list in <code>/task</code>.",
    "<code>/stat</code> shows your key balance, spend today and this month, and the bot's memory state.",
    "<code>/thinking</code> sets reasoning depth for the session. Raise it for hard tasks, lower it for easy ones to save time and tokens.",
    "<code>/agents</code> lets you pick another agent or create one for a separate role, e.g. \"analyst\" and \"coder\".",
    "<code>/settings</code> switches the bot language and message format (rich); <code>/knopka</code> builds buttons for your frequent skills.",
];

/// Number of tips for `lang` (the Ukrainian UI shows the English set).
pub fn tip_count(lang: BotUiLanguage) -> usize {
    tips_for(lang).len()
}

fn tips_for(lang: BotUiLanguage) -> &'static [&'static str] {
    match lang {
        BotUiLanguage::Ru => TIPS_RU,
        BotUiLanguage::En | BotUiLanguage::Uk => TIPS_EN,
    }
}

/// Telegram HTML for tip number `index` (wraps around the list).
pub fn format_tip(lang: BotUiLanguage, index: usize) -> String {
    let tips = tips_for(lang);
    let title = match lang {
        BotUiLanguage::Ru => "Совет",
        BotUiLanguage::En => "Tip",
        BotUiLanguage::Uk => "Порада",
    };
    format!("💡 <b>{title}</b>\n\n{}", tips[index % tips.len()])
}

/// Prompt shown above the quick-reply keyboard after an interrupted turn.
/// `reason` is a stable machine code (a turn-stop or error-kind slug) and is
/// appended when known, so the user can tell what cut the work off.
pub fn interruption_prompt(lang: BotUiLanguage, reason: Option<&str>) -> String {
    let base = match lang {
        BotUiLanguage::Ru => "Работа прервана. Выбери, как продолжить, или напиши своё.",
        BotUiLanguage::En => "The work was interrupted. Pick how to continue, or type your own.",
        BotUiLanguage::Uk => "Роботу перервано. Обери, як продовжити, або напиши своє.",
    };
    let Some(code) = reason.filter(|c| !c.is_empty()) else {
        return base.to_string();
    };
    let label = match lang {
        BotUiLanguage::Ru => "Код причины",
        BotUiLanguage::En => "Reason code",
        BotUiLanguage::Uk => "Код причини",
    };
    format!("{base}\n{label}: {code}")
}

/// Stable machine code for a provider error category (shown next to an
/// interruption). Never derived from raw error text, so it cannot leak a secret.
pub fn error_kind_code(kind: UserFacingErrorKind) -> &'static str {
    use UserFacingErrorKind as K;
    match kind {
        K::BudgetExhausted => "budget_exhausted",
        K::RateLimited => "rate_limited",
        K::Auth => "auth",
        K::ContextWindow => "context_window",
        K::ModelNotFound => "model_not_found",
        K::Timeout => "timeout",
        K::Network => "network",
        K::Other => "other",
    }
}

const HIDE_KEYBOARD_LABELS: [(BotUiLanguage, &str); 3] = [
    (BotUiLanguage::Ru, "⌨️ Убрать клавиатуру"),
    (BotUiLanguage::En, "⌨️ Hide keyboard"),
    (BotUiLanguage::Uk, "⌨️ Прибрати клавіатуру"),
];

/// Label of the quick-reply button that dismisses the reply keyboard.
pub fn hide_keyboard_label(lang: BotUiLanguage) -> &'static str {
    HIDE_KEYBOARD_LABELS
        .iter()
        .find(|(l, _)| *l == lang)
        .map_or(HIDE_KEYBOARD_LABELS[1].1, |(_, label)| label)
}

/// True when an inbound message is a tap on the hide-keyboard button in any
/// UI language (the language may have changed since the keyboard was shown).
pub fn is_hide_keyboard_label(text: &str) -> bool {
    let text = text.trim();
    HIDE_KEYBOARD_LABELS.iter().any(|(_, label)| *label == text)
}

/// Acknowledgement sent with `remove_keyboard` after a hide-keyboard tap.
pub fn keyboard_hidden_ack(lang: BotUiLanguage) -> &'static str {
    match lang {
        BotUiLanguage::Ru => "Клавиатура скрыта.",
        BotUiLanguage::En => "Keyboard hidden.",
        BotUiLanguage::Uk => "Клавіатуру приховано.",
    }
}

/// Quick replies for an interrupted turn: "continue" first, up to two
/// model-proposed contextual replies, then the fixed fallbacks, and always a
/// final "hide keyboard" button. Duplicates (case-insensitive) are dropped, so
/// a model that already offered "continue" does not produce two buttons.
pub fn interruption_replies(lang: BotUiLanguage, model_replies: &[String]) -> Vec<String> {
    let (resume, status, restart) = match lang {
        BotUiLanguage::Ru => ("Продолжай", "Что уже сделано?", "Начни заново"),
        BotUiLanguage::En => ("Continue", "What is done so far?", "Start over"),
        BotUiLanguage::Uk => ("Продовжуй", "Що вже зроблено?", "Почни спочатку"),
    };
    let mut out: Vec<String> = vec![resume.to_string()];
    let candidates = model_replies
        .iter()
        .take(3)
        .map(String::as_str)
        .chain([status, restart]);
    for reply in candidates {
        if !out.iter().any(|r| r.to_lowercase() == reply.to_lowercase()) {
            out.push(reply.to_string());
        }
    }
    out.truncate(5);
    out.push(hide_keyboard_label(lang).to_string());
    out
}

/// User-friendly one-liner for a provider error category, shown to channel
/// users when `[channels].verbose_errors` is `false` (the default).
///
/// Follows the same hardcoded ru/en/uk pattern as the rest of the bot UI
/// (there is no Russian `.ftl` catalog). Default language is Russian.
pub fn friendly_error_message(kind: UserFacingErrorKind, lang: BotUiLanguage) -> String {
    use BotUiLanguage::{En, Ru, Uk};
    use UserFacingErrorKind as K;
    let text = match kind {
        K::BudgetExhausted => match lang {
            Ru => "⚠️ Закончился баланс. Пополните счёт и попробуйте снова.",
            En => "⚠️ Balance/budget exhausted. Please top up and try again.",
            Uk => "⚠️ Закінчився баланс. Поповніть рахунок і спробуйте ще раз.",
        },
        K::RateLimited => match lang {
            Ru => "⚠️ Слишком много запросов. Подождите немного и повторите.",
            En => "⚠️ Too many requests. Please wait a moment and try again.",
            Uk => "⚠️ Забагато запитів. Зачекайте трохи і повторіть.",
        },
        K::Auth => match lang {
            Ru => "⚠️ Проблема с доступом к модели (ключ). Обратитесь к администратору.",
            En => "⚠️ Model access problem (API key). Please contact the administrator.",
            Uk => "⚠️ Проблема з доступом до моделі (ключ). Зверніться до адміністратора.",
        },
        K::ContextWindow => match lang {
            Ru => {
                "⚠️ Слишком длинный диалог для модели. Начните новую сессию (/start) или сократите сообщение."
            }
            En => {
                "⚠️ The conversation is too long for the model. Start a new session (/start) or shorten your message."
            }
            Uk => {
                "⚠️ Занадто довгий діалог для моделі. Почніть нову сесію (/start) або скоротіть повідомлення."
            }
        },
        K::ModelNotFound => match lang {
            Ru => "⚠️ Выбранная модель недоступна. Обратитесь к администратору.",
            En => "⚠️ The selected model is unavailable. Please contact the administrator.",
            Uk => "⚠️ Обрана модель недоступна. Зверніться до адміністратора.",
        },
        K::Timeout => match lang {
            Ru => "⚠️ Модель слишком долго отвечала. Попробуйте ещё раз.",
            En => "⚠️ The model took too long to respond. Please try again.",
            Uk => "⚠️ Модель відповідала занадто довго. Спробуйте ще раз.",
        },
        K::Network => match lang {
            Ru => "⚠️ Не удалось связаться с сервисом модели. Попробуйте позже.",
            En => "⚠️ Could not reach the model service. Please try again later.",
            Uk => "⚠️ Не вдалося зв'язатися із сервісом моделі. Спробуйте пізніше.",
        },
        K::Other => match lang {
            Ru => "⚠️ Не удалось выполнить запрос. Попробуйте ещё раз позже.",
            En => "⚠️ The request could not be completed. Please try again later.",
            Uk => "⚠️ Не вдалося виконати запит. Спробуйте ще раз пізніше.",
        },
    };
    text.to_string()
}

fn on_off(v: bool, lang: BotUiLanguage) -> &'static str {
    match (v, lang) {
        (true, BotUiLanguage::Ru) => "ВКЛ",
        (false, BotUiLanguage::Ru) => "ВЫКЛ",
        (true, BotUiLanguage::Uk) => "УВІМК",
        (false, BotUiLanguage::Uk) => "ВИМК",
        (true, _) => "ON",
        (false, _) => "OFF",
    }
}

fn message_buffer_label(secs: u64, lang: BotUiLanguage) -> String {
    if secs == 0 {
        match lang {
            BotUiLanguage::Ru => "ВЫКЛ".into(),
            BotUiLanguage::Uk => "ВИМК".into(),
            BotUiLanguage::En => "OFF".into(),
        }
    } else {
        format!("{secs}s")
    }
}

/// Localized `/settings` card (HTML).
pub fn format_settings_text(settings: &OpsSettings) -> String {
    let lang = settings.bot_ui_language;
    let (title, tap_hint, labels) = settings_labels(lang);
    format!(
        "⚙️ <b>{title}</b>\n\n\
         🖼 {img}: <b>{}</b>\n\
         ⏱ {sched}: <b>{}</b>\n\
         📱 {tg}: <b>{}</b>\n\
         🎙 {voice}: <b>{}</b>\n\
         ✨ {rich}: <b>{}</b>\n\
         📥 {buf}: <b>{}</b>\n\
         🔧 {tools}: <b>{}</b>\n\
         🐞 {verrs}: <b>{}</b>\n\
         💬 {proactive}: <b>{}</b>\n\
         🧩 {m_chat}: <code>{}</code>\n\
         🖼 {m_image}: <code>{}</code>\n\
         🎤 {m_voice}: <code>{}</code>\n\
         🌐 {lang_lbl}: <b>{}</b>\n\
         🤖 {agent}: <code>{}</code>\n\
         🛡 {risk}: <code>{}</code>\n\
         🧠 {model}: <code>{}</code>\n\n\
         {tap_hint}",
        on_off(settings.image_gen_enabled, lang),
        on_off(settings.scheduler_enabled, lang),
        on_off(settings.telegram_enabled, lang),
        on_off(settings.echo_voice_transcript, lang),
        on_off(settings.rich_messages, lang),
        message_buffer_label(settings.message_buffer_secs, lang),
        on_off(settings.show_tool_calls, lang),
        on_off(settings.verbose_errors, lang),
        on_off(settings.proactive_enabled, lang),
        settings.chat_model,
        settings.image_model,
        settings.voice_model,
        language_label(lang),
        settings.agent_alias,
        settings.risk_profile,
        settings.model_provider,
        img = labels.image_gen,
        sched = labels.scheduler,
        tg = labels.telegram,
        voice = labels.voice_echo,
        rich = labels.rich_messages,
        buf = labels.msg_buffer,
        tools = labels.tool_calls,
        verrs = labels.verbose_errors,
        proactive = labels.proactive,
        m_chat = labels.model_chat,
        m_image = labels.model_image,
        m_voice = labels.model_voice,
        lang_lbl = labels.language,
        agent = labels.agent,
        risk = labels.risk,
        model = labels.model,
    )
}

/// `/settings` card as a Telegram rich message (Bot API 10.1+): a heading and
/// a table instead of the classic line list. The same facts as
/// [`format_settings_text`], so the classic card stays the fallback.
pub fn format_settings_rich(settings: &OpsSettings) -> String {
    let lang = settings.bot_ui_language;
    let (title, tap_hint, labels) = settings_labels(lang);
    let esc = rich_escape;
    let flag = |label: &str, on: bool| {
        format!(
            "<tr><td>{}</td><td align=\"right\"><b>{}</b></td></tr>",
            esc(label),
            on_off(on, lang)
        )
    };
    let text = |label: &str, value: &str| {
        format!(
            "<tr><td>{}</td><td align=\"right\"><code>{}</code></td></tr>",
            esc(label),
            esc(value)
        )
    };
    let switches = [
        flag(labels.image_gen, settings.image_gen_enabled),
        flag(labels.scheduler, settings.scheduler_enabled),
        flag(labels.telegram, settings.telegram_enabled),
        flag(labels.voice_echo, settings.echo_voice_transcript),
        flag(labels.rich_messages, settings.rich_messages),
        text(
            labels.msg_buffer,
            &message_buffer_label(settings.message_buffer_secs, lang),
        ),
        flag(labels.tool_calls, settings.show_tool_calls),
        flag(labels.verbose_errors, settings.verbose_errors),
        flag(labels.proactive, settings.proactive_enabled),
    ]
    .concat();
    let models = [
        text(labels.model_chat, &settings.chat_model),
        text(labels.model_image, &settings.image_model),
        text(labels.model_voice, &settings.voice_model),
        text(labels.language, language_label(lang)),
        text(labels.agent, &settings.agent_alias),
        text(labels.risk, &settings.risk_profile),
        text(labels.model, &settings.model_provider),
    ]
    .concat();
    format!(
        "<h3>⚙️ {}</h3><table bordered compact>{switches}</table>\
         <table bordered compact>{models}</table><p>{}</p>",
        esc(title),
        esc(tap_hint),
    )
}

fn rich_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Convert a classic Telegram-HTML card (`parse_mode = HTML`) into Rich HTML.
///
/// Classic cards separate lines with `\n`; Rich HTML ignores raw newlines
/// outside `<pre>`, so they become `<br>`. Inline tags (`b`, `i`, `code`, `a`,
/// `tg-spoiler`, `blockquote`) are valid Rich HTML as written. `<pre>` blocks
/// keep their newlines.
pub fn classic_html_to_rich_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut rest = text;
    while let Some(start) = rest.find("<pre") {
        let (before, from_pre) = rest.split_at(start);
        out.push_str(&before.replace('\n', "<br>"));
        match from_pre.find("</pre>") {
            Some(end) => {
                let end = end + "</pre>".len();
                out.push_str(&from_pre[..end]);
                rest = &from_pre[end..];
            }
            None => {
                out.push_str(from_pre);
                return out;
            }
        }
    }
    out.push_str(&rest.replace('\n', "<br>"));
    out
}

struct SettingsLabels {
    image_gen: &'static str,
    scheduler: &'static str,
    telegram: &'static str,
    voice_echo: &'static str,
    rich_messages: &'static str,
    msg_buffer: &'static str,
    tool_calls: &'static str,
    verbose_errors: &'static str,
    proactive: &'static str,
    model_chat: &'static str,
    model_image: &'static str,
    model_voice: &'static str,
    language: &'static str,
    agent: &'static str,
    risk: &'static str,
    model: &'static str,
}

fn settings_labels(lang: BotUiLanguage) -> (&'static str, &'static str, SettingsLabels) {
    match lang {
        BotUiLanguage::Ru => (
            "Настройки",
            "Нажмите кнопку, чтобы переключить.",
            SettingsLabels {
                image_gen: "Генерация изображений",
                scheduler: "Планировщик",
                telegram: "Telegram",
                voice_echo: "Эхо голоса",
                rich_messages: "Rich-сообщения",
                msg_buffer: "Буфер сообщений",
                tool_calls: "Вызовы инструментов",
                verbose_errors: "Подробные ошибки",
                proactive: "Проактивность",
                model_chat: "Модель чата",
                model_image: "Модель фото",
                model_voice: "Модель голоса",
                language: "Язык",
                agent: "Агент",
                risk: "Риск",
                model: "Модель",
            },
        ),
        BotUiLanguage::Uk => (
            "Налаштування",
            "Натисніть кнопку, щоб перемкнути.",
            SettingsLabels {
                image_gen: "Генерація зображень",
                scheduler: "Планувальник",
                telegram: "Telegram",
                voice_echo: "Ехо голосу",
                rich_messages: "Rich-повідомлення",
                msg_buffer: "Буфер повідомлень",
                tool_calls: "Виклики інструментів",
                verbose_errors: "Детальні помилки",
                proactive: "Проактивність",
                model_chat: "Модель чату",
                model_image: "Модель фото",
                model_voice: "Модель голосу",
                language: "Мова",
                agent: "Агент",
                risk: "Ризик",
                model: "Модель",
            },
        ),
        BotUiLanguage::En => (
            "Settings",
            "Tap a button to toggle.",
            SettingsLabels {
                image_gen: "Image gen",
                scheduler: "Scheduler",
                telegram: "Telegram",
                voice_echo: "Voice echo",
                rich_messages: "Rich messages",
                msg_buffer: "Msg buffer",
                tool_calls: "Tool calls",
                verbose_errors: "Verbose errors",
                proactive: "Proactive",
                model_chat: "Chat model",
                model_image: "Image model",
                model_voice: "Voice model",
                language: "Language",
                agent: "Agent",
                risk: "Risk",
                model: "Model",
            },
        ),
    }
}

/// Inline keyboard for Telegram `/settings`.
pub fn settings_inline_keyboard(settings: &OpsSettings) -> serde_json::Value {
    let lang = settings.bot_ui_language;
    let labels = settings_labels(lang).2;
    let refresh = match lang {
        BotUiLanguage::Ru => "🔄 Обновить",
        BotUiLanguage::Uk => "🔄 Оновити",
        BotUiLanguage::En => "🔄 Refresh",
    };
    serde_json::json!({
        "inline_keyboard": [
            [{
                "text": format!("🖼 {}: {}", labels.image_gen, on_off(settings.image_gen_enabled, lang)),
                "callback_data": "settings:image_gen:toggle"
            }],
            [{
                "text": format!("⏱ {}: {}", labels.scheduler, on_off(settings.scheduler_enabled, lang)),
                "callback_data": "settings:scheduler:toggle"
            }],
            [{
                "text": format!("📱 {}: {}", labels.telegram, on_off(settings.telegram_enabled, lang)),
                "callback_data": "settings:telegram:toggle"
            }],
            [{
                "text": format!("🎙 {}: {}", labels.voice_echo, on_off(settings.echo_voice_transcript, lang)),
                "callback_data": "settings:voice_echo:toggle"
            }],
            [{
                "text": format!("✨ {}: {}", labels.rich_messages, on_off(settings.rich_messages, lang)),
                "callback_data": "settings:rich_messages:toggle"
            }],
            [{
                "text": format!(
                    "📥 {}: {}",
                    labels.msg_buffer,
                    message_buffer_label(settings.message_buffer_secs, lang)
                ),
                "callback_data": "settings:msg_buffer:toggle"
            }],
            [{
                "text": format!("🔧 {}: {}", labels.tool_calls, on_off(settings.show_tool_calls, lang)),
                "callback_data": "settings:tool_calls:toggle"
            }],
            [{
                "text": format!("🐞 {}: {}", labels.verbose_errors, on_off(settings.verbose_errors, lang)),
                "callback_data": "settings:verbose_errors:toggle"
            }],
            [{
                "text": format!("💬 {}: {}", labels.proactive, on_off(settings.proactive_enabled, lang)),
                "callback_data": "settings:proactive:toggle"
            }],
            [{
                "text": format!("🧩 {}: {}", labels.model_chat, settings.chat_model),
                "callback_data": "settings:model_chat:toggle"
            }],
            [{
                "text": format!("🖼 {}: {}", labels.model_image, settings.image_model),
                "callback_data": "settings:model_image:toggle"
            }],
            [{
                "text": format!("🎤 {}: {}", labels.model_voice, settings.voice_model),
                "callback_data": "settings:model_voice:toggle"
            }],
            [{
                "text": format!("🌐 {}: {}", labels.language, language_label(lang)),
                "callback_data": "settings:bot_lang:toggle"
            }],
            [{
                "text": "🛡 VPN",
                "callback_data": "vpn:menu"
            }],
            [{
                "text": refresh,
                "callback_data": "settings:refresh"
            }],
        ]
    })
}

/// Localized `/stat` section titles for the combined stats + usage card.
pub fn stat_report_header(lang: BotUiLanguage) -> &'static str {
    match lang {
        BotUiLanguage::Ru => "📊 <b>Статистика</b>",
        BotUiLanguage::Uk => "📊 <b>Статистика</b>",
        BotUiLanguage::En => "📊 <b>Stats</b>",
    }
}

pub fn stat_field_labels(lang: BotUiLanguage) -> StatFieldLabels {
    match lang {
        BotUiLanguage::Ru => StatFieldLabels {
            uptime: "Аптайм",
            requests: "LLM-запросы (сессия)",
            tokens: "Токены (сессия)",
            session: "Сессия",
            today: "Сегодня",
            month: "Месяц",
            knopka_err_prefix: "Knopka usage",
            balance: "Баланс ключа",
            balance_unknown: "Баланс сейчас недоступен",
            left: "Осталось",
            spent: "Потрачено",
            no_limit: "без лимита",
            expires: "Действует до",
            bot: "Бот",
            memory: "Память",
            btn_topup: "💳 Пополнить",
            btn_refresh: "🔄 Обновить",
        },
        BotUiLanguage::Uk => StatFieldLabels {
            uptime: "Аптайм",
            requests: "LLM-запити (сесія)",
            tokens: "Токени (сесія)",
            session: "Сесія",
            today: "Сьогодні",
            month: "Місяць",
            knopka_err_prefix: "Knopka usage",
            balance: "Баланс ключа",
            balance_unknown: "Баланс зараз недоступний",
            left: "Залишилось",
            spent: "Витрачено",
            no_limit: "без ліміту",
            expires: "Діє до",
            bot: "Бот",
            memory: "Пам'ять",
            btn_topup: "💳 Поповнити",
            btn_refresh: "🔄 Оновити",
        },
        BotUiLanguage::En => StatFieldLabels {
            uptime: "Uptime",
            requests: "LLM requests (session)",
            tokens: "Tokens (session)",
            session: "Session",
            today: "Today",
            month: "Month",
            knopka_err_prefix: "Knopka usage",
            balance: "Key balance",
            balance_unknown: "Balance unavailable right now",
            left: "Left",
            spent: "Spent",
            no_limit: "no limit",
            expires: "Valid until",
            bot: "Bot",
            memory: "Memory",
            btn_topup: "💳 Top up",
            btn_refresh: "🔄 Refresh",
        },
    }
}

pub struct StatFieldLabels {
    pub uptime: &'static str,
    pub requests: &'static str,
    pub tokens: &'static str,
    pub session: &'static str,
    pub today: &'static str,
    pub month: &'static str,
    pub knopka_err_prefix: &'static str,
    pub balance: &'static str,
    pub balance_unknown: &'static str,
    pub left: &'static str,
    pub spent: &'static str,
    pub no_limit: &'static str,
    pub expires: &'static str,
    pub bot: &'static str,
    pub memory: &'static str,
    pub btn_topup: &'static str,
    pub btn_refresh: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interruption_replies_lead_with_continue_and_dedupe_model_replies() {
        let model = vec![
            "продолжай".to_string(),
            "Проверь тесты".to_string(),
            "Запусти деплой".to_string(),
            "Лишнее".to_string(),
        ];
        let replies = interruption_replies(BotUiLanguage::Ru, &model);
        assert_eq!(
            replies,
            vec![
                "Продолжай",
                "Проверь тесты",
                "Запусти деплой",
                "Что уже сделано?",
                "Начни заново",
                "⌨️ Убрать клавиатуру"
            ]
        );
    }

    #[test]
    fn interruption_replies_without_model_input_are_the_fixed_set() {
        let replies = interruption_replies(BotUiLanguage::En, &[]);
        assert_eq!(
            replies,
            vec![
                "Continue",
                "What is done so far?",
                "Start over",
                "⌨️ Hide keyboard"
            ]
        );
    }
    #[test]
    fn hide_keyboard_label_round_trips_in_every_language() {
        for lang in [BotUiLanguage::Ru, BotUiLanguage::En, BotUiLanguage::Uk] {
            assert!(is_hide_keyboard_label(hide_keyboard_label(lang)));
            assert!(
                interruption_replies(lang, &[])
                    .last()
                    .is_some_and(|r| is_hide_keyboard_label(r))
            );
        }
        assert!(!is_hide_keyboard_label("Continue"));
    }

    #[test]
    fn interruption_prompt_appends_reason_code_when_known() {
        let plain = interruption_prompt(BotUiLanguage::En, None);
        assert!(!plain.contains("Reason code"));
        let coded = interruption_prompt(BotUiLanguage::Ru, Some("rate_limited"));
        assert!(coded.ends_with("\nКод причины: rate_limited"));
        assert_eq!(
            interruption_prompt(BotUiLanguage::Uk, Some("")),
            interruption_prompt(BotUiLanguage::Uk, None)
        );
        assert_eq!(error_kind_code(UserFacingErrorKind::Other), "other");
    }

    use crate::ops::UpdateProgressEvent;

    #[test]
    fn cycles_bot_ui_languages() {
        assert_eq!(next_bot_ui_language(BotUiLanguage::Ru), BotUiLanguage::En);
        assert_eq!(next_bot_ui_language(BotUiLanguage::En), BotUiLanguage::Uk);
        assert_eq!(next_bot_ui_language(BotUiLanguage::Uk), BotUiLanguage::Ru);
    }

    #[test]
    fn builtin_commands_default_to_russian() {
        let cmds = builtin_bot_commands(BotUiLanguage::Ru);
        assert_eq!(cmds[0].0, "start");
        assert!(cmds.iter().any(|(n, _)| *n == "help"));
        assert!(!cmds.iter().any(|(n, _)| *n == "new"));
    }

    #[test]
    fn help_lists_all_builtin_commands() {
        let help = format_help(BotUiLanguage::En);
        assert!(help.contains("/start"));
        assert!(help.contains("/help"));
    }

    #[test]
    fn friendly_error_defaults_to_russian_and_is_localized() {
        let ru = friendly_error_message(
            UserFacingErrorKind::BudgetExhausted,
            BotUiLanguage::default(),
        );
        assert!(!ru.is_empty());
        assert!(ru.contains("баланс"));

        let en = friendly_error_message(UserFacingErrorKind::BudgetExhausted, BotUiLanguage::En);
        assert!(en.to_lowercase().contains("balance") || en.to_lowercase().contains("budget"));
    }

    #[test]
    fn friendly_error_covers_all_kinds() {
        for kind in [
            UserFacingErrorKind::BudgetExhausted,
            UserFacingErrorKind::RateLimited,
            UserFacingErrorKind::Auth,
            UserFacingErrorKind::ContextWindow,
            UserFacingErrorKind::ModelNotFound,
            UserFacingErrorKind::Timeout,
            UserFacingErrorKind::Network,
            UserFacingErrorKind::Other,
        ] {
            for lang in [BotUiLanguage::Ru, BotUiLanguage::En, BotUiLanguage::Uk] {
                assert!(!friendly_error_message(kind, lang).is_empty());
            }
        }
    }

    #[test]
    fn update_card_progress_and_failure_are_localized() {
        for lang in [BotUiLanguage::Ru, BotUiLanguage::En, BotUiLanguage::Uk] {
            let mut state = UpdateCardState::checking();
            let checking = format_update_card(lang, &state);
            assert!(checking.contains("Neuro"));

            state.apply_event(
                &UpdateProgressEvent::Downloading {
                    current: "1.0.19".into(),
                    latest: "1.1.19".into(),
                },
                false,
            );
            let downloading = format_update_card(lang, &state);
            assert!(downloading.contains("1.0.19"));
            assert!(downloading.contains("1.1.19"));

            state.apply_event(
                &UpdateProgressEvent::Error {
                    error: "checksum mismatch".into(),
                },
                false,
            );
            let failed = format_update_card(lang, &state);
            assert!(failed.contains("checksum mismatch"));
            assert!(failed.contains('❌') || failed.contains("checksum"));
        }
    }

    #[test]
    fn update_card_success_only_after_applied_phase() {
        let mut state = UpdateCardState::checking();
        state.apply_event(
            &UpdateProgressEvent::Success {
                version: "1.1.19".into(),
            },
            false,
        );
        let installing = format_update_card(BotUiLanguage::En, &state);
        assert!(!installing.to_lowercase().contains("neuro updated"));
        assert!(installing.contains("Installing"));

        state.mark_applied();
        state.from = Some("1.0.19".into());
        let applied = format_update_card(BotUiLanguage::En, &state);
        assert!(applied.contains("Neuro updated"));
        assert!(applied.to_lowercase().contains("restart"));
    }

    #[test]
    fn applied_update_card_lists_release_notes_for_new_version() {
        let mut state = UpdateCardState::checking();
        state.from = Some("1.2.8".into());
        state.to = Some("1.2.9".into());
        state.mark_applied();
        let ru = format_update_card(BotUiLanguage::Ru, &state);
        assert!(ru.contains("Что нового"));
        assert!(ru.contains("Rich-сообщения"));
        let en = format_update_card(BotUiLanguage::En, &state);
        assert!(en.contains("What's new"));
        assert!(en.contains("Rich messages"));

        state.to = Some("0.0.1".into());
        let unknown = format_update_card(BotUiLanguage::En, &state);
        assert!(!unknown.contains("What's new"));
    }

    #[test]
    fn tips_are_complete_for_every_language() {
        for lang in [BotUiLanguage::Ru, BotUiLanguage::En, BotUiLanguage::Uk] {
            assert_eq!(tip_count(lang), 10);
            for i in 0..tip_count(lang) {
                assert!(format_tip(lang, i).starts_with("💡 <b>"));
            }
            assert_eq!(format_tip(lang, 0), format_tip(lang, tip_count(lang)));
            assert_eq!(
                new_session_keyboard(lang)["inline_keyboard"][0][0]["callback_data"],
                TIP_CALLBACK
            );
        }
    }

    #[test]
    fn startup_keyboard_has_stat_settings_and_news_link() {
        let kb = startup_inline_keyboard(BotUiLanguage::En);
        let rows = kb["inline_keyboard"].as_array().unwrap();
        assert_eq!(rows[0][0]["callback_data"], STARTUP_STAT_CALLBACK);
        assert_eq!(rows[0][1]["callback_data"], STARTUP_SETTINGS_CALLBACK);
        assert_eq!(rows[1][0]["url"], NEWS_FOLDER_URL);
    }

    #[test]
    fn update_card_does_not_claim_success_on_cli_error() {
        let mut state = UpdateCardState::checking();
        state.apply_event(
            &UpdateProgressEvent::Available {
                current: "1.0.19".into(),
                latest: "1.1.19".into(),
            },
            false,
        );
        state.apply_event(
            &UpdateProgressEvent::Error {
                error: "download returned 404".into(),
            },
            false,
        );
        let text = format_update_card(BotUiLanguage::En, &state);
        assert!(text.contains("Update failed"));
        assert!(!text.contains("Neuro updated"));
        assert!(text.contains("404"));
    }

    fn settings_for_test(rich: bool) -> OpsSettings {
        OpsSettings {
            image_gen_enabled: true,
            scheduler_enabled: false,
            telegram_enabled: true,
            echo_voice_transcript: true,
            rich_messages: rich,
            message_buffer_secs: 3,
            show_tool_calls: false,
            verbose_errors: false,
            telegram_alias: "tg".into(),
            agent_alias: "a<b>".into(),
            risk_profile: "low".into(),
            model_provider: "p".into(),
            bot_ui_language: BotUiLanguage::En,
            proactive_enabled: false,
            chat_model: "m & n".into(),
            image_model: "i".into(),
            voice_model: "v".into(),
        }
    }

    #[test]
    fn settings_keyboard_has_rich_messages_toggle_in_every_language() {
        for lang in [BotUiLanguage::Ru, BotUiLanguage::Uk, BotUiLanguage::En] {
            let mut settings = settings_for_test(true);
            settings.bot_ui_language = lang;
            let keyboard = settings_inline_keyboard(&settings).to_string();
            assert!(keyboard.contains("settings:rich_messages:toggle"));
            assert!(format_settings_text(&settings).contains("✨"));
        }
    }

    #[test]
    fn rich_settings_card_is_a_table_with_escaped_values() {
        let html = format_settings_rich(&settings_for_test(true));
        assert!(html.starts_with("<h3>"));
        assert!(html.contains("<table bordered compact>"));
        assert!(html.contains("Rich messages</td><td align=\"right\"><b>ON</b>"));
        assert!(html.contains("<code>m &amp; n</code>"));
        assert!(html.contains("<code>a&lt;b&gt;</code>"));
        assert!(!html.contains('\n'));
    }

    #[test]
    fn classic_html_to_rich_html_turns_newlines_into_breaks_outside_pre() {
        assert_eq!(
            classic_html_to_rich_html("<b>A</b>\nB\n\nC"),
            "<b>A</b><br>B<br><br>C"
        );
        assert_eq!(
            classic_html_to_rich_html("x\n<pre>l1\nl2</pre>\ny"),
            "x<br><pre>l1\nl2</pre><br>y"
        );
        assert_eq!(
            classic_html_to_rich_html("a\n<pre>unclosed\nb"),
            "a<br><pre>unclosed\nb"
        );
    }
}

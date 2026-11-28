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
            format!(
                "✅ <b>{}</b>\n\n{}\n\n{}",
                copy.title_applied, versions, copy.restart_reason
            )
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

struct UpdateCopy {
    title_updating: &'static str,
    title_applied: &'static str,
    title_failed: &'static str,
    title_current: &'static str,
    title_available: &'static str,
    already_current: &'static str,
    check_hint: &'static str,
    restart_reason: &'static str,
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

/// Prompt shown above the quick-reply keyboard after an interrupted turn.
pub fn interruption_prompt(lang: BotUiLanguage) -> String {
    match lang {
        BotUiLanguage::Ru => "Работа прервана. Выбери, как продолжить, или напиши своё.".into(),
        BotUiLanguage::En => {
            "The work was interrupted. Pick how to continue, or type your own.".into()
        }
        BotUiLanguage::Uk => "Роботу перервано. Обери, як продовжити, або напиши своє.".into(),
    }
}

/// Quick replies for an interrupted turn: "continue" first, up to two
/// model-proposed contextual replies, then the fixed fallbacks. Duplicates
/// (case-insensitive) are dropped, so a model that already offered "continue"
/// does not produce two buttons.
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

struct SettingsLabels {
    image_gen: &'static str,
    scheduler: &'static str,
    telegram: &'static str,
    voice_echo: &'static str,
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
                "Начни заново"
            ]
        );
    }

    #[test]
    fn interruption_replies_without_model_input_are_the_fixed_set() {
        let replies = interruption_replies(BotUiLanguage::En, &[]);
        assert_eq!(
            replies,
            vec!["Continue", "What is done so far?", "Start over"]
        );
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
}

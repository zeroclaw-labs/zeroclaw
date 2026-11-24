//! Tailscale control for the Telegram `/settings` «VPN» card: status, install,
//! sign-in link and sign-out.
//!
//! Source of truth is the local `tailscale` daemon (`tailscale status --json`);
//! nothing is cached or mirrored into config.

use crate::agents_ui::AgentsPage;
use anyhow::{Context, Result, bail};
use neuro_config::schema::BotUiLanguage;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use tokio::process::Command;

const INSTALL_SCRIPT_URL: &str = "https://tailscale.com/install.sh";
const INSTALL_SCRIPT_MAX_BYTES: usize = 1_000_000;
const INSTALL_TIMEOUT: Duration = Duration::from_secs(240);
const CMD_TIMEOUT: Duration = Duration::from_secs(20);

/// Snapshot of the local Tailscale node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VpnStatus {
    pub installed: bool,
    /// Backend state: `Running`, `NeedsLogin`, `Stopped`, `Starting`, …
    pub state: String,
    pub host: Option<String>,
    pub tailnet: Option<String>,
    pub account: Option<String>,
    pub ips: Vec<String>,
    /// Sign-in link while the node waits for authentication.
    pub auth_url: Option<String>,
}

impl VpnStatus {
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state == "Running"
    }
}

/// Parse `tailscale status --json`.
#[must_use]
pub fn parse_status(data: &Value) -> VpnStatus {
    let text = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let me = data.get("Self");
    let user_id = me
        .and_then(|m| m.get("UserID"))
        .and_then(Value::as_i64)
        .map(|id| id.to_string());
    let account = user_id.and_then(|id| {
        text(
            data.get("User")
                .and_then(|u| u.get(&id))
                .and_then(|u| u.get("LoginName")),
        )
    });
    VpnStatus {
        installed: true,
        state: text(data.get("BackendState")).unwrap_or_default(),
        host: text(me.and_then(|m| m.get("HostName"))),
        tailnet: text(data.get("CurrentTailnet").and_then(|t| t.get("Name"))),
        account,
        ips: data
            .get("TailscaleIPs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        auth_url: text(data.get("AuthURL")),
    }
}

/// Locate the `tailscale` CLI: `PATH` first, then the usual install spots.
#[must_use]
pub fn binary() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let in_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    });
    in_path.or_else(|| {
        [
            "/usr/bin/tailscale",
            "/usr/local/bin/tailscale",
            "/opt/homebrew/bin/tailscale",
            "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
    })
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

async fn run(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    let child = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(timeout, child)
        .await
        .with_context(|| format!("`{program}` timed out"))?
        .with_context(|| format!("failed to run `{program}`"))?;
    Ok(Output {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

fn needs_privileges(stderr: &str) -> bool {
    let e = stderr.to_ascii_lowercase();
    e.contains("access denied") || e.contains("permission denied") || e.contains("operator")
}

/// Run `tailscale <args>`; retry once through non-interactive `sudo` when the
/// CLI says it needs privileges.
async fn tailscale(args: &[&str], timeout: Duration) -> Result<Output> {
    let bin = binary().context("tailscale is not installed")?;
    let bin = bin.to_string_lossy().into_owned();
    let first = run(&bin, args, timeout).await?;
    if first.ok || !needs_privileges(&first.stderr) {
        return Ok(first);
    }
    let mut sudo_args = vec!["-n", bin.as_str()];
    sudo_args.extend_from_slice(args);
    run("sudo", &sudo_args, timeout).await
}

/// Current node status; `installed == false` when the CLI is missing.
pub async fn status() -> Result<VpnStatus> {
    if binary().is_none() {
        return Ok(VpnStatus::default());
    }
    let out = tailscale(&["status", "--json"], CMD_TIMEOUT).await?;
    match serde_json::from_str::<Value>(&out.stdout) {
        Ok(data) => Ok(parse_status(&data)),
        Err(_) => bail!(
            "tailscale did not report a status: {}",
            tail(&format!("{}{}", out.stderr, out.stdout))
        ),
    }
}

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(4)..].join(" | ")
}

/// Download and run Tailscale's official installer (Linux only).
pub async fn install() -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!(
            "automatic install works on Linux only; on macOS install Tailscale from the \
             App Store or `brew install --cask tailscale`"
        );
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("failed to build HTTP client")?;
    let resp = client
        .get(INSTALL_SCRIPT_URL)
        .send()
        .await
        .context("failed to download the Tailscale installer")?
        .error_for_status()
        .context("the Tailscale installer download was refused")?;
    let body = resp.bytes().await.context("failed to read the installer")?;
    if body.is_empty() || body.len() > INSTALL_SCRIPT_MAX_BYTES {
        bail!("unexpected installer size ({} bytes)", body.len());
    }
    let dir = tempfile::tempdir().context("failed to create a temp dir")?;
    let script = dir.path().join("tailscale-install.sh");
    tokio::fs::write(&script, &body)
        .await
        .context("failed to save the installer")?;
    let script = script.to_string_lossy().into_owned();
    let is_root = run("id", &["-u"], CMD_TIMEOUT)
        .await
        .map(|o| o.stdout.trim() == "0")
        .unwrap_or(false);
    let out = if is_root {
        run("sh", &[&script], INSTALL_TIMEOUT).await?
    } else {
        run("sudo", &["-n", "sh", &script], INSTALL_TIMEOUT).await?
    };
    if !out.ok {
        bail!(
            "installer failed: {}{}",
            tail(&out.stderr),
            if is_root {
                ""
            } else {
                " (non-root: passwordless sudo is required)"
            }
        );
    }
    Ok(())
}

/// Start sign-in and return the status carrying the authentication link.
pub async fn login() -> Result<VpnStatus> {
    // `up` blocks until authenticated; a short timeout is enough to make the
    // daemon publish `AuthURL`.
    let _ = tailscale(&["up", "--timeout=4s"], Duration::from_secs(30)).await?;
    let mut last = status().await?;
    for _ in 0..8 {
        if last.is_running() || last.auth_url.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        last = status().await?;
    }
    Ok(last)
}

/// Sign the node out of its tailnet.
pub async fn logout() -> Result<()> {
    let out = tailscale(&["logout"], CMD_TIMEOUT).await?;
    if !out.ok {
        bail!("tailscale logout failed: {}", tail(&out.stderr));
    }
    Ok(())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

struct Texts {
    title: &'static str,
    not_installed: &'static str,
    state: &'static str,
    host: &'static str,
    account: &'static str,
    tailnet: &'static str,
    ips: &'static str,
    signed_out: &'static str,
    btn_install: &'static str,
    btn_login: &'static str,
    btn_logout: &'static str,
    btn_open: &'static str,
    btn_refresh: &'static str,
    btn_back: &'static str,
    confirm_install: &'static str,
    btn_confirm_install: &'static str,
    confirm_logout: &'static str,
    btn_confirm_logout: &'static str,
    cancel: &'static str,
    working: &'static str,
}

fn texts(lang: BotUiLanguage) -> Texts {
    match lang {
        BotUiLanguage::Ru => Texts {
            title: "🛡 <b>VPN (Tailscale)</b>",
            not_installed: "Tailscale не установлен на этом хосте.",
            state: "Состояние",
            host: "Хост",
            account: "Аккаунт",
            tailnet: "Сеть",
            ips: "Адреса",
            signed_out: "Вход не выполнен. Нажмите «Войти» и откройте ссылку авторизации.",
            btn_install: "⬇️ Скачать и установить",
            btn_login: "🔑 Войти",
            btn_logout: "🚪 Выйти",
            btn_open: "🔗 Открыть ссылку авторизации",
            btn_refresh: "🔄 Обновить",
            btn_back: "◀️ Настройки",
            confirm_install: "Будет скачан официальный установщик с tailscale.com и запущен с правами root (через sudo без пароля). Продолжить?",
            btn_confirm_install: "✅ Установить",
            confirm_logout: "Выйти из аккаунта Tailscale на этом хосте? Доступ к tailnet пропадёт до нового входа.",
            btn_confirm_logout: "🚪 Да, выйти",
            cancel: "◀️ Отмена",
            working: "⏳ Выполняю…",
        },
        BotUiLanguage::Uk => Texts {
            title: "🛡 <b>VPN (Tailscale)</b>",
            not_installed: "Tailscale не встановлено на цьому хості.",
            state: "Стан",
            host: "Хост",
            account: "Акаунт",
            tailnet: "Мережа",
            ips: "Адреси",
            signed_out: "Вхід не виконано. Натисніть «Увійти» і відкрийте посилання авторизації.",
            btn_install: "⬇️ Завантажити і встановити",
            btn_login: "🔑 Увійти",
            btn_logout: "🚪 Вийти",
            btn_open: "🔗 Відкрити посилання авторизації",
            btn_refresh: "🔄 Оновити",
            btn_back: "◀️ Налаштування",
            confirm_install: "Буде завантажено офіційний встановлювач з tailscale.com і запущено з правами root (через sudo без пароля). Продовжити?",
            btn_confirm_install: "✅ Встановити",
            confirm_logout: "Вийти з акаунта Tailscale на цьому хості? Доступ до tailnet зникне до нового входу.",
            btn_confirm_logout: "🚪 Так, вийти",
            cancel: "◀️ Скасувати",
            working: "⏳ Виконую…",
        },
        BotUiLanguage::En => Texts {
            title: "🛡 <b>VPN (Tailscale)</b>",
            not_installed: "Tailscale is not installed on this host.",
            state: "State",
            host: "Host",
            account: "Account",
            tailnet: "Tailnet",
            ips: "Addresses",
            signed_out: "Not signed in. Tap “Sign in” and open the authentication link.",
            btn_install: "⬇️ Download & install",
            btn_login: "🔑 Sign in",
            btn_logout: "🚪 Sign out",
            btn_open: "🔗 Open the sign-in link",
            btn_refresh: "🔄 Refresh",
            btn_back: "◀️ Settings",
            confirm_install: "The official installer will be downloaded from tailscale.com and run as root (passwordless sudo). Continue?",
            btn_confirm_install: "✅ Install",
            confirm_logout: "Sign out of Tailscale on this host? Tailnet access ends until you sign in again.",
            btn_confirm_logout: "🚪 Yes, sign out",
            cancel: "◀️ Cancel",
            working: "⏳ Working…",
        },
    }
}

/// «Working…» placeholder shown while a slow step runs.
#[must_use]
pub fn working_card(lang: BotUiLanguage) -> AgentsPage {
    let t = texts(lang);
    AgentsPage {
        text: format!("{}\n\n{}", t.title, t.working),
        keyboard: serde_json::json!({ "inline_keyboard": [] }),
    }
}

/// Main card: status plus the buttons that make sense for it.
#[must_use]
pub fn vpn_card(status: &VpnStatus, note: Option<&str>, lang: BotUiLanguage) -> AgentsPage {
    let t = texts(lang);
    let mut text = t.title.to_string();
    let mut rows: Vec<Vec<Value>> = Vec::new();
    if !status.installed {
        text.push_str(&format!("\n\n{}", t.not_installed));
        rows.push(vec![serde_json::json!({
            "text": t.btn_install, "callback_data": "vpn:install"
        })]);
    } else {
        let icon = if status.is_running() { "🟢" } else { "🔴" };
        text.push_str(&format!(
            "\n\n{icon} {}: <b>{}</b>",
            t.state,
            esc(if status.state.is_empty() {
                "—"
            } else {
                &status.state
            })
        ));
        for (label, value) in [
            (t.host, status.host.clone()),
            (t.account, status.account.clone()),
            (t.tailnet, status.tailnet.clone()),
            (
                t.ips,
                (!status.ips.is_empty()).then(|| status.ips.join(", ")),
            ),
        ] {
            if let Some(v) = value {
                text.push_str(&format!("\n{label}: <code>{}</code>", esc(&v)));
            }
        }
        if status.is_running() {
            rows.push(vec![serde_json::json!({
                "text": t.btn_logout, "callback_data": "vpn:logout"
            })]);
        } else {
            text.push_str(&format!("\n\n{}", t.signed_out));
            if let Some(url) = &status.auth_url {
                rows.push(vec![serde_json::json!({ "text": t.btn_open, "url": url })]);
            }
            rows.push(vec![serde_json::json!({
                "text": t.btn_login, "callback_data": "vpn:login"
            })]);
        }
    }
    if let Some(note) = note {
        text.push_str(&format!("\n\n{}", esc(note)));
    }
    rows.push(vec![
        serde_json::json!({ "text": t.btn_refresh, "callback_data": "vpn:menu" }),
        serde_json::json!({ "text": t.btn_back, "callback_data": "settings:refresh" }),
    ]);
    AgentsPage {
        text,
        keyboard: serde_json::json!({ "inline_keyboard": rows }),
    }
}

/// Confirmation before a risky step: `kind` is `install` or `logout`.
#[must_use]
pub fn confirm_card(kind: &str, lang: BotUiLanguage) -> AgentsPage {
    let t = texts(lang);
    let (body, yes) = if kind == "install" {
        (t.confirm_install, t.btn_confirm_install)
    } else {
        (t.confirm_logout, t.btn_confirm_logout)
    };
    AgentsPage {
        text: format!("{}\n\n{body}", t.title),
        keyboard: serde_json::json!({ "inline_keyboard": [
            [{ "text": yes, "callback_data": format!("vpn:{kind}ok") }],
            [{ "text": t.cancel, "callback_data": "vpn:menu" }],
        ] }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> Value {
        serde_json::json!({
            "BackendState": "Running",
            "TailscaleIPs": ["100.64.0.1", "fd7a::1"],
            "Self": {"HostName": "box", "UserID": 42},
            "CurrentTailnet": {"Name": "me@example.com"},
            "User": {"42": {"LoginName": "me@example.com"}}
        })
    }

    #[test]
    fn parses_running_status() {
        let s = parse_status(&running());
        assert!(s.installed && s.is_running());
        assert_eq!(s.host.as_deref(), Some("box"));
        assert_eq!(s.account.as_deref(), Some("me@example.com"));
        assert_eq!(s.ips.len(), 2);
        assert_eq!(s.auth_url, None);
    }

    #[test]
    fn parses_needs_login_with_link() {
        let s = parse_status(&serde_json::json!({
            "BackendState": "NeedsLogin",
            "AuthURL": "https://login.tailscale.com/a/abc"
        }));
        assert!(!s.is_running());
        assert_eq!(
            s.auth_url.as_deref(),
            Some("https://login.tailscale.com/a/abc")
        );
    }

    #[test]
    fn card_buttons_follow_state() {
        let ru = BotUiLanguage::Ru;
        let missing = vpn_card(&VpnStatus::default(), None, ru)
            .keyboard
            .to_string();
        assert!(missing.contains("vpn:install") && !missing.contains("vpn:login"));
        let up = vpn_card(&parse_status(&running()), None, ru)
            .keyboard
            .to_string();
        assert!(up.contains("vpn:logout") && !up.contains("vpn:login"));
        let out = vpn_card(
            &parse_status(&serde_json::json!({
                "BackendState": "NeedsLogin",
                "AuthURL": "https://login.tailscale.com/a/abc"
            })),
            None,
            ru,
        )
        .keyboard
        .to_string();
        assert!(out.contains("vpn:login") && out.contains("login.tailscale.com"));
        assert!(!out.contains("vpn:logout"));
    }

    #[test]
    fn risky_steps_need_confirmation() {
        let c = confirm_card("install", BotUiLanguage::En)
            .keyboard
            .to_string();
        assert!(c.contains("vpn:installok") && c.contains("vpn:menu"));
        let c = confirm_card("logout", BotUiLanguage::En)
            .keyboard
            .to_string();
        assert!(c.contains("vpn:logoutok"));
    }
}

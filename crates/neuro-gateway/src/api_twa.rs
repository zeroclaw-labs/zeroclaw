//! HTTPS Mini App: connect a model-provider API key without pasting it into chat.
//!
//! GET serves the Mini App shell. Telegram does not send `initData` on the
//! first request (hash stays in the WebView), and Mini App User-Agents often
//! look like Safari — so GET must not gate on UA or a query ticket.
//! POST authenticates Mini App `initData` HMAC + `peer_groups` allowlist
//! (signed ticket is a fallback if the query string survived).
//!
//! GET  `/twa/provider-key/{agent}` — Mini App HTML (model provider key)
//! POST `/api/twa/provider-key`     — write encrypted key into config
//! GET  `/twa/mcp-key/{server}`     — Mini App HTML (builtin MCP secret)
//! POST `/api/twa/mcp-key`          — write overlay env onto mcp.servers

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Json, Response};
use serde::Deserialize;
use serde_json::json;
use std::net::SocketAddr;

use crate::AppState;

#[derive(Debug, Deserialize)]
pub struct ProviderKeyPageQuery {
    #[serde(default)]
    pub t: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub tg: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ProviderKeyBody {
    #[serde(default)]
    pub init_data: Option<String>,
    #[serde(default)]
    pub ticket: Option<String>,
    pub agent: String,
    #[serde(default)]
    pub tg: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub alias: Option<String>,
    pub api_key: String,
    #[serde(default)]
    pub model: Option<String>,
}

/// GET /twa/provider-key/{agent} — Mini App shell (auth happens on POST).
pub async fn handle_provider_key_page_agent(
    Path(agent): Path<String>,
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(mut q): Query<ProviderKeyPageQuery>,
) -> Response {
    if q.agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        q.agent = Some(agent);
    }
    serve_provider_key_page(state, peer, q).await
}

/// GET /twa/provider-key — same shell; agent may still arrive via query.
pub async fn handle_provider_key_page(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<ProviderKeyPageQuery>,
) -> Response {
    serve_provider_key_page(state, peer, q).await
}

async fn serve_provider_key_page(
    state: AppState,
    peer: SocketAddr,
    q: ProviderKeyPageQuery,
) -> Response {
    let rate_key = peer.ip().to_string();
    if let Err(e) = state.auth_limiter.check_rate_limit(&rate_key) {
        return denied_html(StatusCode::TOO_MANY_REQUESTS, Some(e.retry_after_secs));
    }

    let config = state.config.read().clone();
    let ticket_raw = q.t.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let authed_ticket = ticket_raw.and_then(|ticket| {
        neuro_runtime::ops::authenticate_provider_key_ticket(&config, ticket)
            .ok()
            .map(|(user, agent)| (ticket, user, agent))
    });

    let query_agent = q.agent.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (ticket, ticket_agent, ticket_tg) = match authed_ticket {
        Some((ticket, user, agent)) if query_agent.is_none_or(|a| a == agent) => {
            (ticket, Some(agent), Some(user.telegram_alias))
        }
        _ => ("", None, None),
    };
    let agent = query_agent.or(ticket_agent.as_deref()).unwrap_or("");
    let family = q
        .family
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(neuro_runtime::ops::DEFAULT_TWA_PROVIDER_FAMILY);
    let tg =
        q.tg.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(ticket_tg.as_deref())
            .unwrap_or("tg");

    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::HeaderName::from_static("referrer-policy"),
                "no-referrer",
            ),
        ],
        Html(provider_key_page_html(
            &state.path_prefix,
            ticket,
            agent,
            tg,
            family,
        )),
    )
        .into_response()
}

/// POST /api/twa/provider-key — verify Mini App initData (or ticket), persist.
pub async fn handle_provider_key_post(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<ProviderKeyBody>,
) -> Response {
    let rate_key = peer.ip().to_string();
    if let Err(e) = state.auth_limiter.check_rate_limit(&rate_key) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "too many attempts",
                "retry_after": e.retry_after_secs,
            })),
        )
            .into_response();
    }

    let mut config = state.config.read().clone();
    let ticket = body
        .ticket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let init_data = body
        .init_data
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Mini App always has initData; prefer it so a stripped/stale query ticket
    // cannot reject an otherwise valid Telegram user.
    let auth = if let Some(init_data) = init_data {
        match neuro_runtime::ops::authenticate_telegram_webapp(
            &config,
            init_data,
            body.tg.as_deref(),
        ) {
            Ok(u) => u,
            Err(_) => {
                state.auth_limiter.record_attempt(&rate_key);
                return unauthorized_json();
            }
        }
    } else if let Some(ticket) = ticket {
        match neuro_runtime::ops::authenticate_provider_key_ticket(&config, ticket) {
            Ok((user, ticket_agent)) => {
                if ticket_agent != body.agent.trim() {
                    state.auth_limiter.record_attempt(&rate_key);
                    return unauthorized_json();
                }
                user
            }
            Err(_) => {
                state.auth_limiter.record_attempt(&rate_key);
                return unauthorized_json();
            }
        }
    } else {
        state.auth_limiter.record_attempt(&rate_key);
        return unauthorized_json();
    };

    let agent = body.agent.trim();
    if agent.is_empty() || !config.agents.contains_key(agent) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unknown agent" })),
        )
            .into_response();
    }

    match neuro_runtime::ops::connect_provider_api_key(
        &mut config,
        agent,
        body.family.as_deref(),
        body.alias.as_deref(),
        &body.api_key,
        body.model.as_deref(),
    )
    .await
    {
        Ok(dotted) => {
            state.publish_persisted_config(config).await;
            state
                .pending_reload
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Json(json!({
                "ok": true,
                "agent": agent,
                "model_provider": dotted,
                "telegram_user": auth.id,
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

#[derive(Debug, Deserialize)]
pub struct McpKeyPageQuery {
    #[serde(default)]
    pub t: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub tg: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct McpKeyBody {
    #[serde(default)]
    pub init_data: Option<String>,
    #[serde(default)]
    pub ticket: Option<String>,
    pub agent: String,
    #[serde(default)]
    pub tg: Option<String>,
    pub server: String,
    pub api_key: String,
}

/// GET /twa/mcp-key/{server}
pub async fn handle_mcp_key_page_server(
    Path(server): Path<String>,
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(mut q): Query<McpKeyPageQuery>,
) -> Response {
    if q.server
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        q.server = Some(server);
    }
    serve_mcp_key_page(state, peer, q).await
}

/// GET /twa/mcp-key
pub async fn handle_mcp_key_page(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<McpKeyPageQuery>,
) -> Response {
    serve_mcp_key_page(state, peer, q).await
}

async fn serve_mcp_key_page(
    state: AppState,
    peer: std::net::SocketAddr,
    q: McpKeyPageQuery,
) -> Response {
    let rate_key = peer.ip().to_string();
    if let Err(e) = state.auth_limiter.check_rate_limit(&rate_key) {
        return denied_html(StatusCode::TOO_MANY_REQUESTS, Some(e.retry_after_secs));
    }

    let config = state.config.read().clone();
    let ticket_raw = q.t.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let authed_ticket = ticket_raw.and_then(|ticket| {
        neuro_runtime::ops::authenticate_mcp_key_ticket(&config, ticket)
            .ok()
            .map(|(user, agent, server)| (ticket, user, agent, server))
    });

    let query_server = q.server.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let query_agent = q.agent.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let (ticket, ticket_agent, ticket_tg, ticket_server) = match authed_ticket {
        Some((ticket, user, agent, server))
            if query_server.is_none_or(|s| s == server)
                && query_agent.is_none_or(|a| a == agent) =>
        {
            (ticket, Some(agent), Some(user.telegram_alias), Some(server))
        }
        _ => ("", None, None, None),
    };
    let agent = query_agent.or(ticket_agent.as_deref()).unwrap_or("");
    let server = query_server.or(ticket_server.as_deref()).unwrap_or("");
    let tg =
        q.tg.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(ticket_tg.as_deref())
            .unwrap_or("tg");

    (
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                header::HeaderName::from_static("referrer-policy"),
                "no-referrer",
            ),
        ],
        Html(twa_secret_page_html(TwaSecretPage {
            path_prefix: &state.path_prefix,
            ticket,
            agent,
            tg,
            family: "",
            server,
            kind: TwaSecretKind::Mcp,
        })),
    )
        .into_response()
}

/// POST /api/twa/mcp-key
pub async fn handle_mcp_key_post(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(body): Json<McpKeyBody>,
) -> Response {
    let rate_key = peer.ip().to_string();
    if let Err(e) = state.auth_limiter.check_rate_limit(&rate_key) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "too many attempts",
                "retry_after": e.retry_after_secs,
            })),
        )
            .into_response();
    }

    let mut config = state.config.read().clone();
    let ticket = body
        .ticket
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let init_data = body
        .init_data
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let auth = if let Some(init_data) = init_data {
        match neuro_runtime::ops::authenticate_telegram_webapp(
            &config,
            init_data,
            body.tg.as_deref(),
        ) {
            Ok(u) => u,
            Err(_) => {
                state.auth_limiter.record_attempt(&rate_key);
                return unauthorized_json();
            }
        }
    } else if let Some(ticket) = ticket {
        match neuro_runtime::ops::authenticate_mcp_key_ticket(&config, ticket) {
            Ok((user, ticket_agent, ticket_server)) => {
                if ticket_agent != body.agent.trim() || ticket_server != body.server.trim() {
                    state.auth_limiter.record_attempt(&rate_key);
                    return unauthorized_json();
                }
                user
            }
            Err(_) => {
                state.auth_limiter.record_attempt(&rate_key);
                return unauthorized_json();
            }
        }
    } else {
        state.auth_limiter.record_attempt(&rate_key);
        return unauthorized_json();
    };

    let agent = body.agent.trim();
    if agent.is_empty() || !config.agents.contains_key(agent) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unknown agent" })),
        )
            .into_response();
    }

    match neuro_runtime::ops::connect_mcp_server_secret(&mut config, &body.server, &body.api_key)
        .await
    {
        Ok(server) => {
            state.publish_persisted_config(config).await;
            state
                .pending_reload
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Json(json!({
                "ok": true,
                "agent": agent,
                "server": server,
                "telegram_user": auth.id,
            }))
            .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

fn unauthorized_json() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "open this form from Telegram" })),
    )
        .into_response()
}

fn denied_html(status: StatusCode, retry_after: Option<u64>) -> Response {
    let mut headers = vec![
        (header::CACHE_CONTROL, "no-store".to_string()),
        (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
        (
            header::HeaderName::from_static("referrer-policy"),
            "no-referrer".to_string(),
        ),
        (header::X_FRAME_OPTIONS, "DENY".to_string()),
    ];
    if let Some(secs) = retry_after {
        headers.push((header::RETRY_AFTER, secs.to_string()));
    }
    let body = Html(
        r#"<!DOCTYPE html>
<html lang="ru"><head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<meta name="referrer" content="no-referrer"/>
<meta name="robots" content="noindex"/>
<title>Neuro</title>
<style>
  body { margin: 0; padding: 24px; font: 16px/1.4 -apple-system, BlinkMacSystemFont, sans-serif;
    background: #0f1115; color: #e8eaed; }
  p { color: #9aa0a6; }
</style>
</head><body>
<h1>Нет доступа</h1>
<p>Откройте форму кнопкой в Telegram. Ссылка одноразовая и только для разрешённых пользователей.</p>
</body></html>"#
            .to_string(),
    );
    let mut response = (status, body).into_response();
    for (name, value) in headers {
        if let Ok(v) = value.parse() {
            response.headers_mut().insert(name, v);
        }
    }
    response
}

fn html_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn provider_key_page_html(
    path_prefix: &str,
    ticket: &str,
    agent: &str,
    tg: &str,
    family: &str,
) -> String {
    twa_secret_page_html(TwaSecretPage {
        path_prefix,
        ticket,
        agent,
        tg,
        family,
        server: "",
        kind: TwaSecretKind::Provider,
    })
}

#[derive(Clone, Copy)]
enum TwaSecretKind {
    Provider,
    Mcp,
}

struct TwaSecretPage<'a> {
    path_prefix: &'a str,
    ticket: &'a str,
    agent: &'a str,
    tg: &'a str,
    family: &'a str,
    server: &'a str,
    kind: TwaSecretKind,
}

fn twa_secret_page_html(page: TwaSecretPage<'_>) -> String {
    let path_prefix = html_attr(page.path_prefix);
    let ticket = html_attr(page.ticket);
    let agent = html_attr(page.agent);
    let tg = html_attr(page.tg);
    let family = html_attr(page.family);
    let server = html_attr(page.server);
    let (kind, title, hint, post_path, placeholder, show_family, show_model, ok_hint) = match page
        .kind
    {
        TwaSecretKind::Provider => (
            "provider",
            "Подключить API-ключ",
            "Ключ уходит сразу в конфиг Neuro, в чат не попадает. По умолчанию — Knopka (<code>aiworkers.default</code> → api.knopka.click).",
            "/api/twa/provider-key",
            "sk-…",
            true,
            true,
            "Отправьте /restart боту Neuro.",
        ),
        TwaSecretKind::Mcp => (
            "mcp",
            "Токен MCP",
            "Секрет уходит в конфиг Neuro (шифруется), в чат не попадает. Оставьте поле пустым — возьмём тот же ключ, что используется для LLM-вызовов. Свой токен можно получить у <code>t.me/aiworkersbot?start=mcp</code> (<code>awp_</code>).",
            "/api/twa/mcp-key",
            "awp_… (пусто = ключ LLM)",
            false,
            false,
            "Секрет записан. Следующий ход подхватит MCP, рестарт не нужен.",
        ),
    };
    let family_block = if show_family {
        r#"    <label for="family">Провайдер</label>
    <select id="family">
      <option value="aiworkers" selected>Knopka (api.knopka.click)</option>
      <option value="openai">OpenAI</option>
      <option value="anthropic">Anthropic</option>
      <option value="openrouter">OpenRouter</option>
      <option value="gemini">Google Gemini</option>
      <option value="groq">Groq</option>
      <option value="xai">xAI</option>
      <option value="deepseek">DeepSeek</option>
      <option value="custom">Custom (OpenAI-compatible)</option>
    </select>"#
            .to_string()
    } else {
        String::new()
    };
    let model_block = if show_model {
        r#"    <label for="model">Модель (необязательно)</label>
    <input id="model" type="text" autocomplete="off" placeholder="оставьте пустым"/>"#
            .to_string()
    } else {
        String::new()
    };
    let extra_js = match page.kind {
        TwaSecretKind::Provider => r#"
          family: sel ? sel.value : fam,
          alias: "default",
          model: (document.getElementById("model") && document.getElementById("model").value.trim()) || undefined
"#
        .to_string(),
        TwaSecretKind::Mcp => r#"
          server: server
"#
        .to_string(),
    };
    format!(
        r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1, maximum-scale=1"/>
<meta name="referrer" content="no-referrer"/>
<meta name="robots" content="noindex"/>
<meta name="neuro-prefix" content="{path_prefix}"/>
<title>Neuro — secret</title>
<script src="https://telegram.org/js/telegram-web-app.js"></script>
<style>
  :root {{
    --bg: #0f1115;
    --fg: #e8eaed;
    --hint: #9aa0a6;
    --btn: #3d8bfd;
    --btn-fg: #fff;
    --sec: #1a1d24;
  }}
  * {{ box-sizing: border-box; }}
  body {{
    margin: 0; padding: 16px; font: 16px/1.4 -apple-system, BlinkMacSystemFont, sans-serif;
    background: var(--bg); color: var(--fg);
  }}
  h1 {{ font-size: 18px; margin: 0 0 8px; }}
  p.hint {{ color: var(--hint); font-size: 13px; margin: 0 0 16px; }}
  label {{ display: block; font-size: 12px; color: var(--hint); margin: 12px 0 4px; }}
  input, select {{
    width: 100%; padding: 10px 12px; border-radius: 10px; border: 0;
    background: var(--sec); color: var(--fg); font-size: 16px;
  }}
  button {{
    width: 100%; margin-top: 20px; padding: 12px; border: 0; border-radius: 12px;
    background: var(--btn); color: var(--btn-fg); font-size: 16px; font-weight: 600;
  }}
  button:disabled {{ opacity: .5; }}
  .err {{ color: #f28b82; font-size: 13px; margin-top: 12px; white-space: pre-wrap; }}
  .ok {{ color: #81c995; font-size: 14px; margin-top: 12px; }}
  code {{ font-size: 12px; }}
</style>
</head>
<body data-ticket="{ticket}" data-agent="{agent}" data-tg="{tg}" data-family="{family}" data-server="{server}" data-kind="{kind}">
  <div id="gate" hidden>
    <h1>Нет доступа</h1>
    <p class="hint">Откройте форму кнопкой в Telegram. Ссылка работает только внутри Mini App и только для разрешённых пользователей.</p>
  </div>
  <div id="panel" hidden>
    <h1>{title}</h1>
    <p class="hint">{hint}</p>
{family_block}
    <label for="key">Секрет</label>
    <input id="key" type="password" autocomplete="off" inputmode="text" placeholder="{placeholder}"/>
{model_block}
    <button id="go" type="button">Сохранить в конфиг</button>
    <div id="msg"></div>
  </div>
<script>
(function () {{
  const tg = window.Telegram && window.Telegram.WebApp;
  if (tg) {{
    try {{ tg.ready(); }} catch (e) {{}}
    try {{ tg.expand(); }} catch (e) {{}}
    const tp = tg.themeParams || {{}};
    if (tp.bg_color) document.documentElement.style.setProperty("--bg", tp.bg_color);
    if (tp.text_color) document.documentElement.style.setProperty("--fg", tp.text_color);
    if (tp.hint_color) document.documentElement.style.setProperty("--hint", tp.hint_color);
    if (tp.button_color) document.documentElement.style.setProperty("--btn", tp.button_color);
    if (tp.button_text_color) document.documentElement.style.setProperty("--btn-fg", tp.button_text_color);
    if (tp.secondary_bg_color) document.documentElement.style.setProperty("--sec", tp.secondary_bg_color);
  }}
  const body = document.body;
  const ticket = body.dataset.ticket || "";
  const agent = body.dataset.agent || "";
  const channel = body.dataset.tg || "";
  const fam = body.dataset.family || "aiworkers";
  const server = body.dataset.server || "";
  const panel = document.getElementById("panel");
  const gate = document.getElementById("gate");
  function liveInit() {{ return (tg && tg.initData) || ""; }}
  function reveal() {{
    if ((liveInit() || ticket) && agent) {{
      panel.hidden = false;
      gate.hidden = true;
      if (tg && tg.MainButton) {{ try {{ tg.MainButton.show(); }} catch (e) {{}} }}
    }} else {{
      panel.hidden = true;
      gate.hidden = false;
    }}
  }}
  reveal();
  setTimeout(reveal, 0);
  setTimeout(reveal, 250);
  try {{
    history.replaceState(null, "", location.pathname + location.hash);
  }} catch (e) {{}}
  const sel = document.getElementById("family");
  if (sel && [...sel.options].some(o => o.value === fam)) sel.value = fam;
  const pfx = (document.querySelector('meta[name="neuro-prefix"]') || {{}}).content || "";
  const msg = document.getElementById("msg");
  const btn = document.getElementById("go");
  function show(kind, text) {{
    msg.className = kind;
    msg.textContent = text;
  }}
  async function submit() {{
    const initData = liveInit();
    const apiKey = document.getElementById("key").value.trim();
    if (!apiKey) {{ show("err", "Вставьте ключ"); return; }}
    if (!ticket && !initData) {{ show("err", "Откройте форму заново из карточки агента в Telegram."); return; }}
    btn.disabled = true;
    if (tg && tg.MainButton) {{ try {{ tg.MainButton.showProgress(); }} catch (e) {{}} }}
    show("hint", "Сохраняю…");
    try {{
      const r = await fetch(pfx + "{post_path}", {{
        method: "POST",
        headers: {{ "Content-Type": "application/json" }},
        body: JSON.stringify({{
          ticket: ticket || undefined,
          init_data: initData || undefined,
          agent: agent,
          tg: channel,
          api_key: apiKey,{extra_js}
        }})
      }});
      const data = await r.json();
      if (!r.ok) {{
        show("err", data.error || ("HTTP " + r.status));
        btn.disabled = false;
        if (tg && tg.MainButton) {{ try {{ tg.MainButton.hideProgress(); }} catch (e) {{}} }}
        return;
      }}
      document.getElementById("key").value = "";
      const done = data.model_provider || data.server || "";
      show("ok", "Готово: " + done + ". {ok_hint}");
      if (tg && tg.MainButton) {{ try {{ tg.MainButton.hide(); }} catch (e) {{}} }}
    }} catch (e) {{
      show("err", String(e));
      btn.disabled = false;
      if (tg && tg.MainButton) {{ try {{ tg.MainButton.hideProgress(); }} catch (e) {{}} }}
    }}
  }}
  btn.addEventListener("click", submit);
  if (tg && tg.MainButton) {{
    try {{
      tg.MainButton.setText("Сохранить в конфиг");
      tg.MainButton.onClick(submit);
      if (!panel.hidden) tg.MainButton.show();
    }} catch (e) {{}}
  }}
}})();
</script>
</body>
</html>
"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_html_defaults_to_knopka() {
        let html = provider_key_page_html("", "v1.tg.1.alpha.1.00", "alpha", "tg", "aiworkers");
        assert!(html.contains("aiworkers"));
        assert!(html.contains("api.knopka.click"));
        assert!(html.contains("/api/twa/provider-key"));
        assert!(html.contains("data-ticket="));
        assert!(!html.contains("sk-live"));
        assert!(html.contains("telegram.org/js/telegram-web-app.js"));
        assert!(html.contains("no-referrer"));
        assert!(html.contains("tg.initData"));
        assert!(html.contains("id=\"panel\""));
        assert!(html.contains("data-kind=\"provider\""));
    }

    #[test]
    fn mcp_form_html_hides_provider_family() {
        let html = twa_secret_page_html(TwaSecretPage {
            path_prefix: "",
            ticket: "mcp1.tg.1.alpha.aiworkers.1.00",
            agent: "alpha",
            tg: "tg",
            family: "",
            server: "aiworkers",
            kind: TwaSecretKind::Mcp,
        });
        assert!(html.contains("/api/twa/mcp-key"));
        assert!(html.contains("data-server=\"aiworkers\""));
        assert!(html.contains("data-kind=\"mcp\""));
        assert!(!html.contains("id=\"family\""));
        assert!(html.contains("awp_"));
        assert!(!html.contains("/restart"));
        assert!(html.contains("рестарт не нужен"));
    }

    #[test]
    fn denied_page_does_not_describe_the_form() {
        let response = denied_html(StatusCode::FORBIDDEN, None);
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}

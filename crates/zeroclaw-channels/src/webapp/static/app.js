// Chat web app — plain vanilla JS, no dependencies, no build step.
//
// States: not-paired (pairing form) and chat (message list + composer).
// All user-facing text lives in STRINGS below so the app can be localised
// later. Message bodies are only ever inserted via textContent.
//
// Every URL is relative ("api/me", not "/api/me"), so the app works both at
// the root of its own host and under a reverse-proxy prefix such as /nick/.

(() => {
// Everything lives inside this function: a top-level `function postMessage`
// replaced window.postMessage, which browser extensions call.
"use strict";

const STRINGS = {
  appTitle: "Chat",
  pairHeading: "Pair this device",
  pairSub: "Run `zeroclaw channel webapp-pair` on the host to get a code.",
  codeLabel: "Pairing code",
  nameLabel: "Device name",
  pairButton: "Pair",
  pairingFailed: "That code is not valid (expired, used, or wrong).",
  rateLimited: "Too many attempts. Wait a few minutes and try again.",
  unexpectedError: "Something went wrong. Try again.",
  sendButton: "Send",
  messagePlaceholder: "Message",
  signOut: "Sign out this device",
  retry: "Retry",
  tooLong: "Message is longer than the server allows. Shorten it and try again.",
  sending: "Sending…",
  statusHeading: "Status",
  statusSignedIn: "Signed in as",
  statusLive: "Live updates",
  liveConnected: "connected",
  liveReconnecting: "reconnecting…",
  liveStopped: "stopped",
  retentionLabel: "Keep messages for",
  retentionPresets: ["1 hour", "6 hours", "24 hours", "3 days", "7 days"],
  retentionHoursUnit: "hours",
  clearHistory: "Clear history",
  clearHistoryConfirm: "Tap again to confirm",
  enableNotifications: "Enable notifications",
  notificationsBlocked: "Notifications are blocked. Enable them in the browser settings for this site.",
  addToHomeFirst: "Add to Home Screen first, then open the app again.",
  notificationFailed: "Could not enable notifications.",
  notificationsEnabled: "Notifications are on for this device.",
  statusNotifications: "Notifications",
  notifOn: "on",
  notifOff: "off",
  notifBlocked: "blocked in browser settings",
  notifUnsupported: "not supported here",
};

// Two instances mounted under different paths on one origin must not share
// a saved session, so the keys carry the mount path.
const NS = location.pathname.split("/").filter(Boolean).join(".") || "root";

// The server is the single source for the app title (`notification_title`
// config): boot fetches it from api/me and applies it to the tab title and
// header. STRINGS.appTitle is only the pre-fetch fallback.
let appTitle = null;
let titleEl = null;

function applyTitle(t) {
  if (!t) return;
  appTitle = t;
  document.title = t;
  if (titleEl) titleEl.textContent = t;
}

const KEYS = {
  token: `webapp.${NS}.token`,
  user: `webapp.${NS}.user`,
  deviceId: `webapp.${NS}.deviceId`,
  clearedAt: `webapp.${NS}.cleared_at`,
};

// ── session state ────────────────────────────────────────────────

let token = localStorage.getItem(KEYS.token);
let user = localStorage.getItem(KEYS.user);
let deviceId = localStorage.getItem(KEYS.deviceId);
/** Local-hide watermark (ms): messages with created_at <= this are hidden
 * on this device only. Survives reloads and sign-out; a fresh pairing
 * (new device id) starts clean. Null when nothing was cleared. */
let clearedAt = (() => {
  const stored = Number(localStorage.getItem(KEYS.clearedAt));
  return Number.isFinite(stored) && stored > 0 ? stored : null;
})();
let retentionHoursCache = null; // last window the server confirmed, across menu opens

function saveSession(data) {
  // A pairing that brings a different device id is a fresh pairing: start
  // clean. Sign-out alone keeps the watermark — it is a per-device history
  // preference, not session state.
  if (data.device_id !== deviceId) {
    clearedAt = null;
    localStorage.removeItem(KEYS.clearedAt);
  }
  token = data.token;
  user = data.user;
  deviceId = data.device_id;
  localStorage.setItem(KEYS.token, token);
  localStorage.setItem(KEYS.user, user);
  localStorage.setItem(KEYS.deviceId, deviceId);
}

function clearSession() {
  token = null;
  user = null;
  deviceId = null;
  localStorage.removeItem(KEYS.token);
  localStorage.removeItem(KEYS.user);
  localStorage.removeItem(KEYS.deviceId);
}

// ── API helper ───────────────────────────────────────────────────

async function api(path, options = {}) {
  const gen = sessionGeneration;
  const init = { method: options.method || "GET", headers: {} };
  if (token) init.headers["Authorization"] = "Bearer " + token;
  Object.assign(init.headers, options.headers || {});
  if (options.body !== undefined) {
    init.headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(options.body);
  }
  const res = await fetch(path, init);
  if (res.status === 401) {
    // Token revoked or user removed from the allowlist: back to pairing.
    // A late 401 from an old session must not tear down a new one.
    if (gen === sessionGeneration) {
      clearSession();
      stopStream();
      renderPairing();
    }
    throw new Error("unauthorized");
  }
  return res;
}

// ── DOM helpers ──────────────────────────────────────────────────

const app = document.getElementById("app");

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

// ── pairing state ────────────────────────────────────────────────

function renderPairing() {
  app.replaceChildren();
  const wrap = el("div", "pair-wrap");
  const card = el("div", "pair-card");
  card.append(el("h1", null, STRINGS.pairHeading));
  card.append(el("p", "sub", STRINGS.pairSub));

  // A link like https://host/#pair=CODE prefills the code and never
  // reaches server logs (fragments stay client-side).
  let prefilled = "";
  if (location.hash.startsWith("#pair=")) {
    prefilled = decodeURIComponent(location.hash.slice(6)).trim().toUpperCase();
    history.replaceState(null, "", location.pathname + location.search);
  }

  const codeLabel = el("label", null, STRINGS.codeLabel);
  const codeInput = el("input", "code");
  codeInput.type = "text";
  codeInput.autocapitalize = "characters";
  codeInput.autocomplete = "one-time-code";
  codeInput.value = prefilled;
  codeLabel.append(codeInput);

  const nameLabel = el("label", null, STRINGS.nameLabel);
  const nameInput = el("input");
  nameInput.type = "text";
  nameInput.maxLength = 64;
  nameInput.value = (navigator.userAgent || "").slice(0, 64);
  nameLabel.append(nameInput);

  const button = el("button", "primary", STRINGS.pairButton);
  const error = el("div", "error");

  async function submit() {
    const code = codeInput.value.trim().toUpperCase();
    if (!code) return;
    button.disabled = true;
    error.textContent = "";
    try {
      const res = await fetch("api/pair", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ code: code, device_name: nameInput.value.trim() }),
      });
      if (res.ok) {
        saveSession(await res.json());
        startChat();
        return;
      }
      error.textContent =
        res.status === 429 ? STRINGS.rateLimited : STRINGS.pairingFailed;
    } catch {
      error.textContent = STRINGS.unexpectedError;
    } finally {
      button.disabled = false;
    }
  }

  button.addEventListener("click", submit);
  codeInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") submit();
  });

  card.append(codeLabel, nameLabel, button, error);
  wrap.append(card);
  app.append(wrap);
  codeInput.focus();
}

// ── chat state ───────────────────────────────────────────────────

/** message id -> {id, direction, body, reaction, created_at, ...} */
const messages = new Map();
let latestSeq = 0;
let streamController = null;
let streamBackoffMs = 1000;
let streamStopped = true;
/** Bumped by every start/stop, so a loop left over from before a restart
 * notices and exits instead of running alongside the new one. */
let streamGeneration = 0;
/** Server-authoritative send limit from api/me; 0 until known. */
let maxTextChars = 0;

async function refreshLimit() {
  try {
    const res = await api("api/me");
    if (!res.ok) return;
    const data = await res.json();
    if (typeof data.max_text_chars === "number") maxTextChars = data.max_text_chars;
  } catch {
    // Unknown limit: the server check still applies.
  }
}
/** Bumped on sign-out and on every chat render, so work started by an
 * older session notices it is stale and exits instead of touching the
 * new session's list or token. */
let sessionGeneration = 0;
/** Set when the user sends: their own message should pull the view down
 * even if they were reading history. */
let stickToBottom = false;
/** When the stream last received anything (data or a ping). */
let streamLastActivity = 0;
/** "connected" | "reconnecting" | "stopped", shown in the menu. */
let streamState = "stopped";

/** The server pings every 25 s. A connection silent for longer than this is
 * presumed dead (common after a phone sleeps) and is reopened. */
const STREAM_SILENCE_MS = 60000;

function formatTime(ms) {
  return new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

function applyEvent(event) {
  const m = event.message;
  if (!m || typeof m.id !== "number") return;
  const existing = messages.get(m.id);
  if (existing) {
    // Events for one message may repeat; the latest state wins.
    existing.body = m.body;
    existing.reaction = m.reaction;
    existing.direction = m.direction;
  } else {
    messages.set(m.id, {
      id: m.id,
      direction: m.direction,
      body: m.body,
      reaction: m.reaction,
      created_at: m.created_at,
    });
  }
  if (typeof event.seq === "number" && event.seq > latestSeq) latestSeq = event.seq;
}

function retryButton(m, list) {
  const retry = el("button", "retry-btn", STRINGS.retry);
  retry.addEventListener("click", () => {
    // Retry reuses the same client_msg_id: the server dedupes on it.
    const body = m.body;
    const createdAt = m.created_at;
    messages.delete(m.id);
    void sendChatMessage(body, m.clientMsgId, list, createdAt);
  });
  return retry;
}

/** True when a message belongs in the rendered list: everything created at
 * or before this device's clear watermark stays hidden. Edge rule (by
 * design): a message created before the clear but first delivered after it
 * (the device was offline) is hidden too — the clear hides "everything
 * older than the clear moment", however late it arrives. The server rows
 * are untouched; this is a local hide only. */
function isVisible(m) {
  return (
    clearedAt === null ||
    !(typeof m.created_at === "number" && m.created_at <= clearedAt)
  );
}

/** Server messages in id order (ids grow with time across both directions),
 * then messages not yet accepted by the server, in the order typed. The
 * local-hide watermark is applied here, before ordering, so renderMessages
 * sees exactly the visible set. */
function orderedMessages() {
  const all = Array.from(messages.values()).filter(isVisible);
  const sent = all.filter((m) => typeof m.id === "number").sort((a, b) => a.id - b.id);
  const unsent = all.filter((m) => typeof m.id !== "number");
  return sent.concat(unsent);
}

/** Hide everything created at or before now, on this device only: write
 * the watermark, drop the already-loaded hidden rows from memory, and
 * re-render. Nothing is deleted server-side; the rows stay until the
 * server's retention prunes them. */
function clearLocalHistory(list) {
  clearedAt = Date.now();
  localStorage.setItem(KEYS.clearedAt, String(clearedAt));
  for (const [id, m] of Array.from(messages.entries())) {
    if (!isVisible(m)) messages.delete(id);
  }
  renderMessages(list);
}

// ── message formatting ───────────────────────────────────────────
// A small Markdown subset rendered into DOM nodes, never into HTML
// strings: text lands via textContent and hrefs via the property setter
// behind an allowlist, so a hostile body cannot inject markup.

const LINK_SCHEME = /^(https?:|mailto:)/i;
const INLINE_LINK = /^\[([^\]]*)\]\(([^)\s]+)\)/;
const BULLET = /^[-*]\s+(.*)$/;
const NUMBERED = /^\d+\.\s+(.*)$/;

/** Append `text` to `parent`, turning **bold**, *italic*, `code` and
 * [label](url) into elements. Everything else, stray HTML tags
 * included, stays literal. */
function appendInline(parent, text) {
  let buf = "";
  let i = 0;
  const flush = () => {
    if (buf) parent.append(buf);
    buf = "";
  };
  while (i < text.length) {
    const rest = text.slice(i);
    let end;
    if (rest.startsWith("**")) {
      end = text.indexOf("**", i + 2);
      if (end > i + 2) {
        flush();
        parent.append(el("strong", null, text.slice(i + 2, end)));
        i = end + 2;
        continue;
      }
    } else if (rest.startsWith("`")) {
      end = text.indexOf("`", i + 1);
      if (end > i) {
        flush();
        parent.append(el("code", null, text.slice(i + 1, end)));
        i = end + 1;
        continue;
      }
    } else if (rest.startsWith("*")) {
      end = text.indexOf("*", i + 1);
      if (end > i + 1) {
        flush();
        parent.append(el("em", null, text.slice(i + 1, end)));
        i = end + 1;
        continue;
      }
    } else if (rest.startsWith("[")) {
      const m = INLINE_LINK.exec(rest);
      if (m && LINK_SCHEME.test(m[2])) {
        flush();
        const a = el("a", null, m[1]);
        a.href = m[2];
        parent.append(a);
        i += m[0].length;
        continue;
      }
    }
    buf += text[i];
    i += 1;
  }
  flush();
}

/** Fill `bubble` with one message body: fenced code blocks and lists
 * become elements; other lines keep their newlines (the bubble is
 * pre-wrap) and pass through appendInline. */
function appendFormatted(bubble, body) {
  let para = [];
  let list = null;
  let fence = null;
  const flushPara = () => {
    if (!para.length) return;
    const span = el("span");
    appendInline(span, para.join("\n"));
    bubble.append(span);
    para = [];
  };
  const flushList = () => {
    if (!list) return;
    const wrap = el(list.tag);
    for (const item of list.items) {
      const li = el("li");
      appendInline(li, item);
      wrap.append(li);
    }
    bubble.append(wrap);
    list = null;
  };
  const flushFence = () => {
    if (fence === null) return;
    const pre = el("pre");
    pre.append(el("code", null, fence.join("\n")));
    bubble.append(pre);
    fence = null;
  };
  for (const line of String(body ?? "").split("\n")) {
    const trimmed = line.trim();
    if (fence !== null) {
      if (trimmed.startsWith("```")) flushFence();
      else fence.push(line);
      continue;
    }
    if (trimmed.startsWith("```")) {
      flushPara();
      flushList();
      fence = [];
      continue;
    }
    const bullet = BULLET.exec(line);
    const numbered = NUMBERED.exec(line);
    if (bullet || numbered) {
      flushPara();
      const tag = bullet ? "ul" : "ol";
      if (!list || list.tag !== tag) {
        flushList();
        list = { tag, items: [] };
      }
      list.items.push((bullet || numbered)[1]);
      continue;
    }
    flushList();
    para.push(line);
  }
  flushFence();
  flushList();
  flushPara();
}

function renderMessages(list) {
  // Only follow the bottom when the reader was already there: a live update
  // must not yank someone reading older messages back to the newest one.
  const gap = list.scrollHeight - list.scrollTop - list.clientHeight;
  const atBottom = gap < 40;
  const prevTop = list.scrollTop;
  list.replaceChildren();
  for (const m of orderedMessages()) {
    const row = el("div", "msg " + (m.direction === "in" ? "in" : "out"));
    const bubble = el("div", "bubble");
    appendFormatted(bubble, m.body);
    row.append(bubble);
    if (m.pending) {
      row.append(el("div", "meta pending-mark", STRINGS.sending));
    } else {
      row.append(el("div", "meta", formatTime(m.created_at)));
      if (m.reaction) row.append(el("div", "reaction", m.reaction));
      if (m.failed) row.append(retryButton(m, list));
    }
    list.append(row);
  }
  if (atBottom || stickToBottom) {
    list.scrollTop = list.scrollHeight;
    stickToBottom = false;
  } else {
    // replaceChildren collapsed the scroller; put the reader back where they
    // were instead of snapping to the top.
    list.scrollTop = prevTop;
  }
}

async function syncAll(list, live) {
  // Page from the beginning until the server has nothing more.
  for (;;) {
    if (live && !live()) return;
    const res = await api("api/sync?after=" + latestSeq + "&limit=500");
    // A page that resolves after a sign-out belongs to the old peer: drop
    // it before it can write history or move the shared cursor.
    if (live && !live()) return;
    if (!res.ok) throw new Error("sync failed");
    const data = await res.json();
    // The session can also turn over while the body reads: check again
    // before any event touches the shared map or cursor.
    if (live && !live()) return;
    const events = data.events || [];
    for (const event of events) applyEvent(event);
    // Advance only through what was applied: `latest` is the user's highest
    // seq, and jumping to it would skip everything past the first page.
    if (events.length > 0 && events[events.length - 1].seq > latestSeq) {
      latestSeq = events[events.length - 1].seq;
    }
    if (events.length < 500) break;
  }
  renderMessages(list);
}

function stopStream() {
  streamStopped = true;
  streamGeneration++;
  streamState = "stopped";
  if (streamController) {
    streamController.abort();
    streamController = null;
  }
}

function startStream(list) {
  streamStopped = false;
  streamBackoffMs = 1000;
  const generation = ++streamGeneration;
  const current = () => !streamStopped && generation === streamGeneration;

  async function connect() {
    const gen = sessionGeneration;
    while (current()) {
      streamState = "reconnecting";
      streamController = new AbortController();
      try {
        const res = await fetch("api/stream?after=" + latestSeq, {
          headers: { Authorization: "Bearer " + token },
          signal: streamController.signal,
        });
        if (res.status === 401) {
          // A late 401 from an old session must not tear down a new one.
          if (gen === sessionGeneration) {
            clearSession();
            stopStream();
            renderPairing();
          }
          return;
        }
        if (!res.ok || !res.body) throw new Error("stream failed");
        streamBackoffMs = 1000; // a healthy connection resets the backoff
        streamState = "connected";
        streamLastActivity = Date.now();
        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        const controller = streamController;
        let watchdog = setTimeout(() => controller.abort(), STREAM_SILENCE_MS);
        for (;;) {
          const { done, value } = await reader.read();
          clearTimeout(watchdog);
          if (done || !current()) break;
          streamLastActivity = Date.now();
          watchdog = setTimeout(() => controller.abort(), STREAM_SILENCE_MS);
          buffer += decoder.decode(value, { stream: true });
          let sep;
          while ((sep = buffer.indexOf("\n\n")) !== -1) {
            const block = buffer.slice(0, sep);
            buffer = buffer.slice(sep + 2);
            // SSE comments (": ping") keep the connection alive; ignore them.
            const dataLines = block
              .split("\n")
              .filter((line) => line.startsWith("data:"))
              .map((line) => line.slice(5).trim());
            if (dataLines.length === 0) continue;
            try {
              applyEvent(JSON.parse(dataLines.join("\n")));
              renderMessages(list);
            } catch {
              // Malformed frame: skip it; the next sync fixes any gap.
            }
          }
        }
      } catch (err) {
        // Aborted (reconnect/logout) or network error: retry with backoff.
        if (current()) console.warn("live updates: connection lost", err);
      }
      if (!current()) return;
      streamState = "reconnecting";
      await new Promise((resolve) => setTimeout(resolve, streamBackoffMs));
      streamBackoffMs = Math.min(streamBackoffMs * 2, 30000);
    }
  }

  connect();
}

/**
 * POST one message with its idempotency key. Optimistic "sending" row
 * first; on success swap in the server id, on failure keep the row with a
 * retry button that reuses the same client_msg_id.
 */
async function sendChatMessage(text, clientMsgId, list, createdAt) {
  const pendingId = "pending-" + clientMsgId;
  const gen = sessionGeneration;
  messages.set(pendingId, {
    id: pendingId,
    direction: "in",
    body: text,
    reaction: null,
    created_at: createdAt || Date.now(),
    pending: true,
    failed: false,
    clientMsgId: clientMsgId,
  });
  renderMessages(list);
  try {
    const res = await api("api/messages", {
      method: "POST",
      body: { client_msg_id: clientMsgId, text: text },
    });
    // A session replacement cleared the shared map; the new chat renders
    // from its own sync, so this continuation has nothing left to update.
    if (gen !== sessionGeneration) return;
    if (res.ok) {
      const data = await res.json();
      if (gen !== sessionGeneration) return;
      messages.delete(pendingId);
      // Render now instead of waiting for the server echo; if the stream
      // already delivered it (with a reaction, say), keep that copy.
      if (!messages.has(data.id)) messages.set(data.id, {
        id: data.id,
        direction: "in",
        body: text,
        reaction: null,
        created_at: createdAt || Date.now(),
      });
      renderMessages(list);
    } else {
      markFailed(pendingId, list);
    }
  } catch {
    if (gen === sessionGeneration) markFailed(pendingId, list);
  }
}

function markFailed(pendingId, list) {
  const pending = messages.get(pendingId);
  if (pending) {
    pending.pending = false;
    pending.failed = true;
  }
  renderMessages(list);
}

function b64urlToBytes(s) {
  const pad = s.length % 4 === 0 ? "" : "=".repeat(4 - (s.length % 4));
  const bin = atob(s.replace(/-/g, "+").replace(/_/g, "/") + pad);
  return Uint8Array.from(bin, (c) => c.charCodeAt(0));
}

/** True when on iOS outside standalone mode, where Web Push cannot run. */
function iosNeedsHomeScreen() {
  const iOS = /iphone|ipad|ipod/i.test(navigator.userAgent);
  const standalone =
    navigator.standalone === true ||
    window.matchMedia("(display-mode: standalone)").matches;
  return iOS && !standalone;
}

/**
 * Subscribe with the app's VAPID key and store the subscription server-side.
 * The store upserts per device, so re-running this is safe. Shared by the
 * user-initiated flow and the silent boot re-sync so both use identical
 * options.
 */
async function pushSubscribeAndStore() {
  const registration = await navigator.serviceWorker.ready;
  const me = await (await api("api/me")).json();
  const subscription = await registration.pushManager.subscribe({
    userVisibleOnly: true,
    applicationServerKey: b64urlToBytes(me.vapid_public_key),
  });
  const res = await api("api/push/subscription", {
    method: "POST",
    body: subscription.toJSON(),
  });
  if (!res.ok) throw new Error("subscription refused: HTTP " + res.status);
}

/**
 * iOS requires the app to be installed (standalone) for Web Push; elsewhere
 * ask for permission, subscribe, and store the subscription server-side.
 * Errors land in `errorTarget` (a detached node is fine: the caller keeps
 * its menu open while this runs).
 */
async function enableNotifications(errorTarget) {
  const fail = (text) => {
    if (errorTarget) errorTarget.textContent = text;
  };
  if (errorTarget) errorTarget.textContent = "";
  if (
    !("serviceWorker" in navigator) ||
    !("PushManager" in window) ||
    !("Notification" in window)
  ) {
    fail(STRINGS.notificationFailed);
    return;
  }
  if (iosNeedsHomeScreen()) {
    fail(STRINGS.addToHomeFirst);
    return;
  }
  const permission = await Notification.requestPermission();
  if (permission !== "granted") {
    fail(STRINGS.notificationsBlocked);
    return;
  }
  try {
    await pushSubscribeAndStore();
    return true;
  } catch (err) {
    console.warn("notifications:", err);
    fail(STRINGS.notificationFailed);
  }
  return false;
}

/** What the menu's status block shows for notifications. */
async function notificationStatus() {
  if (!("serviceWorker" in navigator) || !("PushManager" in window) ||
      typeof Notification === "undefined") {
    return STRINGS.notifUnsupported;
  }
  if (Notification.permission === "denied") return STRINGS.notifBlocked;
  try {
    const registration = await navigator.serviceWorker.ready;
    const sub = await registration.pushManager.getSubscription();
    return Notification.permission === "granted" && sub ? STRINGS.notifOn : STRINGS.notifOff;
  } catch {
    return STRINGS.notifOff;
  }
}

// Whether the last silent boot re-sync confirmed the server-side row. While
// false the menu keeps the enable button reachable even when a local
// subscription exists: that one may be dead (the push service can expire an
// endpoint and the server then drops the row, silently).
let pushHealOk = false;

// The open chat menu's notification UI ({ line, enable }), null when closed.
let notifMenu = null;

/**
 * Boot-time self-heal. The server deletes a stored subscription when the
 * push service answers 404/410 Gone, but the browser may still hand out the
 * dead object via getSubscription(). Re-running subscribe() with the same
 * options returns the live subscription or mints a new one (no prompt:
 * permission is already granted), and the idempotent POST refreshes the
 * server row. Silent on failure — the menu shows the enable button instead.
 */
async function healPushSubscription() {
  // Pairing screen has no session; an unauthenticated api/me would 401 and
  // rebuild the pairing form, wiping a half-typed code.
  if (!token) return false;
  pushHealOk = false;
  if (
    !("serviceWorker" in navigator) ||
    !("PushManager" in window) ||
    typeof Notification === "undefined"
  ) {
    return false;
  }
  if (Notification.permission !== "granted") return false;
  if (iosNeedsHomeScreen()) return false; // home-screen install needed first
  try {
    await pushSubscribeAndStore();
    pushHealOk = true;
    return true;
  } catch (err) {
    console.warn("push re-sync:", err);
    return false;
  }
}

/**
 * Refresh the open menu's status line and enable-button visibility. The
 * button appears whenever permission is missing, no local subscription
 * exists, or the silent re-sync has not confirmed the server row.
 */
async function syncNotifMenu() {
  if (!notifMenu) return;
  const { line, enable } = notifMenu;
  void notificationStatus().then((text) => {
    if (notifMenu) line.textContent = STRINGS.statusNotifications + ": " + text;
  });
  let subscribed = false;
  try {
    const registration = await navigator.serviceWorker.ready;
    subscribed = !!(await registration.pushManager.getSubscription());
  } catch {
    // No service worker ready yet: offer the button anyway.
  }
  const granted =
    typeof Notification !== "undefined" && Notification.permission === "granted";
  // Menu may have closed (or been reopened) while awaiting: only write if
  // this menu's button is still the live one. (.menu button sets
  // display:block, which would beat the hidden attribute.)
  if (notifMenu && notifMenu.enable === enable) {
    enable.style.display = granted && subscribed && pushHealOk ? "none" : "";
  }
}

function renderChat() {
  const session = ++sessionGeneration;
  const live = () => session === sessionGeneration;

  app.replaceChildren();
  const chat = el("div", "chat");

  // Header with a small menu (sign out this device).
  const header = el("div", "chat-header");
  titleEl = el("div", "title", appTitle || STRINGS.appTitle);
  header.append(titleEl);
  const menuBtn = el("button", "menu-btn", "⋯");
  header.append(menuBtn);
  chat.append(header);

  let menu = null;
  menuBtn.addEventListener("click", () => {
    if (menu) {
      menu.remove();
      menu = null;
      notifMenu = null;
      return;
    }
    menu = el("div", "menu");
    // Retention preset: how long the server keeps a message once some
    // device has received it. The control hides itself when the server
    // binary predates the endpoint (GET answers 404), so the rest of the
    // app keeps working against an older deployment.
    const retentionRow = el("div", "menu-retention");
    const retentionLabel = el("div", "retention-label", STRINGS.retentionLabel);
    const retentionSelect = el("select");
    [1, 6, 24, 72, 168].forEach((hours, index) => {
      const option = el("option", null, STRINGS.retentionPresets[index]);
      option.value = String(hours);
      retentionSelect.append(option);
    });
    retentionSelect.value = String(retentionHoursCache ?? 24); // cached window if known, documented default otherwise
    const retentionError = el("div", "retention-error");
    retentionError.hidden = true;
    retentionRow.append(retentionLabel, retentionSelect, retentionError);
    menu.append(retentionRow);
    // Last window the server confirmed; the select reverts to it when a
    // PUT fails.
    let serverHours = retentionHoursCache ?? 24;
    let retentionTouched = false; // a PUT has been issued for this menu instance
    void (async () => {
      let res;
      try {
        res = await api("api/retention");
      } catch {
        return; // offline, or the session ended while fetching
      }
      if (!menu || !menu.contains(retentionRow)) return; // closed meanwhile
      if (res.status === 404) {
        // Older server binary without the endpoint: hide the control.
        retentionRow.remove();
        return;
      }
      if (!res.ok) return;
      const data = await res.json().catch(() => null);
      const hours = data ? Number(data.hours) : NaN;
      if (!Number.isFinite(hours) || hours <= 0) return;
      if (retentionTouched) return; // a newer PUT supersedes this GET
      serverHours = hours;
      retentionHoursCache = hours;
      let matched = false;
      for (const option of retentionSelect.options) {
        if (Number(option.value) === hours) {
          option.selected = true;
          matched = true;
          break;
        }
      }
      if (!matched) {
        // A window outside the presets (set through the API): show it too.
        const option = el("option", null, hours + " " + STRINGS.retentionHoursUnit);
        option.value = String(hours);
        option.selected = true;
        retentionSelect.append(option);
      }
    })();
    retentionSelect.addEventListener("change", async () => {
      retentionTouched = true;
      const hours = Number(retentionSelect.value);
      retentionSelect.disabled = true;
      retentionError.hidden = true;
      try {
        const res = await api("api/retention", { method: "PUT", body: { hours } });
        if (!res.ok) throw new Error("retention update failed: HTTP " + res.status);
        serverHours = hours;
        retentionHoursCache = hours;
        menu.remove();
        menu = null;
      } catch {
        if (menu && menu.contains(retentionRow)) {
          retentionError.textContent = STRINGS.unexpectedError;
          retentionError.hidden = false;
        }
        retentionSelect.value = String(serverHours);
      } finally {
        retentionSelect.disabled = false;
      }
    });

    // Two-tap confirmation for a destructive local action: the first tap
    // arms the button, the second clears. Reopening the menu rearms fresh.
    const clearBtn = el("button", null, STRINGS.clearHistory);
    let clearArmed = false;
    clearBtn.addEventListener("click", () => {
      if (!clearArmed) {
        clearArmed = true;
        clearBtn.textContent = STRINGS.clearHistoryConfirm;
        return;
      }
      menu.remove();
      menu = null;
      clearLocalHistory(list);
    });
    menu.append(clearBtn);
    const notifError = el("div", "error");
    // Status block: who this device is, and whether notifications and live
    // updates work — the first thing to check when something seems off.
    const status = el("div", "status");
    const liveText = {
      connected: STRINGS.liveConnected,
      reconnecting: STRINGS.liveReconnecting,
      stopped: STRINGS.liveStopped,
    };
    const notifLine = el("div", null, STRINGS.statusNotifications + ": …");
    status.append(
      el("div", "status-heading", STRINGS.statusHeading),
      el("div", null, STRINGS.statusSignedIn + " " + (user || "?")),
      notifLine,
      el("div", null, STRINGS.statusLive + ": " + (liveText[streamState] || streamState))
    );
    menu.append(status);
    // The enable button always exists but is shown only when a re-subscribe
    // might help (syncNotifMenu): a local subscription alone is not proof
    // the server still holds it.
    const enable = el("button", null, STRINGS.enableNotifications);
    enable.style.display = "none";
    enable.addEventListener("click", async () => {
      enable.disabled = true;
      const ok = await enableNotifications(notifError);
      enable.disabled = false;
      if (ok) {
        pushHealOk = true; // just subscribed and stored
        enable.style.display = "none";
        notifError.className = "ok";
        notifError.textContent = STRINGS.notificationsEnabled;
        notifLine.textContent = STRINGS.statusNotifications + ": " + STRINGS.notifOn;
      }
    });
    menu.append(notifError);
    menu.insertBefore(enable, notifError);
    notifMenu = { line: notifLine, enable };
    void syncNotifMenu();
    const signOut = el("button", null, STRINGS.signOut);

    signOut.addEventListener("click", async () => {
      menu.remove();
      menu = null;
      sessionGeneration++;
      notifMenu = null;
      stopStream();
      try {
        await api("api/logout", { method: "POST" });
      } catch {
        // Even if the revoke call fails, local sign-out must succeed.
      }
      clearSession();
      messages.clear();
      latestSeq = 0;
      renderPairing();
    });
    menu.append(signOut);
    chat.append(menu);
  });

  const list = el("div", "messages");
  chat.append(list);

  // Composer: textarea, send button (touch); Enter sends on desktop.
  const composer = el("div", "composer");
  const input = el("textarea");
  input.placeholder = STRINGS.messagePlaceholder;
  input.rows = 1;
  const sendBtn = el("button", "send primary", STRINGS.sendButton);

  // randomUUID is secure-context only; plain-HTTP access (LAN or WireGuard,
  // which the docs support) needs a getRandomValues fallback.
  function newClientMsgId() {
    if (crypto.randomUUID) return crypto.randomUUID();
    const bytes = crypto.getRandomValues(new Uint8Array(16));
    return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  }

  function submit() {
    const text = input.value.trim();
    if (!text) return;
    stickToBottom = true;
    if (maxTextChars > 0 && [...text].length > maxTextChars) {
      // The server rejects longer sends (limit served via api/me); keep the
      // draft so the user can edit it instead of bouncing a doomed retry.
      input.setCustomValidity(STRINGS.tooLong);
      input.reportValidity();
      window.setTimeout(() => input.setCustomValidity(""), 4000);
      return;
    }
    const clientMsgId = newClientMsgId();
    input.value = "";
    input.style.height = "";
    void sendChatMessage(text, clientMsgId, list);
  }

  sendBtn.addEventListener("click", submit);
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      submit();
    }
  });
  input.addEventListener("input", () => {
    input.style.height = "auto";
    input.style.height = Math.min(input.scrollHeight, 120) + "px";
  });

  composer.append(input, sendBtn);
  chat.append(composer);

  app.append(chat);

  refreshLimit();
  void (async () => {
    try {
      await syncAll(list, live);
    } catch {
      // Offline at start: the stream reconnect will fill the gap.
    }
    if (!live()) return;
    startStream(list);
  })();

  chatList = list;
}

/** The current chat's message list, for the visibility handler below. */
let chatList = null;

// Coming back to the app (unlocking the phone, switching back): the stream
// may have died silently while hidden, so reopen it now rather than waiting
// for the watchdog. It resumes from the last seq, so nothing is missed.
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState !== "visible" || !token || !chatList) return;
  // A live stream pings every 25 s; quiet for longer means it likely died
  // while hidden (phones sleep). A healthy one is left alone.
  if (streamState === "connected" && Date.now() - streamLastActivity < 30000) return;
  stopStream();
  startStream(chatList);
});

function startChat() {
  messages.clear();
  latestSeq = 0;
  renderChat();
  // Warm the retention cache so the menu never opens on a stale default.
  void api("api/retention")
    .then((res) => (res.ok ? res.json() : null))
    .then((data) => {
      const hours = data ? Number(data.hours) : NaN;
      if (Number.isFinite(hours) && hours > 0) retentionHoursCache = hours;
    })
  // The configured brand title arrives post-login: startChat is the shared
  // entry point for boot-with-token and for in-page pairing completion.
  void api("api/me")
    .then((r) => (r.ok ? r.json() : null))
    .then((d) => d && applyTitle(d.title))
    .catch(() => {});
  // Self-heal a stale push subscription; refresh the menu if it is open.
  void healPushSubscription().then(() => syncNotifMenu());
}

// ── boot ─────────────────────────────────────────────────────────

if ("serviceWorker" in navigator) {
  navigator.serviceWorker.register("sw.js").catch(() => {});
  // Endpoint rotation or expiry can change the subscription outside any
  // user action: keep the menu honest and re-sync the server row.
  navigator.serviceWorker.ready
    .then((reg) => {
      reg.pushManager.addEventListener("pushchange", () => {
        void syncNotifMenu();
        void healPushSubscription().then(() => syncNotifMenu());
      });
    })
    .catch(() => {});
}

if (token) startChat();
else renderPairing();
})();

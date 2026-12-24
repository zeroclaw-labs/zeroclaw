import assert from "node:assert/strict";
import test, { afterEach, beforeEach } from "node:test";
import React, { createElement } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import type { OidcSession } from "../lib/auth.ts";
import type { AuthState } from "./useAuth.ts";

// The auth provider's state machine against a mocked gateway: sign-in off,
// pairing, a signed-in session through expiry and re-auth, sign-out across
// tabs.

class MemoryStorage implements Storage {
  private readonly values = new Map<string, string>();

  get length(): number { return this.values.size; }
  clear(): void { this.values.clear(); }
  getItem(key: string): string | null { return this.values.get(key) ?? null; }
  key(index: number): string | null { return [...this.values.keys()][index] ?? null; }
  removeItem(key: string): void { this.values.delete(key); }
  setItem(key: string, value: string): void { this.values.set(key, value); }
}

const storage = new MemoryStorage();
const tabStorage = new MemoryStorage();
let reloads = 0;
let assigned: string[] = [];
let opened: string[] = [];
let popupBlocked = false;
const fakeWindow = Object.assign(new EventTarget(), {
  location: {
    protocol: "https:",
    host: "zc.example",
    hostname: "zc.example",
    port: "",
    pathname: "/agent/main",
    search: "",
    hash: "",
    reload: () => {
      reloads += 1;
    },
    assign: (url: string) => {
      assigned.push(url);
    },
  },
  open: (url: string) => {
    opened.push(url);
    return popupBlocked ? null : {};
  },
});
const replacedUrls: string[] = [];
Object.assign(fakeWindow, {
  history: {
    state: { route: "test" },
    replaceState(state: unknown, _title: string, url: string) {
      assert.deepEqual(state, { route: "test" });
      replacedUrls.push(url);
      fakeWindow.location.hash = new URL(url, "https://zc.example").hash;
    },
  },
});
const fakeDocument = Object.assign(new EventTarget(), { visibilityState: "visible" });

class FakeWebSocket {
  static readonly OPEN = 1;
  static instances: FakeWebSocket[] = [];
  readyState = 0;
  onopen: (() => void) | null = null;
  onclose: ((ev: { code: number }) => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;
  constructor(readonly url: string) {
    FakeWebSocket.instances.push(this);
  }
  send(): void {}
  close(): void {
    this.serverClose(1000);
  }
  serverClose(code: number): void {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code });
  }
}

Object.assign(globalThis, {
  window: fakeWindow,
  document: fakeDocument,
  localStorage: storage,
  sessionStorage: tabStorage,
  WebSocket: FakeWebSocket,
});
(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT =
  true;

interface Recorded {
  url: string;
  method: string;
  headers: Headers;
}
let requests: Recorded[] = [];
let health = { require_pairing: true, paired: true };
let providers: string[] = [];
let viaRelay = false;
// How `/api/auth/methods` fails, when a test makes it fail.
let methodsFailure: null | "network" | number = null;
let sessionResponse: () => Response | Promise<Response> = () => new Response("", { status: 401 });
// Paths whose next request meets a gateway generation that is stopping for a reload.
let restartingOnce = new Set<string>();
// Routes a test answers instead of the default response.
let routes = new Map<string, () => Response | Promise<Response>>();

const json = (status: number, body: unknown) =>
  new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });

globalThis.fetch = async (input, init) => {
  const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
  const method = (init?.method ?? "GET").toUpperCase();
  requests.push({ url, method, headers: new Headers(init?.headers) });
  for (const path of restartingOnce) {
    if (url.endsWith(path)) {
      restartingOnce.delete(path);
      return new Response('{"error":"restarting","reason":"gateway_restarting"}', {
        status: 503,
        headers: { "Retry-After": "0" },
      });
    }
  }
  for (const [path, respond] of routes) {
    if (url.endsWith(path)) return respond();
  }
  if (url.endsWith("/health")) return json(200, health);
  if (url.endsWith("/api/auth/methods")) {
    if (methodsFailure === "network") throw new TypeError("Failed to fetch");
    if (methodsFailure !== null) return json(methodsFailure, { error: "unavailable" });
    return json(200, {
      pairing_required: true,
      oidc: providers.map((alias) => ({ alias, provider: `oidc.${alias}` })),
      ...(viaRelay ? { via_relay: true } : {}),
    });
  }
  if (url.endsWith("/api/auth/session")) return sessionResponse();
  if (url.endsWith("/auth/sign-out")) return new Response(null, { status: 204 });
  return json(404, {});
};

// The jiti CLI compiles JSX with the classic runtime, which needs React in scope.
Object.assign(globalThis, { React });

const auth = await import("../lib/auth.ts");
const { AuthProvider, useAuth } = await import("./useAuth.ts");
const { SignInScreen } = await import("../components/auth/SignInScreen.tsx");
const { WebSocketClient } = await import("../lib/ws.ts");
const api = await import("../lib/api.ts");

function session(overrides: Partial<OidcSession> = {}): OidcSession {
  return {
    kind: "oidc",
    provider: "oidc.corp",
    principal_id: "principal-a",
    display_name: "Ada",
    admin: true,
    expires_at: Math.floor(Date.now() / 1000) + 3600,
    csrf_token: "csrf-1",
    features: { chat: true, operator_pages: true },
    ...overrides,
  };
}

const settle = () => new Promise<void>((resolve) => setTimeout(resolve, 30));

let latest: AuthState | null = null;
function Probe() {
  latest = useAuth();
  return null;
}
const state = (): AuthState => {
  assert.ok(latest, "provider not mounted");
  return latest;
};

let renderer: ReactTestRenderer | null = null;
async function mount(): Promise<void> {
  await act(async () => {
    renderer = create(createElement(AuthProvider, null, createElement(Probe)));
  });
  await act(settle);
}

/** The provider with what App shows a browser that isn't signed in. */
function Screen() {
  const s = useAuth();
  latest = s;
  if (s.loading || s.isAuthenticated || !s.requiresPairing) return null;
  return createElement(SignInScreen, {
    onPair: s.pair,
    providers: s.providers,
    onSignIn: s.signIn,
    notice: s.signOutNotice,
    viaRelay: s.viaRelay,
    methods: s.signInMethods,
    onRetryMethods: s.retrySignInMethods,
  });
}

async function mountScreen(): Promise<void> {
  await act(async () => {
    renderer = create(createElement(AuthProvider, null, createElement(Screen)));
  });
  await act(settle);
}

const rendered = (attr: string) =>
  renderer?.root.findAll((node) => typeof node.type === "string" && node.props[attr] !== undefined)
    .length ?? 0;
const inputs = () => renderer?.root.findAll((node) => node.type === "input").length ?? 0;
/** Requests that read or redeem a pairing code. */
const pairingRequests = () =>
  requests.filter((r) => /\/(api\/)?pair(\/|\?|$)/.test(new URL(r.url, "https://zc.example").pathname))
    .length;

async function retryMethods(): Promise<void> {
  const button = renderer?.root.find(
    (node) => typeof node.type === "string" && node.props["data-methods-retry"] !== undefined,
  );
  assert.ok(button, "a retry button");
  await act(async () => {
    button.props.onClick();
  });
  await act(settle);
}

async function unmount(): Promise<void> {
  await act(async () => {
    renderer?.unmount();
  });
  renderer = null;
}

async function fire(name: keyof typeof auth.AUTH_EVENTS): Promise<void> {
  await act(async () => {
    fakeWindow.dispatchEvent(new Event(auth.AUTH_EVENTS[name]));
  });
  await act(settle);
}

/** Post on the auth channel as another tab (or the re-auth window) would. */
async function broadcast(message: { type: string }): Promise<void> {
  const other = new BroadcastChannel("zeroclaw-auth");
  other.postMessage(message);
  other.close();
  await act(settle);
}

beforeEach(() => {
  FakeWebSocket.instances = [];
  storage.clear();
  tabStorage.clear();
  replacedUrls.length = 0;
  fakeWindow.location.hash = "";
  fakeWindow.location.search = "";
  auth.setOidcSession(null);
  requests = [];
  reloads = 0;
  assigned = [];
  opened = [];
  popupBlocked = false;
  health = { require_pairing: true, paired: true };
  providers = [];
  viaRelay = false;
  methodsFailure = null;
  sessionResponse = () => new Response("", { status: 401 });
  restartingOnce = new Set();
  routes = new Map();
  latest = null;
});

afterEach(async () => {
  await act(async () => {
    renderer?.unmount();
  });
  renderer = null;
});

// ---------------------------------------------------------------------------
// Unchanged paths
// ---------------------------------------------------------------------------

test("a failed sign-in methods request shows no pairing form, and a retry shows the right screen", async () => {
  // Whether pairing is allowed is in that answer: a relay-served page must
  // not offer it, and without the answer the page can't tell.
  for (const failure of ["network", 429, 500, 503] as const) {
    methodsFailure = failure;
    requests = [];
    await mountScreen();
    assert.equal(state().isAuthenticated, false, `${failure}`);
    assert.equal(inputs(), 0, `${failure}: no pairing input`);
    assert.equal(pairingRequests(), 0, `${failure}: no pairing request`);
    assert.equal(rendered("data-methods-retry"), 1, `${failure}: a retry`);
    // The retry is answered: through a relay, with a provider.
    methodsFailure = null;
    viaRelay = true;
    providers = ["corp"];
    await retryMethods();
    assert.equal(inputs(), 0, `${failure}: still no pairing input`);
    assert.equal(rendered("data-signin-provider"), 1, `${failure}: the provider`);
    assert.equal(rendered("data-relay-notice"), 1, `${failure}: the relay notice`);
    assert.equal(pairingRequests(), 0, `${failure}: still no pairing request`);
    await unmount();
    viaRelay = false;
    providers = [];
  }
  // A retry answered directly, with sign-in off: the pairing form, which
  // then asks for its code as it always has.
  methodsFailure = 503;
  requests = [];
  await mountScreen();
  assert.equal(inputs(), 0);
  assert.equal(pairingRequests(), 0);
  methodsFailure = null;
  await retryMethods();
  assert.equal(inputs(), 1, "the pairing form once the gateway says pairing is how to sign in");
  assert.ok(pairingRequests() > 0, "the pairing form's own request, as a positive control");
  await unmount();
  // Answered first time: the pairing form, exactly as before.
  await mountScreen();
  assert.equal(inputs(), 1);
  assert.equal(rendered("data-methods-retry"), 0);
});

test("a paired browser whose token is refused while the methods request fails shows no pairing form", async () => {
  storage.setItem("zeroclaw_token", "tok");
  await mountScreen();
  assert.equal(state().isAuthenticated, true);
  methodsFailure = 429;
  requests = [];
  await fire("unauthorized");
  assert.equal(state().isAuthenticated, false);
  assert.equal(inputs(), 0);
  assert.equal(pairingRequests(), 0);
  assert.equal(rendered("data-methods-retry"), 1);
  methodsFailure = null;
  viaRelay = true;
  providers = ["corp"];
  await retryMethods();
  assert.equal(inputs(), 0);
  assert.equal(rendered("data-signin-provider"), 1);
});

test("sign-in off: the pairing screen, no provider, no session lookup", async () => {
  await mount();
  const s = state();
  assert.equal(s.loading, false);
  assert.equal(s.isAuthenticated, false);
  assert.equal(s.requiresPairing, true);
  assert.equal(s.mode, "pairing");
  assert.deepEqual(s.providers, []);
  assert.equal(s.signOutNotice, null);
  assert.ok(!requests.some((r) => r.url.endsWith("/api/auth/session")));
});

test("a paired browser starts authenticated, asking the gateway only whether a relay carries it", async () => {
  storage.setItem("zeroclaw_token", "tok");
  await mount();
  assert.equal(state().isAuthenticated, true);
  assert.equal(state().mode, "pairing");
  assert.equal(state().viaRelay, false);
  assert.deepEqual(
    requests.map((r) => r.url.replace(/^https?:\/\/[^/]+/, "")),
    ["/api/auth/methods"],
  );
  const [methods] = requests;
  assert.ok(methods);
  assert.equal(methods.headers.get("Authorization"), null);
});

test("a paired browser that reloads through a relay keeps the relay notice", async () => {
  storage.setItem("zeroclaw_token", "tok");
  viaRelay = true;
  await mount();
  assert.equal(state().isAuthenticated, true);
  assert.equal(state().viaRelay, true);
});

test("a paired browser whose token is refused offers the sign-in providers", async () => {
  storage.setItem("zeroclaw_token", "tok");
  providers = ["corp"];
  await mount();
  await fire("unauthorized");
  assert.equal(state().isAuthenticated, false);
  assert.deepEqual(state().providers, [{ alias: "corp", provider: "oidc.corp" }]);
});

test("a paired browser that logs out offers the sign-in providers", async () => {
  storage.setItem("zeroclaw_token", "tok");
  providers = ["corp"];
  await mount();
  await act(async () => {
    state().logout();
  });
  await act(settle);
  assert.equal(state().isAuthenticated, false);
  assert.deepEqual(state().providers, [{ alias: "corp", provider: "oidc.corp" }]);
});

test("a gateway without pairing is open", async () => {
  health = { require_pairing: false, paired: false };
  await mount();
  assert.equal(state().isAuthenticated, true);
  assert.equal(state().requiresPairing, false);
});

// ---------------------------------------------------------------------------
// Signed in
// ---------------------------------------------------------------------------

async function mountSignedIn(s: OidcSession = session()): Promise<void> {
  providers = ["corp"];
  sessionResponse = () => json(200, s);
  await mount();
  assert.equal(state().mode, "oidc");
  assert.equal(state().isAuthenticated, true);
}

test("providers and a live cookie session: signed in", async () => {
  await mountSignedIn();
  assert.equal(state().session?.principal_id, "principal-a");
  assert.deepEqual(state().providers, [{ alias: "corp", provider: "oidc.corp" }]);
  assert.equal(auth.getAuthMode(), "oidc");
});

test("expiry keeps the page, and re-auth as the same account resumes it", async () => {
  await mountSignedIn();
  const usable: boolean[] = [];
  const unsubscribe = auth.subscribeUsableOidcSession(() => usable.push(auth.getUsableOidcSession() !== null));
  let resumed = 0;
  const onResumed = () => {
    resumed += 1;
  };
  fakeWindow.addEventListener(auth.AUTH_EVENTS.resumed, onResumed);

  await fire("reauth");
  assert.equal(state().reauthRequired, true);
  assert.equal(state().isAuthenticated, true);
  assert.equal(auth.getUsableOidcSession(), null);
  assert.equal(auth.getOidcSession()?.principal_id, "principal-a");

  // Requests made after expiry are refused as unknown sessions; that is still
  // the expiry, not a sign-out.
  await fire("unauthorized");
  assert.equal(state().reauthRequired, true);
  assert.equal(state().isAuthenticated, true);

  sessionResponse = () => json(200, session({ csrf_token: "csrf-2" }));
  await broadcast({ type: "signed-in" });
  fakeWindow.removeEventListener(auth.AUTH_EVENTS.resumed, onResumed);

  assert.equal(state().reauthRequired, false);
  assert.equal(state().isAuthenticated, true);
  assert.equal(state().session?.csrf_token, "csrf-2");
  assert.equal(auth.getOidcSession()?.csrf_token, "csrf-2");
  assert.equal(auth.getUsableOidcSession()?.csrf_token, "csrf-2");
  assert.deepEqual(usable, [false, true]);
  unsubscribe();
  assert.equal(resumed, 1);
  assert.equal(reloads, 0);
});

test("re-auth as a different account reloads the page", async () => {
  await mountSignedIn();
  await fire("reauth");
  sessionResponse = () => json(200, session({ principal_id: "principal-b", csrf_token: "csrf-b" }));
  await broadcast({ type: "signed-in" });
  assert.equal(reloads, 1);
  assert.equal(state().session?.principal_id, "principal-a");
});

test("a refused session while not expired signs out with a notice", async () => {
  await mountSignedIn();
  await fire("unauthorized");
  assert.equal(state().isAuthenticated, false);
  assert.equal(state().mode, "pairing");
  assert.deepEqual(state().signOutNotice, { kind: "session-ended" });
  assert.equal(auth.getOidcSession(), null);
  assert.deepEqual(state().providers, [{ alias: "corp", provider: "oidc.corp" }]);
});

test("sign-out ends the session, tells other tabs, and names the provider", async () => {
  await mountSignedIn();
  const heard: unknown[] = [];
  const otherTab = new BroadcastChannel("zeroclaw-auth");
  otherTab.onmessage = (event: MessageEvent) => heard.push(event.data);

  await act(async () => {
    await state().signOut();
  });
  await act(settle);
  otherTab.close();

  const signOut = requests.find((r) => r.url.endsWith("/auth/sign-out"));
  assert.equal(signOut?.method, "POST");
  assert.equal(signOut?.headers.get(auth.CSRF_HEADER), "csrf-1");
  assert.equal(signOut?.headers.has("Authorization"), false);
  assert.equal(state().isAuthenticated, false);
  assert.deepEqual(state().signOutNotice, { kind: "signed-out", provider: "corp" });
  assert.deepEqual(heard, [{ type: "signed-out" }]);
});

test("a session check from before sign-out cannot dismiss the sign-out notice", async () => {
  providers = ["corp"];
  sessionResponse = () => json(200, session());
  await mountScreen();
  assert.equal(state().isAuthenticated, true);
  let deliver!: (response: Response) => void;
  const pending = new Promise<Response>((resolve) => {
    deliver = resolve;
  });
  let probes = 0;
  sessionResponse = () => {
    probes += 1;
    return pending;
  };
  await fire("accessLost");
  assert.equal(probes, 1);
  await act(async () => {
    await state().signOut();
  });

  await act(async () => {
    deliver(json(200, session()));
  });
  assert.equal(auth.getOidcSession(), null);
  assert.equal(state().isAuthenticated, false);
  const notices = renderer!.root.findAllByProps({ role: "status" });
  assert.ok(notices.some((node) =>
    node.children.includes("You're signed out of ZeroClaw. You may still be signed in at corp."),
  ));

  sessionResponse = () => json(200, session({ csrf_token: "csrf-fresh" }));
  await broadcast({ type: "signed-in" });
  assert.equal(state().session?.csrf_token, "csrf-fresh");
});

test("a sign-out broadcast invalidates the pending session check during startup", async () => {
  providers = ["corp"];
  let deliver!: (response: Response) => void;
  const pending = new Promise<Response>((resolve) => {
    deliver = resolve;
  });
  let probes = 0;
  sessionResponse = () => {
    probes += 1;
    return pending;
  };
  await mount();
  assert.equal(probes, 1);
  await broadcast({ type: "signed-out" });
  await act(async () => {
    deliver(json(200, session()));
  });
  assert.equal(state().loading, false);
  assert.equal(state().isAuthenticated, false);
  assert.equal(auth.getOidcSession(), null);
});

test("startup picks up a new sign-in before its session check begins", async () => {
  providers = ["corp"];
  let finishHealth!: (response: Response) => void;
  const pendingHealth = new Promise<Response>((resolve) => { finishHealth = resolve; });
  routes.set("/health", () => pendingHealth);
  await mountScreen();
  assert.equal(state().loading, true);
  await broadcast({ type: "signed-out" });
  sessionResponse = () => json(200, session({ display_name: "New session" }));
  await broadcast({ type: "signed-in" });
  assert.equal(requests.some((r) => r.url.endsWith("/api/auth/session")), false);

  await act(async () => {
    finishHealth(json(200, health));
  });
  assert.equal(state().loading, false);
  assert.equal(state().session?.display_name, "New session");
  assert.equal(rendered("data-signin-provider"), 0);
});

test("sign-out in another tab signs this tab out too", async () => {
  await mountSignedIn();
  await broadcast({ type: "signed-out" });
  assert.equal(state().isAuthenticated, false);
  assert.deepEqual(state().signOutNotice, { kind: "signed-out", provider: "corp" });
});

test("a signed-out tab picks up a sign-in from another tab", async () => {
  providers = ["corp"];
  await mount();
  assert.equal(state().isAuthenticated, false);
  sessionResponse = () => json(200, session());
  await broadcast({ type: "signed-in" });
  assert.equal(state().isAuthenticated, true);
  assert.equal(state().mode, "oidc");
  assert.equal(reloads, 0);
});

test("a tab signed out of one account reloads when another account signs in elsewhere", async () => {
  await mountSignedIn();
  await broadcast({ type: "signed-out" });
  assert.equal(state().isAuthenticated, false);
  sessionResponse = () => json(200, session({ principal_id: "principal-b", csrf_token: "csrf-b" }));
  await broadcast({ type: "signed-in" });
  assert.equal(reloads, 1);
  assert.equal(state().isAuthenticated, false);
});

test("a tab signed out of an account picks up that account's new sign-in without a reload", async () => {
  await mountSignedIn();
  await broadcast({ type: "signed-out" });
  sessionResponse = () => json(200, session({ csrf_token: "csrf-2" }));
  await broadcast({ type: "signed-in" });
  assert.equal(reloads, 0);
  assert.equal(state().isAuthenticated, true);
  assert.equal(state().session?.csrf_token, "csrf-2");
});

test("lost access re-checks the session", async () => {
  await mountSignedIn();
  sessionResponse = () => json(401, { error: "gone", reason: "session_invalid" });
  await fire("accessLost");
  assert.equal(state().isAuthenticated, false);
  assert.deepEqual(state().signOutNotice, { kind: "session-ended" });
});

/**
 * Signing in again ends the session the browser held. A request sent under it
 * comes back 401 `session_invalid` once the browser holds `renewed`: after this
 * tab adopted it (`announced`, as the re-auth window reports), or without this
 * tab hearing of it (a full-page sign-in in another tab). A second
 * send of the request succeeds.
 */
async function staleRequestAfterRenewal(
  path: string,
  method: string,
  renewed: OidcSession,
  announced: boolean,
): Promise<unknown> {
  let release: () => void = () => {};
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  let sent = 0;
  routes.set(path, async () => {
    sent += 1;
    if (sent > 1) return json(200, { ok: true });
    await gate;
    return json(401, { error: "gone", reason: "session_invalid" });
  });
  const pending = api.apiFetch(path, method === "GET" ? {} : { method, body: "{}" });
  sessionResponse = () => json(200, renewed);
  if (announced) await broadcast({ type: "signed-in" });
  let outcome: unknown;
  await act(async () => {
    release();
    outcome = await pending.then(
      (value) => value,
      (err: unknown) => err,
    );
  });
  await act(settle);
  return outcome;
}

test("a read refused under the session this tab replaced keeps the page and is sent again", async () => {
  await mountSignedIn();
  for (const announced of [true, false]) {
    requests = [];
    const outcome = await staleRequestAfterRenewal(
      "/api/status",
      "GET",
      session({ csrf_token: announced ? "csrf-2" : "csrf-3" }),
      announced,
    );
    assert.equal(
      state().isAuthenticated,
      true,
      `announced=${announced}: a stale request's 401 must not sign the page out`,
    );
    assert.equal(state().signOutNotice, null);
    assert.equal(state().session?.csrf_token, announced ? "csrf-2" : "csrf-3");
    assert.deepEqual(outcome, { ok: true });
    assert.equal(requests.filter((r) => r.url.endsWith("/api/status")).length, 2);
  }
  assert.equal(reloads, 0);
});

test("a change refused under the session this tab replaced fails without signing out", async () => {
  await mountSignedIn();
  const outcome = await staleRequestAfterRenewal(
    "/api/thing",
    "POST",
    session({ csrf_token: "csrf-2" }),
    true,
  );
  assert.equal(state().isAuthenticated, true, "a stale request's 401 must not sign the page out");
  assert.equal(state().signOutNotice, null);
  assert.ok(outcome instanceof api.UnauthorizedError);
  assert.ok(!(outcome instanceof api.SessionExpiredError));
  // Not sent again: only a read is retried.
  assert.equal(requests.filter((r) => r.url.endsWith("/api/thing")).length, 1);
});

test("a request refused after another account signed in on this browser reloads the page", async () => {
  await mountSignedIn();
  await staleRequestAfterRenewal(
    "/api/status",
    "GET",
    session({ principal_id: "principal-b", csrf_token: "csrf-b" }),
    false,
  );
  assert.equal(reloads, 1);
  assert.equal(state().signOutNotice, null);
});

test("a request refused with no session left still signs out", async () => {
  await mountSignedIn();
  routes.set("/api/status", () => json(401, { error: "gone", reason: "session_invalid" }));
  sessionResponse = () => json(401, { error: "gone", reason: "session_invalid" });
  await act(async () => {
    await api.apiFetch("/api/status").catch(() => undefined);
  });
  await act(settle);
  assert.equal(state().isAuthenticated, false);
  assert.deepEqual(state().signOutNotice, { kind: "session-ended" });
  assert.equal(requests.filter((r) => r.url.endsWith("/api/status")).length, 1);
});

// ---------------------------------------------------------------------------
// Expiry timing and the re-auth window
// ---------------------------------------------------------------------------

test("the banner shows in the last two minutes", async () => {
  await mountSignedIn(session({ expires_at: Math.floor(Date.now() / 1000) + 60 }));
  assert.equal(state().expiryWarning, true);
  assert.equal(state().reauthRequired, false);
});

test("a session past its deadline asks for re-auth on the server's clock", async () => {
  const s = session({ expires_at: Math.floor(Date.now() / 1000) + 600 });
  providers = ["corp"];
  // The server's clock is an hour ahead of this browser: ten minutes left by
  // the browser's clock is already fifty minutes past the deadline.
  sessionResponse = () =>
    new Response(JSON.stringify(s), {
      status: 200,
      headers: { Date: new Date(Date.now() + 3_600_000).toUTCString() },
    });
  await mount();
  assert.equal(state().reauthRequired, true);
  assert.equal(auth.getUsableOidcSession(), null);
});

test("re-auth opens the provider's popup; a blocked popup can continue in the tab", async () => {
  await mountSignedIn();
  await fire("reauth");
  let attempt = "";
  await act(async () => {
    attempt = state().reauthenticate();
  });
  assert.equal(attempt, "opened");
  assert.deepEqual(opened, ["/auth/sign-in/corp?popup=1"]);
  assert.equal(state().reauthPending, true);

  popupBlocked = true;
  await act(async () => {
    attempt = state().reauthenticate();
  });
  assert.equal(attempt, "blocked");
  await act(async () => {
    state().continueReauthHere();
  });
  const start = new URL(assigned[0]!, "https://zc.example");
  assert.equal(start.pathname, "/auth/sign-in/corp");
  assert.equal(start.searchParams.get("return"), "/agent/main");
  assert.match(start.searchParams.get("notice") ?? "", /^[a-f0-9-]{36}$/);
});

test("a full-page sign-in tells other tabs once and restores the exact return URL", async () => {
  providers = ["corp"];
  fakeWindow.location.search = "?sort=new";
  fakeWindow.location.hash = "#turn";
  await mountScreen();

  const heard: unknown[] = [];
  const otherTab = new BroadcastChannel("zeroclaw-auth");
  otherTab.onmessage = (event: MessageEvent) => heard.push(event.data);
  try {
    await act(async () => { state().signIn("corp"); });
    const start = new URL(assigned[0]!, "https://zc.example");
    assert.equal(start.searchParams.get("return"), "/agent/main?sort=new#turn");
    const notice = start.searchParams.get("notice");
    assert.ok(notice);
    await unmount();

    // The successful gateway callback redirects to this location with its session cookie.
    const completed = `#turn#zeroclaw-signed-in=${notice}`;
    fakeWindow.location.hash = completed;
    sessionResponse = () => json(200, session());
    await mount();
    assert.equal(state().isAuthenticated, true);
    assert.deepEqual(heard, [{ type: "signed-in" }]);
    assert.deepEqual(replacedUrls, ["/agent/main?sort=new#turn"]);

    await unmount();
    await mount();
    assert.deepEqual(heard, [{ type: "signed-in" }]);

    // Loading a bookmark of the completed callback also stays quiet.
    await unmount();
    fakeWindow.location.hash = completed;
    await mount();
    assert.deepEqual(heard, [{ type: "signed-in" }]);
  } finally {
    otherTab.close();
  }
});

async function returnFromFullPageSignIn(): Promise<void> {
  providers = ["corp"];
  await mountScreen();
  await act(async () => { state().signIn("corp"); });
  const notice = new URL(assigned[0]!, "https://zc.example").searchParams.get("notice");
  assert.ok(notice);
  await unmount();
  fakeWindow.location.hash += `#zeroclaw-signed-in=${notice}`;
}

test("a completed sign-in announces once when a reload recovers the cookie session", async () => {
  await returnFromFullPageSignIn();
  const heard: unknown[] = [];
  const otherTab = new BroadcastChannel("zeroclaw-auth");
  otherTab.onmessage = (event: MessageEvent) => heard.push(event.data);
  try {
    sessionResponse = () => json(503, { error: "unavailable" });
    await mountScreen();
    assert.equal(state().isAuthenticated, false);
    assert.equal(rendered("data-signin-provider"), 1);
    assert.deepEqual(heard, []);

    await unmount();
    sessionResponse = () => json(200, session());
    await mountScreen();
    assert.equal(state().isAuthenticated, true);
    assert.deepEqual(heard, [{ type: "signed-in" }]);
    assert.deepEqual(replacedUrls, ["/agent/main"]);

    await unmount();
    await mountScreen();
    assert.deepEqual(heard, [{ type: "signed-in" }]);
  } finally {
    otherTab.close();
  }
});

test("a sign-out cancels a completion notice waiting for the gateway", async () => {
  await returnFromFullPageSignIn();
  sessionResponse = () => json(503, { error: "unavailable" });
  await mountScreen();
  await broadcast({ type: "signed-out" });
  await unmount();

  const heard: unknown[] = [];
  const otherTab = new BroadcastChannel("zeroclaw-auth");
  otherTab.onmessage = (event: MessageEvent) => heard.push(event.data);
  try {
    sessionResponse = () => json(200, session({ display_name: "Later session" }));
    await mountScreen();
    assert.equal(state().session?.display_name, "Later session");
    assert.deepEqual(heard, []);
  } finally {
    otherTab.close();
  }
});

test("starting sign-in again after a failed check returns to the original fragment", async () => {
  fakeWindow.location.hash = "#turn";
  await returnFromFullPageSignIn();
  sessionResponse = () => json(503, { error: "unavailable" });
  await mountScreen();

  await act(async () => { state().signIn("corp"); });
  const next = new URL(assigned[1]!, "https://zc.example");
  assert.equal(next.searchParams.get("return"), "/agent/main#turn");
  // An unrelated session event during navigation must not discard the new attempt.
  await broadcast({ type: "signed-out" });
  await unmount();
  fakeWindow.location.hash = `#turn#zeroclaw-signed-in=${next.searchParams.get("notice")}`;
  sessionResponse = () => json(200, session());
  await mountScreen();
  assert.equal(fakeWindow.location.hash, "#turn");
});

test("returning from an abandoned sign-in ignores a lookalike fragment", async () => {
  await mountSignedIn();
  const heard: unknown[] = [];
  const otherTab = new BroadcastChannel("zeroclaw-auth");
  otherTab.onmessage = (event: MessageEvent) => heard.push(event.data);
  try {
    await act(async () => { state().continueReauthHere(); });
    const notice = new URL(assigned[0]!, "https://zc.example").searchParams.get("notice");
    assert.ok(notice);
    await unmount();
    fakeWindow.location.hash = "#zeroclaw-signed-in=some-other-attempt";
    await mount();
    assert.equal(state().isAuthenticated, true);
    assert.deepEqual(heard, []);
    assert.deepEqual(replacedUrls, []);

    await unmount();
    fakeWindow.location.hash = `#zeroclaw-signed-in=${notice}`;
    await mount();
    assert.deepEqual(heard, []);
  } finally {
    otherTab.close();
  }
});

// ---------------------------------------------------------------------------
// A socket opened under a session that a re-auth later replaced
// ---------------------------------------------------------------------------

test("early re-auth: the old session's 4401 moves chat to the new session without a prompt", async () => {
  // Signed in, two minutes from expiry, with a chat socket open on that session.
  await mountSignedIn(session({ expires_at: Math.floor(Date.now() / 1000) + 60 }));
  assert.equal(state().expiryWarning, true);
  const chat = new WebSocketClient({ agentAlias: "main", sessionId: "s1", reconnectDelay: 1 });
  chat.connect();
  assert.equal(FakeWebSocket.instances.length, 1);

  // Re-authenticate as the same account before the original expires.
  sessionResponse = () =>
    json(200, session({ csrf_token: "csrf-2", expires_at: Math.floor(Date.now() / 1000) + 3600 }));
  await broadcast({ type: "signed-in" });
  assert.equal(state().session?.csrf_token, "csrf-2");
  assert.equal(state().expiryWarning, false);
  // The live socket stays put until its own session ends.
  assert.equal(FakeWebSocket.instances.length, 1);

  // The original session expires: the gateway closes its socket with 4401.
  await act(async () => {
    FakeWebSocket.instances[0]!.serverClose(4401);
  });
  await act(settle);
  assert.equal(state().reauthRequired, false);
  assert.equal(state().isAuthenticated, true);
  // The chat reconnected, on the cookie of the replacement session.
  assert.equal(FakeWebSocket.instances.length, 2);
  chat.disconnect();
});

test("plain expiry: the socket's 4401 with no newer session asks for re-auth", async () => {
  await mountSignedIn();
  const chat = new WebSocketClient({ agentAlias: "main", sessionId: "s1", reconnectDelay: 1 });
  chat.connect();
  sessionResponse = () => json(401, { error: "expired", reason: "session_expired" });
  await act(async () => {
    FakeWebSocket.instances[0]!.serverClose(4401);
  });
  await act(settle);
  assert.equal(state().reauthRequired, true);
  assert.equal(state().isAuthenticated, true);
  assert.equal(FakeWebSocket.instances.length, 1);
  // While the prompt is up, sockets and streams don't retry on a timer.
  assert.equal(auth.isReauthPending(), true);
  chat.disconnect();
});


// ---------------------------------------------------------------------------
// Gateway reloads
// ---------------------------------------------------------------------------

test("a page load that meets a gateway reload waits it out and signs in", async () => {
  restartingOnce = new Set(["/health", "/api/auth/methods", "/api/auth/session"]);
  await mountSignedIn();
  assert.deepEqual(state().providers, [{ alias: "corp", provider: "oidc.corp" }]);
  assert.equal(restartingOnce.size, 0);
});

test("a session check that meets a gateway reload resumes instead of prompting", async () => {
  await mountSignedIn();
  restartingOnce = new Set(["/api/auth/session"]);
  await fire("sessionEnded");
  assert.equal(restartingOnce.size, 0);
  assert.equal(state().reauthRequired, false);
  assert.equal(state().isAuthenticated, true);
  assert.equal(state().signOutNotice, null);
});

test("sign-out that meets a gateway reload still signs out", async () => {
  await mountSignedIn();
  restartingOnce = new Set(["/auth/sign-out"]);
  const before = requests.length;
  await act(async () => {
    await state().signOut();
  });
  await act(settle);
  // Sent again as it was: the refusal is not taken for a stale CSRF token.
  const during = requests.slice(before);
  assert.equal(during.filter((r) => r.url.endsWith("/auth/sign-out")).length, 2);
  assert.equal(during.filter((r) => r.url.endsWith("/api/auth/session")).length, 0);
  assert.equal(state().isAuthenticated, false);
  assert.deepEqual(state().signOutNotice, { kind: "signed-out", provider: "corp" });
});

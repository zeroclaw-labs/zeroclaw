// Focused check for the session race raised on PR #13313: a history page
// that resolves after a sign-out and re-pair must not write the old peer's
// messages into the shared map or move the shared sequence cursor.
//
// Run: node --test scripts/webapp/app_session_race_test.mjs
//
// app.js is a browser classic script wrapped in an IIFE, so the harness
// evaluates the real file in a vm with a minimal DOM shim and injects one
// line before the closing wrapper that exposes the internals under test.
import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import path from "node:path";
import vm from "node:vm";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const SRC = path.join(
  HERE,
  "../../crates/zeroclaw-channels/src/webapp/static/app.js",
);

function stubEl() {
  const el = {
    children: [],
    scrollTop: 0,
    scrollHeight: 0,
    clientHeight: 0,
    value: "",
    textContent: "",
    innerHTML: "",
    disabled: false,
    style: {},
    dataset: {},
    classList: { add() {}, remove() {}, toggle() {} },
    append(...nodes) {
      el.children.push(...nodes);
    },
    replaceChildren(...nodes) {
      el.children = nodes;
    },
    setAttribute() {},
    removeAttribute() {},
    addEventListener() {},
    removeEventListener() {},
    setCustomValidity() {},
    reportValidity() {},
    focus() {},
    blur() {},
    click() {},
    closest() {
      return null;
    },
  };
  return el;
}

function jsonResponse(body) {
  return { ok: true, status: 200, json: async () => body };
}

function messageEvent(seq, id, body) {
  return { seq, message: { id, direction: "in", body, reaction: null, created_at: seq * 1000 } };
}

// Loads app.js in a vm. `fetchStub(url, init)` stands in for the network.
function loadApp(fetchStub) {
  const store = new Map();
  const sandbox = {
    console,
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    crypto,
    AbortController,
    URLSearchParams,
    TextEncoder,
    TextDecoder,
    Promise,
    fetch: fetchStub,
    localStorage: {
      getItem: (k) => (store.has(k) ? store.get(k) : null),
      setItem: (k, v) => store.set(k, String(v)),
      removeItem: (k) => store.delete(k),
    },
    location: { pathname: "/", search: "", hash: "" },
    navigator: { userAgent: "node-session-race-test", clipboard: null },
    document: {
      getElementById: () => stubEl(),
      createElement: () => stubEl(),
      addEventListener() {},
      visibilityState: "visible",
      body: stubEl(),
    },
  };
  sandbox.window = sandbox;
  sandbox.globalThis = sandbox;
  const ctx = vm.createContext(sandbox);
  const source = readFileSync(SRC, "utf8");
  const closer = source.lastIndexOf("})();");
  assert.ok(closer > 0, "app.js must end with its IIFE wrapper");
  const hook = `globalThis.__t = { syncAll, messages, getSeq: () => latestSeq, getGen: () => sessionGeneration, bumpSession: () => { sessionGeneration++; }, setSession: (t, u, d) => { token = t; user = u; deviceId = d; }, getToken: () => token, clearSession };`;
  vm.runInContext(source.slice(0, closer) + hook + source.slice(closer), ctx);
  return sandbox.__t;
}

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

async function stalePageScenario(delayPoint) {
  let releaseStale;
  const seenAuth = [];
  const t = loadApp((url, init) => {
    const auth = (init && init.headers && init.headers.Authorization) || "";
    seenAuth.push(auth);
    if (auth === "Bearer tokA") {
      if (delayPoint === "fetch") {
        // Peer A's first page stalls until the test releases it late.
        return new Promise((resolve) => {
          releaseStale = resolve;
        });
      }
      // Headers arrive on time; the body read stalls instead.
      return Promise.resolve({
        ok: true,
        status: 200,
        json: () =>
          new Promise((resolve) => {
            releaseStale = resolve;
          }),
      });
    }
    return Promise.resolve(
      jsonResponse({ events: [messageEvent(1, 11, "bob one"), messageEvent(2, 12, "bob two")], latest: 2 }),
    );
  });

  t.setSession("tokA", "alice", "devA");
  const genA = t.getGen();
  const liveA = () => t.getGen() === genA;
  const stale = t.syncAll(stubEl(), liveA);
  await tick();
  assert.equal(typeof releaseStale, "function", "peer A's page should be in flight");

  // Sign out and pair as a different peer while A's page is still open.
  t.bumpSession();
  t.clearSession();
  t.setSession("tokB", "bob", "devB");

  // A delayed fetch resolves with a response; a delayed body read resolves
  // with the parsed payload itself.
  const staleBody = { events: [messageEvent(1, 99, "alice secret")], latest: 1 };
  releaseStale(delayPoint === "fetch" ? jsonResponse(staleBody) : staleBody);
  await stale;
  assert.deepEqual([...t.messages.values()].map((m) => m.body), [], "stale page must not enter history");
  assert.equal(t.getSeq(), 0, "stale page must not move the cursor");

  const fresh = t.syncAll(stubEl(), () => true);
  await fresh;
  assert.deepEqual(
    [...t.messages.values()].map((m) => m.body).sort(),
    ["bob one", "bob two"],
    "the new peer sees only their own messages",
  );
  assert.equal(t.getSeq(), 2, "the new peer keeps their own cursor");
  assert.ok(seenAuth.includes("Bearer tokB"), "the new session issues its own requests");
}

test("a stale history page cannot write into the next peer's chat (delayed fetch)", async () => {
  await stalePageScenario("fetch");
});

test("a stale history page cannot write into the next peer's chat (delayed body read)", async () => {
  await stalePageScenario("body");
});

test("a late 401 from an old session does not tear down a new one", async () => {
  let releaseUnauthorized;
  const t = loadApp((url, init) => {
    const auth = (init && init.headers && init.headers.Authorization) || "";
    if (auth === "Bearer tokA") {
      return new Promise((resolve) => {
        releaseUnauthorized = resolve;
      });
    }
    return Promise.resolve(jsonResponse({ events: [], latest: 0 }));
  });

  t.setSession("tokA", "alice", "devA");
  const genA = t.getGen();
  const liveA = () => t.getGen() === genA;
  const stale = t.syncAll(stubEl(), liveA).catch(() => "unauthorized");
  await tick();

  t.bumpSession();
  t.clearSession();
  t.setSession("tokB", "bob", "devB");

  releaseUnauthorized({ ok: false, status: 401, json: async () => ({}) });
  assert.equal(await stale, "unauthorized");
  assert.equal(t.getGen(), genA + 1, "the new session's generation survives the late 401");
  assert.equal(t.getToken(), "tokB", "the late 401 must not clear the new session's token");
});
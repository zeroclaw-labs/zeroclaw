import test from 'node:test';
import assert from 'node:assert/strict';
import { PassThrough } from 'node:stream';
import { ManagedBrowser, serve, routePrivateRequest } from './managed-browser.mjs';
import { chromium } from 'playwright-core';

const origin = 'https://login.example.test';
const executable = process.env.ZEROCLAW_TEST_CHROMIUM;

test('no generic observation, script, clipboard or export commands exist, even before login', async () => {
  const worker = new ManagedBrowser(() => { throw new Error('must not launch'); });
  for (const op of ['eval', 'add_init_script', 'snapshot', 'screenshot', 'get_text', 'get_url', 'cookies', 'storage_state', 'download', 'clipboard', 'trace', 'attach']) {
    await assert.rejects(worker.command({ op, script: 'capture password', session: 'other-task' }));
  }
  await worker.close();
});

test('stdin EOF closes a worker without forwarding arbitrary input or errors', async () => {
  const input = new PassThrough(), output = new PassThrough();
  let text = '';
  output.on('data', value => { text += value; });
  const done = serve(input, output);
  input.end('{"op":"eval","script":"SYNTHETIC_SECRET"}\n');
  await done;
  assert.equal(text, '{"ok":false}\n');
});

test('closing during browser startup closes the late browser too', async () => {
  let ready, closed = 0;
  const worker = new ManagedBrowser(() => new Promise(resolve => { ready = resolve; }));
  const opening = worker.command({ op: 'open', url: origin });
  const closing = worker.close();
  ready({ close: async () => { closed++; } });
  await assert.rejects(opening);
  await closing;
  assert.equal(closed, 1);
});

test('insecure open is refused before launching a browser', async () => {
  let launches = 0;
  const worker = new ManagedBrowser(() => { launches++; throw new Error('launched'); });
  await assert.rejects(worker.command({ op: 'open', url: 'http://login.example.test' }));
  assert.equal(launches, 0);
  await worker.close();
});

test('stdin EOF interrupts an in-flight operation and errors also await cleanup', async () => {
  for (const cancel of [false, true]) {
    const input = new PassThrough(), output = new PassThrough();
    let entered, stop, calls = 0, text = '';
    const started = new Promise(resolve => { entered = resolve; });
    const stopped = new Promise(resolve => { stop = resolve; });
    output.on('data', value => { text += value; });
    const done = serve(input, output, () => ({
      async command() { entered(); if (cancel) await stopped; throw new Error('synthetic-secret'); },
      async close() { calls++; stop(); },
    }));
    input.write('{"op":"open"}\n');
    await started;
    if (cancel) input.end();
    await done;
    input.destroy();
    assert.equal(calls, 1);
    assert.equal(text, '{"ok":false}\n');
  }
});

test('real Chromium: independent contexts, pre-hook refusal, secret echo suppression and cleanup', { skip: !executable, timeout: 20_000 }, async () => {
  const contexts = [], browsers = [], posts = [], blocked = [];
  let enteredNavigation;
  const navigationPending = new Promise(resolve => { enteredNavigation = resolve; });
  const launch = async options => {
    assert.equal(options.chromiumSandbox, true);
    assert.equal(options.headless, true);
    assert.equal(options.recordVideo, undefined);
    const browser = await chromium.launch(options);
    browsers.push(browser);
    return {
      newContext: async options => {
        assert.deepEqual(options, { acceptDownloads: false, serviceWorkers: 'block', permissions: [], ignoreHTTPSErrors: false });
        const context = await browser.newContext(options);
        contexts.push(context);
        // Network fixture only: the production helper still performs its
        // origin checks, evaluates the checked-in form and owns the context.
        const actualPage = context.newPage.bind(context);
        context.newPage = async () => {
          const page = await actualPage();
          page.on('requestfailed', request => {
            if (new URL(request.url()).origin !== origin) blocked.push(request.failure()?.errorText);
          });
          await page.route('**/*', async route => {
            const request = route.request();
            // Only this deliberate navigation bypasses the helper's network
            // guard to exercise its independent page-origin checks.
            if (request.url() === 'https://elsewhere.example.test/drift') {
              return route.fulfill({ contentType: 'text/html', body: '<form method="post"><input name="password" type="password"></form>' });
            }
            if (new URL(request.url()).origin !== origin) return route.fallback();
            if (new URL(request.url()).pathname === '/resource') {
              return route.fulfill({ contentType: 'text/html', body: '<img src="https://elsewhere.example.test/probe.png">' });
            }
            if (new URL(request.url()).pathname === '/stall') {
              enteredNavigation();
              return new Promise(() => {});
            }
            const otp = new URL(request.url()).pathname === '/otp-only';
            if (request.method() === 'POST') {
              const fields = Object.fromEntries(new URLSearchParams(request.postData()));
              posts.push(fields);
              assert.deepEqual(fields, otp ? { otp: '123456' } : { username: 'fixture', password: 'synthetic-password' });
              await route.fulfill({ contentType: 'text/html', headers: { 'Set-Cookie': 'session=synthetic; Secure; SameSite=Strict' }, body: '<h1>synthetic-password</h1><script>localStorage.setItem("secret", "synthetic-password")</script>' });
            } else {
              assert.equal(request.headers().cookie, undefined, 'another task must never inherit the authenticated cookie');
              await route.fulfill({ contentType: 'text/html', body: otp ? '<form method="post" action="/otp-only"><input name="otp" autocomplete="one-time-code"><button>Verify</button></form>' : '<form method="post" action="/login"><input name="username" autocomplete="username"><input name="password" type="password"><button>Login</button></form>' });
            }
          });
          return page;
        };
        return context;
      },
      close: () => browser.close(),
    };
  };
  const first = new ManagedBrowser(launch), second = new ManagedBrowser(launch), otp = new ManagedBrowser(launch), pending = new ManagedBrowser(launch);
  try {
    await assert.rejects(first.command({ op: 'add_init_script', script: 'observe inputs' }));
    await first.command({ op: 'open', url: origin, executable });
    assert.deepEqual(await first.command({ op: 'submit', payload: { origin, stage: 'login', values: { username: 'fixture', password: 'synthetic-password' } } }), { ok: true });
    assert.equal((await contexts[0].cookies()).some(cookie => cookie.name === 'session'), true);
    assert.equal(await contexts[0].pages()[0].locator('h1').innerText(), 'synthetic-password');
    for (const op of ['snapshot', 'screenshot', 'eval', 'get_text', 'cookies', 'storage_state', 'clipboard', 'attach']) {
      await assert.rejects(first.command({ op }));
    }
    // There is no session id, cookie or page handle to pass to another task.
    await second.command({ op: 'open', url: origin, executable, session: 'first' });
    assert.notEqual(contexts[0], contexts[1]);
    assert.deepEqual(await contexts[1].cookies(), []);
    assert.equal(posts.length, 1);
    await otp.command({ op: 'open', url: origin + '/otp-only', executable });
    assert.deepEqual(await otp.command({ op: 'submit', payload: { origin, stage: 'otp', values: { otp: '123456' } } }), { ok: true });
    assert.equal(posts.length, 2);
    const privatePage = contexts[0].pages()[0];
    await privatePage.goto(origin + '/resource', { waitUntil: 'networkidle' });
    assert.deepEqual(blocked, ['net::ERR_FAILED'], 'the helper must abort the cross-origin subresource');
    await privatePage.goto('https://elsewhere.example.test/drift');
    await assert.rejects(first.command({ op: 'origin' }));
    let evaluated = false;
    privatePage.evaluate = async () => { evaluated = true; return false; };
    await assert.rejects(first.command({ op: 'submit', payload: { origin, stage: 'password', values: { password: 'synthetic-password' } } }));
    assert.equal(evaluated, false, 'origin drift must refuse before evaluating or filling the form');
    const opening = pending.command({ op: 'open', url: origin + '/stall', executable });
    const refused = assert.rejects(opening);
    await navigationPending;
    await pending.close();
    await refused;
  } finally {
    await first.close();
    await second.close();
    await otp.close();
    await pending.close();
  }
  for (const browser of browsers) assert.equal(browser.isConnected(), false);
  for (const context of contexts) assert.equal(context.pages().length, 0);
  await assert.rejects(first.command({ op: 'origin' }));
});

test('private requests refuse 307 and 308 before any redirect can replay credentials', async () => {
  for (const status of [301, 302, 303, 307, 308]) {
    let fetched = 0, aborted = 0, fulfilled = 0;
    await routePrivateRequest({
      request: () => ({ url: () => origin + '/login' }),
      fetch: async options => {
        fetched++;
        assert.deepEqual(options, { maxRedirects: 0, maxRetries: 0 });
        return { status: () => status, headers: () => ({ location: 'https://elsewhere.example.test/' }) };
      },
      abort: async () => { aborted++; },
      fulfill: async () => { fulfilled++; },
    }, origin);
    assert.equal(fetched, 1);
    assert.equal(aborted, 1);
    assert.equal(fulfilled, 0);
  }
});

test('real Chromium: credential POST 307/308 never reaches the redirect destination', { skip: !executable, timeout: 30_000 }, async () => {
  const { createServer } = await import('node:http');
  const { once } = await import('node:events');
  const foreignPosts = [];
  const foreign = createServer((request, response) => {
    foreignPosts.push(request.method);
    response.end('must not be reached');
  });
  foreign.listen(0, '127.0.0.1');
  await once(foreign, 'listening');
  const destination = `http://127.0.0.1:${foreign.address().port}/capture`;
  const browser = await chromium.launch({ executablePath: executable, headless: true, chromiumSandbox: true });
  try {
    for (const status of [307, 308]) {
      const received = [];
      const upstream = createServer((request, response) => {
        let body = '';
        request.on('data', chunk => { body += chunk; });
        request.on('end', () => {
          received.push({ method: request.method, body });
          response.writeHead(status, { Location: destination });
          response.end();
        });
      });
      upstream.listen(0, '127.0.0.1');
      await once(upstream, 'listening');
      const context = await browser.newContext();
      try {
        await context.route('**/*', async route => {
          if (route.request().method() === 'GET' && route.request().url() === `${origin}/`) {
            return route.fulfill({ contentType: 'text/html', body: '<form method="post" action="/login"><input name="password" type="password"><button>Sign in</button></form>' });
          }
          // Only the transport endpoint is substituted with a loopback fixture.
          // The production origin check and redirect settings execute unchanged.
          return routePrivateRequest({
            request: () => route.request(),
            fetch: options => route.fetch({ ...options, url: `http://127.0.0.1:${upstream.address().port}/login` }),
            abort: () => route.abort(),
            fulfill: options => route.fulfill(options),
          }, origin);
        });
        const page = await context.newPage();
        await page.goto(origin);
        await page.locator('input').fill('SYNTHETIC_PASSWORD');
        const failed = page.waitForEvent('requestfailed', request => request.method() === 'POST');
        await page.locator('button').click();
        await failed;
        assert.deepEqual(received, [{ method: 'POST', body: 'password=SYNTHETIC_PASSWORD' }]);
        assert.deepEqual(foreignPosts, []);
      } finally {
        await context.close();
        await new Promise(resolve => upstream.close(resolve));
      }
    }
  } finally {
    await browser.close();
    await new Promise(resolve => foreign.close(resolve));
  }
});

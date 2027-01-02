// After cargo web build, run npm run test:reload-resize in web/. Only the gateway is a fixture.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';

// Resizing an iframe changes the document's actual viewport, including media queries
// and dvh units, without navigating away from the open modal.
async function exercise() {
  const check = (ok, reason) => { if (!ok) throw new Error(reason); };
  const frame = document.querySelector('iframe');
  localStorage.setItem('zeroclaw_token', 'fixture');
  localStorage.setItem('zeroclaw-theme', JSON.stringify({
    theme: 'dark', accent: 'cyan', uiFont: 'system', monoFont: 'system-mono',
  }));
  await new Promise(resolve => {
    frame.onload = resolve;
    frame.src = '/doctor';
  });
  const doc = frame.contentDocument;
  const nextFrame = () => new Promise(resolve => requestAnimationFrame(resolve));
  const toggle = () => doc.querySelector('.reload-toggle');
  const trigger = () => doc.querySelector('.reload-details button[aria-haspopup="dialog"]');
  while (!trigger()) await nextFrame();
  check(frame.contentWindow.innerWidth === 1280 && frame.contentWindow.innerHeight === 800,
    'expected desktop viewport');
  check(!toggle().getClientRects().length && trigger().offsetWidth, 'expected desktop banner');
  const opener = trigger();
  opener.click();
  await nextFrame();
  const dialog = doc.querySelector('dialog:modal');
  check(dialog, 'expected a modal on desktop');
  await Promise.all(dialog.getAnimations().map(animation => animation.finished));

  for (const [width, height] of [[320, 480], [867, 360]]) {
    frame.width = width;
    frame.height = height;
    await nextFrame();
    await nextFrame();
    const view = frame.contentWindow;
    check(view.innerWidth === width && view.innerHeight === height, 'viewport did not resize');
    check(toggle().offsetWidth && trigger().offsetWidth, 'expected expanded compact banner');
    check(dialog === doc.querySelector('dialog:modal'), 'modal closed or replaced');
    for (const name of ['Close', 'Cancel', 'Reload']) {
      const button = [...dialog.querySelectorAll('button')].find(b =>
        (b.getAttribute('aria-label') || b.textContent.trim()) === name);
      check(button && !button.disabled, name + ' missing or disabled');
      const r = button.getBoundingClientRect();
      check(r.width > 0 && r.height > 0 && r.left >= 0 && r.top >= 0 &&
        r.right <= width && r.bottom <= height, name + ' outside viewport');
      check(button.contains(doc.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2)),
        name + ' occluded');
    }
  }
  dialog.querySelector('button.btn-secondary').click();
  await nextFrame();
  check(!dialog.open && doc.activeElement === opener, 'Cancel did not restore focus');

  frame.width = 320;
  frame.height = 480;
  await nextFrame();
  const label = toggle().querySelector('span');
  const dismiss = doc.querySelector('.reload-dismiss');
  for (const [size, text] of [
    ['100%', label.textContent],
    ['200%', label.textContent],
    ['100%', 'LongUnbrokenTranslatedConfigurationLabel'],
  ]) {
    doc.documentElement.style.fontSize = size;
    label.textContent = text;
    await nextFrame();
    const arrow = toggle().querySelector('svg').getBoundingClientRect();
    check(arrow.right <= dismiss.getBoundingClientRect().left, 'toggle overlaps dismiss at ' + size);
    check(toggle().scrollWidth <= toggle().clientWidth, 'toggle text overflow at ' + size);
    const banner = toggle().parentElement.getBoundingClientRect();
    for (const control of [toggle(), dismiss]) {
      control.focus();
      const style = frame.contentWindow.getComputedStyle(control);
      const bounds = control.getBoundingClientRect();
      const width = parseFloat(style.outlineWidth);
      const edge = width + parseFloat(style.outlineOffset);
      check(control.matches(':focus-visible') && width > 0 &&
        bounds.top - edge >= banner.top && bounds.bottom + edge <= banner.bottom,
        control.classList[0] + ' focus outline clipped at ' + size);
    }
  }
}

test('reload dialog survives desktop to phone and short landscape resizing', async () => {
  const bin = [process.env.CHROMIUM_BIN, 'chromium', 'chromium-browser', 'google-chrome', 'google-chrome-stable']
    .find(name => name && spawnSync(name, ['--version'], { timeout: 5000 }).status === 0);
  assert.ok(bin, 'Set CHROMIUM_BIN to a Chromium executable');
  const index = await readFile('dist/index.html', 'utf8');
  const result = Promise.withResolvers();
  const server = createServer(async (req, res) => {
    const path = new URL(req.url, 'http://localhost').pathname;
    res.setHeader('Content-Security-Policy', "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:");
    if (path === '/result' && req.method === 'POST') {
      req.setEncoding('utf8');
      let message = '';
      req.on('data', chunk => { message += chunk; });
      req.on('end', () => {
        res.writeHead(204).end();
        result.resolve(message);
      });
      return;
    }
    if (req.method !== 'GET') {
      result.reject(new Error('Unexpected write: ' + path));
      res.writeHead(405).end();
      return;
    }
    if (path === '/') {
      res.setHeader('Content-Type', 'text/html');
      res.end(`<!doctype html><iframe width="1280" height="800"></iframe><script>
        (${exercise})().then(() => 'ok', e => String(e)).then(body => fetch('/result', {method:'POST', body}));
      </script>`);
    } else if (path === '/doctor') {
      res.setHeader('Content-Type', 'text/html');
      res.end(index);
    } else if (/^\/_app\/assets\/[\w.-]+\.(css|js)$/.test(path)) {
      res.setHeader('Content-Type', path.endsWith('.css') ? 'text/css' : 'text/javascript');
      try { res.end(await readFile('dist/' + path.slice('/_app/'.length))); }
      catch (error) { res.writeHead(404).end(); result.reject(error); }
    } else {
      res.setHeader('Content-Type', 'application/json');
      res.end(JSON.stringify({
        '/api/config/drift': { drifted: [{ path: 'risk_profiles.default.auto_approve', drifted: true }] },
        '/api/config/reload-status': { pending_reload: false },
        '/api/status': { check_updates: false },
        '/api/auth/methods': { pairing_required: true, oidc: [] },
      }[path] ?? {}));
    }
  });
  const profile = await mkdtemp(join(tmpdir(), 'reload-resize-'));
  let child;
  const timer = setTimeout(() => result.reject(new Error('Timed out waiting for the dashboard')), 25_000);
  try {
    server.listen(0, '127.0.0.1');
    await once(server, 'listening');
    child = spawn(bin, ['--headless', '--disable-background-networking', '--no-first-run',
      '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1', '--window-size=1400,950',
      `--user-data-dir=${profile}`, `http://127.0.0.1:${server.address().port}/`],
      { stdio: 'ignore' });
    child.once('error', result.reject);
    child.once('exit', code => result.reject(new Error(`Chromium exited early: ${code}`)));
    assert.equal(await result.promise, 'ok');
  } finally {
    clearTimeout(timer);
    server.close();
    server.closeAllConnections();
    if (child?.kill()) await once(child, 'exit');
    await rm(profile, { recursive: true, force: true, maxRetries: 3 });
  }
});

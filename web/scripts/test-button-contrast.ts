import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';
import { createServer } from 'vite';

const chromium = [process.env.CHROMIUM_BIN, 'chromium', 'chromium-browser', 'google-chrome']
  .filter((bin): bin is string => Boolean(bin))
  .find((bin) => {
    try { execFileSync(bin, ['--version'], { stdio: 'ignore', timeout: 5000 }); return true; }
    catch { return false; }
  });

test('primary action contrast and native form submission across the available themes', {
  skip: !chromium && process.env.REQUIRE_CHROMIUM !== '1' ? 'Chromium not installed' : false,
}, async () => {
  assert.ok(chromium, 'REQUIRE_CHROMIUM=1 but no Chromium binary found');
  const dir = mkdtempSync(join(tmpdir(), 'button-contrast-'));
  let report!: (value: string) => void;
  const result = new Promise<string>((resolveResult) => { report = resolveResult; });
  const server = await createServer({
    configFile: false,
    root: process.cwd(),
    cacheDir: join(dir, 'vite'),
    plugins: [react(), tailwindcss(), {
      name: 'button-contrast-fixture',
      configureServer(vite) {
        vite.middlewares.use(async (req, res, next) => {
          if (req.url === '/__button-contrast') {
            res.setHeader('Content-Type', 'text/html');
            res.end(await vite.transformIndexHtml(req.url, '<!doctype html><html><head></head><body><div id="root"></div><script type="module" src="/scripts/button-contrast-fixture.tsx"></script></body></html>'));
          } else if (req.url === '/pair/code') {
            res.setHeader('Content-Type', 'application/json');
            res.end(JSON.stringify({ pairing_code: null, pairing_required: true }));
          } else if (req.url === '/__button-contrast-result' && req.method === 'POST') {
            let body = '';
            for await (const chunk of req) body += String(chunk);
            res.writeHead(204).end();
            report(body);
          } else next();
        });
      },
    }],
    resolve: { alias: { '@': resolve('src') } },
    server: { host: '127.0.0.1', port: 0, hmr: false },
  });
  let child: ReturnType<typeof spawn> | undefined;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let stderr = '';
  try {
    await server.listen();
    const address = server.httpServer?.address();
    assert.ok(address && typeof address === 'object');
    child = spawn(chromium, [
      ...(process.env.CI === 'true' ? ['--no-sandbox'] : []),
      '--headless=new', '--disable-gpu', '--disable-dev-shm-usage',
      '--disable-background-networking', '--no-first-run', '--no-default-browser-check',
      `--user-data-dir=${dir}/profile`, `http://127.0.0.1:${address.port}/__button-contrast`,
    ], { stdio: ['ignore', 'ignore', 'pipe'] });
    child.stderr?.on('data', (chunk) => { stderr += String(chunk); });
    const raw = await Promise.race([result, new Promise<never>((_, reject) => {
      timer = setTimeout(() => reject(new Error(`Button fixture timed out. ${stderr}`)), 30000);
    })]);
    const observed = JSON.parse(raw);
    assert.equal(observed.error, undefined);
    assert.ok(observed.results.length >= 6);
    // Detect an accidental stale-color measurement across the accent choices.
    for (const theme of new Set(observed.results.map((entry: { theme: string }) => entry.theme))) {
      const applied = observed.results.filter((entry: { theme: string }) => entry.theme === theme);
      assert.equal(applied.length, 6);
      assert.equal(new Set(applied.map((entry: { background: string }) => entry.background)).size, 6);
    }
    const failures = observed.results.filter((entry: { contrast: number }) => entry.contrast < 4.5);
    assert.deepEqual(failures.map((entry: { theme: string; accent: string; contrast: number }) =>
      `${entry.theme}/${entry.accent}: ${entry.contrast.toFixed(3)}`), [],
      'normal-sized primary button text must have WCAG AA contrast');
    assert.equal(observed.ordinarySubmissions, 0);
    assert.equal(observed.explicitSubmissions, 1);
    assert.equal(observed.afterDisabled, 1);
    assert.equal(observed.pairingInitiallyDisabled, true);
    assert.deepEqual(observed.pairs, ['synthetic-code']);
    assert.equal(observed.pairingPending, true);
    assert.equal(observed.spinnerMatchesText, true);
    assert.equal(observed.pairingFinished, true);
    console.log(`Verified ${observed.results.length} theme/accent combinations; minimum contrast ${Math.min(...observed.results.map((entry: { contrast: number }) => entry.contrast)).toFixed(3)}:1`);
  } finally {
    clearTimeout(timer);
    child?.kill('SIGKILL');
    await server.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

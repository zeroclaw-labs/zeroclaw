// Browser regression for the real dashboard shell. Run against a local paired
// fixture gateway via Vite, using an installed playwright-core module.
// PLAYWRIGHT_MODULE=/path/to/playwright-core/index.mjs BROWSER_EXECUTABLE=/path/to/chromium
// DASHBOARD_URL=http://127.0.0.1:5173 node scripts/test-sidebar-viewport.mjs
import assert from 'node:assert/strict';
import { mkdir } from 'node:fs/promises';

const { chromium } = await import(process.env.PLAYWRIGHT_MODULE || 'playwright-core');
const origin = process.env.DASHBOARD_URL || 'http://127.0.0.1:5173';
const browser = await chromium.launch({
  executablePath: process.env.BROWSER_EXECUTABLE,
  args: ['--no-sandbox', '--disable-dev-shm-usage'],
});
const evidence = process.env.EVIDENCE_DIR;
if (evidence) await mkdir(evidence, { recursive: true });
let failures = 0;
try {
  for (const width of [320, 375, 390, 1024]) {
    const context = await browser.newContext({ viewport: { width, height: 750 } });
    await context.addInitScript(() => localStorage.setItem('zeroclaw_token', 'synthetic-operator-token'));
    await context.route('**/*', route => new URL(route.request().url()).origin === origin
      ? route.continue() : route.abort());
    const page = await context.newPage();
    try {
      await page.goto(origin + '/agents');
      await page.locator('main').waitFor();
      const mobile = width < 768;
      const aside = page.locator('aside').filter({ has: page.locator('a[href="/acp-console"]') }).nth(mobile ? 1 : 0);
      if (mobile) await page.locator('header button').first().click();
      await aside.waitFor();
      // Desktop automation has no collapsing browser chrome. Constrain the
      // real #root and shell's height to model the smaller dynamic viewport
      // while leaving viewport units (100vh) at the larger height.
      for (const height of [600, 510, 680]) {
        await page.evaluate(height => {
          document.querySelector('#root').style.height = height + 'px';
          // Also constrain the existing shell when testing the old independent
          // dvh declaration; do not alter either sidebar or its navigation.
          document.querySelector('#root aside').parentElement.style.height = height + 'px';
        }, height);
        await page.waitForTimeout(250);
        const geometry = await aside.evaluate(el => {
          const shell = el.parentElement.getBoundingClientRect();
          const nav = el.querySelector('nav');
          nav.scrollTop = nav.scrollHeight;
          const last = nav.querySelector('a[href="/acp-console"]').getBoundingClientRect();
          const footer = el.lastElementChild.getBoundingClientRect();
          return { shellBottom: shell.bottom, asideBottom: el.getBoundingClientRect().bottom,
            navBottom: nav.getBoundingClientRect().bottom, lastTop: last.top, lastBottom: last.bottom,
            footerTop: footer.top, footerBottom: footer.bottom, scrollTop: nav.scrollTop };
        });
        console.log(JSON.stringify({ width, height, ...geometry }));
        if (evidence && height === 510) {
          await page.screenshot({ path: evidence + '/' + width + '.png', clip: { x: 0, y: 0, width, height } });
        }
        try {
          assert.ok(geometry.asideBottom <= geometry.shellBottom + 1, 'sidebar must fit shell');
          assert.ok(geometry.lastBottom <= geometry.navBottom + 1 && geometry.lastTop >= 0, 'last link fully in scroll region');
          assert.ok(geometry.lastBottom <= geometry.shellBottom + 1, 'last link visible inside shell at scroll maximum');
          assert.ok(geometry.footerBottom <= geometry.shellBottom + 1, 'footer visible');
          assert.ok(geometry.scrollTop > 0, 'test must exercise overflowing navigation');
        } catch (error) { failures++; console.error(error.message); }
      }
      if (failures === 0) {
        await aside.locator('a[href="/acp-console"]').click();
        await page.waitForURL('**/acp-console');
      }
    } finally { await context.close(); }
  }
} finally { await browser.close(); }
assert.equal(failures, 0, 'sidebar viewport regressions');

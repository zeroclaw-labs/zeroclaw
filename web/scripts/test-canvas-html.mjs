// Run with CHROMIUM_BIN pointing to a headless Chromium executable.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { test } from 'node:test';
import { canvasHtmlDocument } from '../src/pages/canvasHtmlDocument.ts';

test('Canvas preserves HTML and enforces its frame policy', () => {
  const sample = `<!doctype html><html><head><style>.report { color: rgb(12, 34, 56) }</style></head>
    <body class="report"><textarea><body>example</body></textarea>
    <script>
      addEventListener('securitypolicyviolation', event => {
        parent.postMessage({
          directive: event.effectiveDirective,
          value: document.querySelector('textarea').value,
          color: getComputedStyle(document.body).color
        }, '*');
      });
      fetch('data:text/plain,blocked').catch(() => {});
    </script></body></html>`;
  const srcdoc = canvasHtmlDocument(sample).replaceAll('&', '&amp;').replaceAll('"', '&quot;');
  const page = `<!doctype html><output id="result">waiting</output><script>
    addEventListener('message', ({data, source}) => {
      if (source === document.querySelector('iframe').contentWindow)
        document.querySelector('output').textContent = JSON.stringify(data);
    });
    </script><iframe sandbox="allow-scripts" srcdoc="${srcdoc}"></iframe>`;
  const dir = mkdtempSync(join(tmpdir(), 'canvas-html-'));
  try {
    const fixture = join(dir, 'frame.html');
    writeFileSync(fixture, page);
    const dom = execFileSync(process.env.CHROMIUM_BIN || 'chromium', [
      '--headless', '--disable-gpu', '--disable-background-networking',
      `--user-data-dir=${dir}/profile`, '--virtual-time-budget=3000', '--dump-dom',
      pathToFileURL(fixture).href,
    ], { encoding: 'utf8', timeout: 20000 });
    const result = /<output id="result">([^]*?)<\/output>/.exec(dom);
    assert.ok(result, 'missing result from frame');
    assert.deepEqual(JSON.parse(result[1].replaceAll('&lt;', '<').replaceAll('&gt;', '>')), {
      directive: 'connect-src', value: '<body>example</body>', color: 'rgb(12, 34, 56)',
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

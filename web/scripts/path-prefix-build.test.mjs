import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createContext, SourceTextModule } from 'node:vm';
import test from 'node:test';
import { build } from 'vite';

// Build with the real dashboard configuration: inspecting source URLs misses
// the preload helper Vite emits for lazy pages and their stylesheets.
test('built lazy pages and CSS stay under the mounted asset directory', async () => {
  const root = await mkdtemp(path.join(tmpdir(), 'zeroclaw-path-prefix-'));
  try {
    await writeFile(path.join(root, 'index.html'), '<script type="module" src="/main.js"></script>');
    await writeFile(path.join(root, 'main.js'), 'globalThis.loadPage = () => import("./page.js");');
    await writeFile(path.join(root, 'page.js'), 'import "./page.css"; export { default as icon } from "./icon.svg"; export const loaded = true;');
    await writeFile(path.join(root, 'page.css'), '.page { background: url("./icon.svg"); }');
    await writeFile(path.join(root, 'icon.svg'), '<svg xmlns="http://www.w3.org/2000/svg"/>');
    const result = await build({
      configFile: fileURLToPath(new URL('../vite.config.ts', import.meta.url)),
      root,
      publicDir: false,
      logLevel: 'silent',
      build: { write: false, minify: false, assetsInlineLimit: 0 },
    });
    assert.ok(!Array.isArray(result) && 'output' in result);
    const files = new Map(result.output.map((file) => [file.fileName,
      file.type === 'chunk' ? file.code : String(file.source)]));
    const html = files.get('index.html');
    assert.ok(html);
    const entry = html.match(/src="([^\"]+\.js)"/)?.[1];
    assert.ok(entry?.startsWith('/_app/'), 'HTML retains the gateway-rewritable asset prefix');

    for (const prefix of ['', '/zero', '/team/zero']) {
      const origin = 'https://gateway.example';
      const assetBase = `${origin}${prefix}/_app/`;
      const requested = [];
      function resolveAsset(url) {
        const absolute = new URL(url, `${origin}${prefix}/config/agents`).href;
        requested.push(absolute);
        assert.ok(absolute.startsWith(assetBase), `asset escaped mount: ${absolute}`);
        const source = files.get(absolute.slice(assetBase.length));
        assert.notEqual(source, undefined, `missing built asset: ${absolute}`);
        return { absolute, source };
      }
      const context = createContext({
        URL,
        Event,
        // Only the DOM operations used by Vite's preload helper are needed.
        document: {
          createElement: () => ({
            relList: { supports: () => true },
            addEventListener(event, callback) {
              if (event === 'load') queueMicrotask(() => callback({ type: 'load' }));
            },
            removeEventListener() {},
          }),
          getElementsByTagName: () => [],
          querySelector: () => null,
          head: { appendChild(link) { resolveAsset(link.href); } },
        },
        window: { dispatchEvent: () => true },
      });
      const modules = new Map();
      async function load(url) {
        const { absolute, source } = resolveAsset(url);
        if (modules.has(absolute)) return modules.get(absolute);
        const module = new SourceTextModule(source, {
          context,
          identifier: absolute,
          initializeImportMeta(meta) { meta.url = absolute; },
          async importModuleDynamically(specifier, referrer) {
            const child = await load(new URL(specifier, referrer.identifier).href);
            await child.evaluate();
            return child;
          },
        });
        modules.set(absolute, module);
        await module.link((specifier, referrer) => load(new URL(specifier, referrer.identifier).href));
        return module;
      }
      const main = await load(`${origin}${prefix}${entry}`);
      await main.evaluate();
      const page = await context.loadPage();
      assert.equal(page.loaded, true);
      resolveAsset(page.icon);
      assert.ok(requested.some((url) => url.endsWith('.css')), 'lazy stylesheet was preloaded');
      assert.ok(requested.filter((url) => url.endsWith('.js')).length >= 2);
      const stylesheet = requested.find((url) => url.endsWith('.css'));
      const css = files.get(stylesheet.slice(assetBase.length));
      const cssAsset = css.match(/url\(["']?([^"')]+)["']?\)/)?.[1];
      assert.ok(cssAsset, 'stylesheet contains its emitted image reference');
      resolveAsset(new URL(cssAsset, stylesheet).href);
    }
  } finally {
    assert.equal(path.dirname(path.resolve(root)), path.resolve(tmpdir()));
    await rm(root, { recursive: true, force: true });
  }
});

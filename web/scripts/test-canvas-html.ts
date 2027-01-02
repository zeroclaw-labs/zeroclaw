// End-to-end browser verification of the mounted Canvas component's <iframe>.
// Mounts the real `Canvas.tsx` React component, delivers HTML and SVG frames
// over its WebSocket, extracts the rendered <iframe>'s `sandbox` and `srcDoc`
// properties directly from the mounted component, and executes that exact
// iframe inside headless Chromium to assert:
//   1. literal tag text inside <textarea> survives untouched,
//   2. document body class & computed styles survive untouched,
//   3. the CSP meta blocks outbound fetch() with effectiveDirective = connect-src,
//   4. non-HTML frames (e.g. SVG) render with empty sandbox="" (scripts disabled).
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createServer } from "node:http";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import React, { createElement } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";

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
    this.readyState = 3;
  }
  open(): void {
    this.readyState = 1;
    this.onopen?.();
  }
  emitFrame(frame: {
    canvas_id: string;
    frame_id: string;
    content_type: string;
    content: string;
    timestamp: string;
  }): void {
    this.onmessage?.({ data: JSON.stringify({ type: "frame", frame }) });
  }
}

const location = {
  protocol: "https:",
  host: "zc.example",
  hostname: "zc.example",
  port: "",
  pathname: "/canvas",
  search: "",
};
const fakeWindow = Object.assign(new EventTarget(), {
  location,
  setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms),
  clearTimeout: (id: ReturnType<typeof setTimeout>) => clearTimeout(id),
  setInterval: (fn: () => void, ms: number) => setInterval(fn, ms),
  clearInterval: (id: ReturnType<typeof setInterval>) => clearInterval(id),
});
const fakeDocument = Object.assign(new EventTarget(), {
  hidden: false,
  documentElement: {},
});
const fakeGetComputedStyle = () => ({
  getPropertyValue: () => "",
});
Object.assign(globalThis, {
  window: fakeWindow,
  document: fakeDocument,
  location,
  WebSocket: FakeWebSocket,
  React,
  getComputedStyle: fakeGetComputedStyle,
});
(
  globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }
).IS_REACT_ACT_ENVIRONMENT = true;
globalThis.fetch = async () =>
  new Response(JSON.stringify({ canvases: [] }), {
    status: 200,
    headers: { "Content-Type": "application/json" },
  });

const { default: Canvas } = await import("../src/pages/Canvas.tsx");

function findChromium(): string | null {
  const candidates = [
    process.env.CHROMIUM_BIN,
    "chromium",
    "chromium-browser",
    "google-chrome",
    "google-chrome-stable",
  ].filter((x): x is string => Boolean(x));
  for (const bin of candidates) {
    try {
      execFileSync(bin, ["--version"], { stdio: "ignore", timeout: 5000 });
      return bin;
    } catch {
      // try next candidate
    }
  }
  return null;
}

async function runIframeInChromium(
  chromiumBin: string,
  sandbox: string,
  srcDoc: string,
): Promise<{ directive: string; value: string; color: string }> {
  // Pass sandbox + srcdoc via JSON inside a script block and assign DOM
  // properties directly — avoids manual HTML entity escaping while exercising
  // the exact iframe attributes produced by the mounted Canvas component.
  const payload = JSON.stringify({ sandbox, srcDoc }).split("<").join("\\u003c");
  const page = `<!doctype html><html><body><output id="result">waiting</output><script>
    const cfg = ${payload};
    addEventListener('message', ({ data, source }) => {
      const frame = document.querySelector('iframe');
      if (frame && source === frame.contentWindow) {
        document.querySelector('output').textContent = JSON.stringify(data);
        fetch('/result', { method: 'POST', body: JSON.stringify(data) }).catch(() => {});
      }
    });
    const iframe = document.createElement('iframe');
    iframe.setAttribute('sandbox', cfg.sandbox);
    iframe.srcdoc = cfg.srcDoc;
    document.body.appendChild(iframe);
  </script></body></html>`;

  const dir = mkdtempSync(join(tmpdir(), "canvas-html-"));
  let resolveResult!: (value: { directive: string; value: string; color: string }) => void;
  const resultPromise = new Promise<{ directive: string; value: string; color: string }>(
    (resolve) => {
      resolveResult = resolve;
    },
  );
  const server = createServer((req, res) => {
    if (req.method === "POST" && req.url === "/result") {
      let body = "";
      req.setEncoding("utf8");
      req.on("data", (chunk) => {
        body += chunk;
      });
      req.on("end", () => {
        res.writeHead(204);
        res.end();
        try {
          resolveResult(JSON.parse(body));
        } catch {
          // ignore malformed body; timeout will fail the test
        }
      });
      return;
    }
    res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    res.end(page);
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert.ok(address && typeof address === "object", "ephemeral server address");
  const url = `http://127.0.0.1:${address.port}/`;

  const args = [
    "--headless=new",
    "--disable-gpu",
    "--disable-dev-shm-usage",
    "--disable-background-networking",
    "--no-first-run",
    "--no-default-browser-check",
    `--user-data-dir=${dir}/profile`,
    url,
  ];
  if (process.env.CI === "true") {
    args.unshift("--no-sandbox");
  }

  const { spawn } = await import("node:child_process");
  const child = spawn(chromiumBin, args, { stdio: ["ignore", "pipe", "pipe"] });
  let stderr = "";
  let timeout: ReturnType<typeof setTimeout> | undefined;
  child.stderr.on("data", (chunk) => {
    stderr += String(chunk);
  });

  try {
    return await Promise.race([
      resultPromise,
      new Promise<never>((_, reject) => {
        timeout = setTimeout(
          () => reject(new Error(`Chromium did not report Canvas iframe result within 20s. stderr=${stderr}`)),
          20000,
        );
      }),
    ]);
  } finally {
    clearTimeout(timeout);
    child.kill("SIGKILL");
    await new Promise<void>((resolve) => server.close(() => resolve()));
    rmSync(dir, { recursive: true, force: true });
  }
}

test("mounted Canvas iframe preserves HTML/style and enforces CSP in headless Chromium", async () => {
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

  let renderer: ReactTestRenderer | null = null;
  await act(async () => {
    renderer = create(createElement(Canvas));
  });
  const ws = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.ok(ws, "Canvas must open a WebSocket");
  await act(async () => ws.open());

  // 1. HTML frame: mounted Canvas must render sandbox="allow-scripts" and CSP-first srcDoc.
  await act(async () => {
    ws.emitFrame({
      canvas_id: "default",
      frame_id: "f-html",
      content_type: "html",
      content: sample,
      timestamp: new Date().toISOString(),
    });
  });

  const htmlIframe = renderer!.root.findByType("iframe");
  const htmlSandbox = String(htmlIframe.props.sandbox);
  assert.equal(htmlSandbox, "allow-scripts");
  const htmlSrcDoc = String(htmlIframe.props.srcDoc);
  assert.ok(
    htmlSrcDoc.startsWith('<!DOCTYPE html><html><head><meta http-equiv="Content-Security-Policy"'),
    "mounted Canvas HTML frame must emit CSP meta first",
  );

  // 2. SVG frame: mounted Canvas must lock down sandbox="" and strip active SVG elements.
  await act(async () => {
    ws.emitFrame({
      canvas_id: "default",
      frame_id: "f-svg",
      content_type: "svg",
      content: '<svg><script>alert(1)</script><foreignObject><b>x</b></foreignObject><circle r="5"/></svg>',
      timestamp: new Date().toISOString(),
    });
  });
  const svgIframe = renderer!.root.findByType("iframe");
  assert.equal(svgIframe.props.sandbox, "");
  const svgSrcDoc = String(svgIframe.props.srcDoc);
  assert.ok(!svgSrcDoc.includes("<script>"), "SVG script tags must be stripped");
  assert.ok(!svgSrcDoc.includes("foreignObject"), "SVG foreignObject must be stripped");
  assert.ok(svgSrcDoc.includes('<circle r="5"/>'), "safe SVG geometry must survive");

  await act(async () => {
    renderer?.unmount();
  });

  // 3. Execute the exact mounted HTML iframe props in real headless Chromium.
  const chromiumBin = findChromium();
  if (!chromiumBin) {
    if (process.env.REQUIRE_CHROMIUM === "1") {
      assert.fail("REQUIRE_CHROMIUM=1 set but no Chromium/Chrome binary found");
    }
    return;
  }
  const observed = await runIframeInChromium(chromiumBin, htmlSandbox, htmlSrcDoc);
  assert.deepEqual(observed, {
    directive: "connect-src",
    value: "<body>example</body>",
    color: "rgb(12, 34, 56)",
  });
});

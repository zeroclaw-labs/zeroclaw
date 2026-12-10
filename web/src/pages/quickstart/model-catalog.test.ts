import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import test from "node:test";
import { createJiti } from "jiti";
import React from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import type { QuickstartFieldDescriptor, QuickstartState } from "../../lib/api.ts";

const state: QuickstartState = {
  quickstart_completed: false,
  agents: [],
  risk_profiles: [],
  runtime_profiles: [],
  model_providers: [],
  channels: [],
  unassigned_channels: [],
  storage: [],
  model_provider_types: [{ kind: "llamacpp", display_name: "llama.cpp", local: true }],
  channel_types: [],
  risk_presets: [],
  runtime_presets: [],
  memory_kinds: [],
  personality_files: [],
};

function field(
  key: string,
  defaultValue: string | null,
  secret = false,
): QuickstartFieldDescriptor {
  return {
    key,
    label: key,
    help: "",
    kind: secret ? "secret" : "string",
    is_secret: secret,
    enum_variants: null,
    required: false,
    default: defaultValue,
  };
}

test("Quickstart suggests models from the current unsaved provider URI", async (context) => {
  const location = new URL("http://test.invalid/quickstart");
  context.mock.timers.enable({ apis: ["setTimeout"] });
  Object.assign(globalThis, {
    location,
    window: Object.assign(new EventTarget(), {
      location,
      setTimeout: (fn: () => void, delay: number) => setTimeout(fn, delay),
      clearTimeout: (timer: ReturnType<typeof setTimeout>) => clearTimeout(timer),
    }),
    document: Object.assign(new EventTarget(), { documentElement: { style: {} } }),
    IS_REACT_ACT_ENVIRONMENT: true,
  });

  const defaultUri = "http://default.invalid/v1";
  const firstUri = "http://first.invalid/v1";
  const currentUri = "http://current.invalid/v1";
  const previews: Array<{
    body: Record<string, string>;
    signal: AbortSignal | null | undefined;
    resolve: (response: Response) => void;
  }> = [];
  const models = (id: string) =>
    Response.json({ model_provider: "llamacpp", models: [id], local: true, live: true });

  let defaultRequests = 0;
  context.mock.method(globalThis, "fetch", async (input: string | URL, init?: RequestInit) => {
    const path = new URL(input, location).pathname;
    switch (path) {
      case "/api/quickstart/state":
        return Response.json(state);
      case "/api/quickstart/fields":
        return Response.json({
          fields: [field("uri", defaultUri), field("api_key", null, true)],
          supports_catalog_uri: true,
        });
      case "/api/config/catalog/models":
        if (init?.method === "POST") {
          const body = JSON.parse(String(init.body)) as Record<string, string>;
          return new Promise<Response>((resolve) => {
            previews.push({ body, signal: init.signal, resolve });
          });
        }
        defaultRequests++;
        return models("family-default");
      case "/api/quickstart/dismiss":
        return new Response(null, { status: 204 });
      default:
        return Response.json({ templates: [] });
    }
  });

  const jiti = createJiti(import.meta.url, {
    fsCache: false,
    jsx: { runtime: "automatic" },
    alias: { "@": fileURLToPath(new URL("../../", import.meta.url)) },
  });
  const { MemoryRouter } = jiti("react-router-dom") as typeof import("react-router-dom");
  const { default: Quickstart } = jiti("./Quickstart.tsx") as typeof import("./Quickstart.tsx");

  let renderer: ReactTestRenderer | undefined;
  await act(async () => {
    renderer = create(React.createElement(MemoryRouter, null, React.createElement(Quickstart)));
  });
  assert(renderer);
  const root = renderer.root;
  context.after(async () => {
    await act(async () => renderer?.unmount());
  });
  const provider = root.findAllByType("select").find((select) =>
    select.findAllByType("option").some((option) => option.props.value === "llamacpp"),
  );
  assert(provider);
  await act(async () => provider.props.onChange({ target: { value: "llamacpp" } }));

  const uri = root.findAllByType("input").find((input) => input.props.placeholder === defaultUri);
  const secret = root.findAllByType("input").find((input) => input.props.type === "password");
  const model = root.findByProps({ list: "qs-model-catalog" });
  const options = () =>
    root.findByType("datalist").findAllByType("option").map((option) => option.props.value);
  assert(uri);
  assert(secret);
  assert.deepEqual(options(), ["family-default"]);

  await act(async () => {
    secret.props.onChange({ target: { value: "fixture-not-sent" } });
    model.props.onChange({ target: { value: "manually-selected" } });
    uri.props.onChange({ target: { value: firstUri } });
  });
  assert.deepEqual(options(), []);
  assert.equal(previews.length, 0);
  await act(async () => context.mock.timers.tick(350));
  const first = previews[0];
  assert(first);
  assert.deepEqual(first.body, { model_provider: "llamacpp", alias: "default", uri: firstUri });

  await act(async () => uri.props.onChange({ target: { value: currentUri } }));
  assert.equal(first.signal?.aborted, true);
  await act(async () => context.mock.timers.tick(350));
  const current = previews[1];
  assert(current);
  assert.deepEqual(current.body, { model_provider: "llamacpp", alias: "default", uri: currentUri });
  await act(async () => current.resolve(models("entered-endpoint")));
  await act(async () => first.resolve(models("outdated-endpoint")));
  assert.deepEqual(options(), ["entered-endpoint"]);
  assert.equal(root.findByProps({ list: "qs-model-catalog" }).props.value, "manually-selected");

  await act(async () => uri.props.onChange({ target: { value: "" } }));
  assert.equal(defaultRequests, 2);
  assert.deepEqual(options(), ["family-default"]);
});

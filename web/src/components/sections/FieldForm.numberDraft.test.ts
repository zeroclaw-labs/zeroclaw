import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { createJiti } from "jiti";
import { createElement, createRef, Fragment } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import type { FieldFormHandle } from "./FieldForm.tsx";
import type { PatchOp } from "../../lib/api.ts";
import type { useConfigDraft as useConfigDraftType } from "../../lib/draftStore.tsx";

const jiti = createJiti(import.meta.url, {
  fsCache: false,
  jsx: { runtime: "automatic" },
  alias: { "@": new URL("../../", import.meta.url).pathname },
});
const token = "goal.default_token_limit";
const cost = "goal.default_cost_limit_usd";
const numberError = `${token}: Must be a number.`;
let tree: ReactTestRenderer | undefined;
const testWindow = new EventTarget();
const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function fixture(t: TestContext, firstToken: number | null = 500) {
  const restores: (() => void)[] = [];
  for (const [key, value] of Object.entries({ window: testWindow, IS_REACT_ACT_ENVIRONMENT: true })) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { value, configurable: true });
    restores.push(() => {
      if (previous) Object.defineProperty(globalThis, key, previous);
      else Reflect.deleteProperty(globalThis, key);
    });
  }
  // Unmount before resetting the window used by beforeunload effects.
  t.after(async () => {
    await act(async () => tree?.unmount());
    tree = undefined;
    restores.reverse().forEach((restore) => restore());
  });

  const patches: PatchOp[][] = [];
  const values = new Map([[token, firstToken], [cost, 2.5]]);
  let finishPatch: (() => void) | undefined;
  let holdPatch = false;
  t.mock.method(globalThis, "fetch", async (input: unknown, init?: RequestInit) => {
    const url = String(input);
    if (init?.method === "OPTIONS" || url === "/api/config/schema") return Response.json({});
    if (url === "/api/config/sections") return Response.json({ sections: [] });
    if (url === "/api/config/list?prefix=goal") {
      return Response.json({
        entries: [...values].map(([path, value]) => ({
          path,
          value: value === null ? "<unset>" : String(value),
          populated: value !== null,
          is_secret: false,
          kind: path === token ? "integer" : "float",
          type_hint: path === token ? "Option<u64>" : "Option<f64>",
        })),
      });
    }
    assert.equal(url, "/api/config");
    assert.equal(init?.method, "PATCH");
    const ops = JSON.parse(String(init?.body)) as PatchOp[];
    patches.push(ops);
    if (holdPatch) {
      holdPatch = false;
      await new Promise<void>((resolve) => { finishPatch = resolve; });
    }
    for (const op of ops) values.set(op.path, typeof op.value === "number" ? op.value : null);
    return Response.json({ saved: true, results: ops, warnings: [] });
  });

  const { default: FieldForm } = await jiti.import<typeof import("./FieldForm.tsx")>("./FieldForm.tsx");
  const { default: UnsavedChangesBanner } = await jiti.import<
    typeof import("../layout/UnsavedChangesBanner.tsx")
  >("../layout/UnsavedChangesBanner.tsx");
  const { ConfigDraftProvider, useConfigDraft } = await jiti.import<
    typeof import("../../lib/draftStore.tsx")
  >("../../lib/draftStore.tsx");
  let store: ReturnType<typeof useConfigDraftType>;
  function Drafts() {
    store = useConfigDraft();
    return null;
  }
  const ref = createRef<FieldFormHandle>();
  async function show(mode: "all" | "hidden" | "scoped" | "away" = "all") {
    await act(async () => {
      const view = createElement(ConfigDraftProvider, null, createElement(Fragment, null,
        createElement(Drafts),
        createElement(UnsavedChangesBanner),
        mode === "away" ? null : createElement(FieldForm, {
          key: mode,
          ref,
          prefix: "goal",
          includePath: mode === "all" ? undefined : (path) => path === cost,
          scopeActionsToIncludedPaths: mode === "scoped",
        }),
      ));
      if (tree) tree.update(view);
      else tree = create(view);
    });
    await act(flush);
  }
  const input = (id: string) => tree!.root.findAllByType("input").find((node) => node.props.id === id)!;
  async function enter(id: string, value: string, badInput = false) {
    const props = input(id).props;
    // Supply the native event's observed facts, including the empty .value
    // that both native bad input and intentional deletion can expose.
    const target = { value, validity: { badInput } };
    await act(async () => (props.onInput ?? props.onChange)({ target, currentTarget: target }));
  }
  const button = (label: string) => tree!.root.findAllByType("button").find((node) =>
    node.children.includes(label),
  );
  const click = (label: string) => act(async () => {
    const control = button(label);
    assert.ok(control);
    assert.equal(control.props.disabled, false);
    control.props.onClick();
    await flush();
  });
  return { show, input, enter, button, click, patches, ref, store: () => store,
    hold: () => { holdPatch = true; },
    finish: async () => act(async () => {
      assert.ok(finishPatch);
      finishPatch();
      await flush();
    }),
  };
}

test("invalid native optional number survives hidden and unmounted forms without a PATCH", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "", true);
  assert.equal(f.input(token).props["aria-invalid"], true);
  assert.equal(f.button("Save")?.props.disabled, true);
  await act(async () => assert.equal(await f.ref.current?.flushSave(), false));
  await f.show("hidden");
  assert.equal(f.input(token), undefined);
  assert.equal(f.button("Save")?.props.disabled, true);
  await f.show("away");
  assert.equal(f.button("Save all")?.props.disabled, true);
  assert.ok(tree!.root.findAllByProps({ role: "alert" }).some((node) => node.children.includes(numberError)));
  await assert.rejects(f.store().saveAll(), { message: numberError });
  assert.deepEqual(f.patches, []);

  await f.show("scoped");
  await f.enter(cost, "3");
  await f.click("Save");
  assert.deepEqual(f.patches, [[{ op: "replace", path: cost, value: 3 }]]);
  assert.equal(f.button("Save all")?.props.disabled, true);

  await f.show();
  assert.equal(f.input(token).props["aria-invalid"], true);
  await f.enter(token, "0");
  await f.click("Save all");
  assert.deepEqual(f.patches[1], [{ op: "replace", path: token, value: 0 }]);
  assert.equal(f.input(token).props.value, "0");
  await f.show("away");
  await f.show();
  await f.enter(token, "", true);
  await f.enter(token, "");
  await f.click("Save");
  assert.deepEqual(f.patches[2], [{ op: "replace", path: token, value: null }]);
});

test("an initially unset number can become invalid without changing its DOM value", async (t) => {
  const f = await fixture(t, null);
  await f.show();
  assert.equal(f.input(token).props.value, "");
  await f.enter(token, "", true);
  assert.equal(f.button("Save all")?.props.disabled, true);
  await f.click("Discard all");
  assert.equal(f.input(token).props["aria-invalid"], undefined);
  assert.equal(f.input(token).props.value, "");
  assert.equal(f.button("Save all"), undefined);
  assert.deepEqual(f.patches, []);
});

for (const control of ["Save", "Save all"]) {
  test(`an older successful ${control} does not discard a later invalid number edit`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(cost, "3");
    f.hold();
    await f.click(control);
    await f.enter(token, "", true);
    await f.finish();
    assert.equal(f.button("Save")?.props.disabled, true);
    assert.equal(f.button("Save all")?.props.disabled, true);
    await assert.rejects(f.store().saveAll(), { message: numberError });
    assert.deepEqual(f.patches, [[{ op: "replace", path: cost, value: 3 }]]);
  });
}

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
const retainedWarning = "retained diagnostic from the saved request";
const rejectedSave = "the earlier request was rejected";
const rejectedRetry = "Synthetic rejection";
let tree: ReactTestRenderer | undefined;
const testWindow = new EventTarget();
const flush = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

async function fixture(
  t: TestContext,
  firstToken: number | string | null = 500,
  outcome: "clean" | "warn" | "reject" = "clean",
) {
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
    // A failed assertion must not leave a coalesced GET hanging into the
    // next fixture or an older PATCH blocked on its test-controlled response.
    await act(async () => {
      finishPatch?.();
      finishList?.();
      await flush();
    });
    restores.reverse().forEach((restore) => restore());
  });

  const patches: PatchOp[][] = [];
  const values = new Map([[token, firstToken], [cost, 2.5]]);
  let finishPatch: (() => void) | undefined;
  let holdPatch = false;
  let rejectPatch = false;
  let finishList: (() => void) | undefined;
  let holdList = false;
  let rejectList = false;
  let listRequests = 0;
  t.mock.method(globalThis, "fetch", async (input: unknown, init?: RequestInit) => {
    const url = String(input);
    if (init?.method === "OPTIONS" || url === "/api/config/schema") return Response.json({});
    if (url === "/api/config/sections") return Response.json({ sections: [] });
    if (url === "/api/config/list?prefix=goal") {
      listRequests += 1;
      if (rejectList) {
        rejectList = false;
        return Response.json({ code: "fixture_read_failed", message: "Synthetic readback failure" }, { status: 500 });
      }
      const captured = [...values];
      if (holdList) {
        holdList = false;
        await new Promise<void>((resolve) => { finishList = resolve; });
      }
      return Response.json({
        entries: captured.map(([path, value]) => ({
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
    if (outcome === "reject") {
      return Response.json({
        code: "invalid_format",
        message: rejectedSave,
        path: cost,
      }, { status: 400 });
    }
    if (rejectPatch) {
      rejectPatch = false;
      return Response.json({ code: "validation_failed", message: rejectedRetry, path: token }, { status: 400 });
    }
    for (const op of ops) {
      if (op.op !== "comment") {
        const value = op.value;
        values.set(op.path, typeof value === "number" || typeof value === "string" ? value : null);
      }
    }
    const warnings = outcome === "warn"
      ? [{ code: "pre_existing_validation_error", path: "fixture.previous", message: retainedWarning }]
      : [];
    return Response.json({ saved: true, results: ops, warnings });
  });

  const { default: FieldForm } = await jiti.import<typeof import("./FieldForm.tsx")>("./FieldForm.tsx");
  const { default: UnsavedChangesBanner } = await jiti.import<
    typeof import("../layout/UnsavedChangesBanner.tsx")
  >("../layout/UnsavedChangesBanner.tsx");
  const { ConfigDraftProvider, useConfigDraft } = await jiti.import<
    typeof import("../../lib/draftStore.tsx")
  >("../../lib/draftStore.tsx");
  const { listProps } = await jiti.import<typeof import("../../lib/api.ts")>("../../lib/api.ts");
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
    assert.equal(Boolean(control.props.disabled), false);
    control.props.onClick();
    await flush();
  });
  const hasText = (text: string) => tree!.root.findAll((node) =>
    node.children.some((child) => typeof child === "string" && child.includes(text)),
  ).length > 0;
  const edit = (apply: (current: ReturnType<typeof useConfigDraftType>) => void) =>
    act(async () => apply(store));
  const staged = (path: string) => {
    const draft = store.drafts[path];
    return draft?.invalidNumber ? undefined : draft?.value;
  };
  return { show, input, enter, button, click, patches, ref, edit, staged, store: () => store,
    hasText,
    listRequests: () => listRequests,
    list: () => listProps("goal"),
    hold: () => { holdPatch = true; },
    reject: () => { rejectPatch = true; },
    finish: async () => act(async () => {
      assert.ok(finishPatch);
      finishPatch();
      await flush();
    }),
    holdRefresh: () => { holdList = true; },
    rejectRefresh: () => { rejectList = true; },
    finishRefresh: () => act(async () => {
      assert.ok(finishList);
      finishList();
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

test("an invalid draft retains the warning from a completed Save all", async (t) => {
  const f = await fixture(t, 500, "warn");
  await f.show();
  await f.enter(cost, "3");
  await f.click("Save all");
  assert.equal(f.button("Save all"), undefined);
  assert.equal(f.hasText(retainedWarning), true);

  await f.enter(token, "", true);
  assert.equal(f.input(token).props["aria-invalid"], true);
  assert.equal(f.button("Save")?.props.disabled, true);
  assert.equal(f.button("Save all")?.props.disabled, true);
  assert.equal(f.hasText(numberError), true);
  await act(async () => { assert.equal(await f.ref.current?.flushSave(), false); });
  await assert.rejects(f.store().saveAll(), { message: numberError });
  assert.deepEqual(f.patches, [[{ op: "replace", path: cost, value: 3 }]]);
  assert.equal(f.hasText(retainedWarning), true);

  await f.show("away");
  assert.equal(f.button("Save all")?.props.disabled, true);
  assert.equal(f.hasText(retainedWarning), true);
  await f.show();
  assert.equal(f.input(token).props["aria-invalid"], true);

  await f.enter(token, "650");
  assert.equal(f.button("Save all")?.props.disabled, false);
  assert.equal(f.hasText(retainedWarning), false);
  assert.equal(f.hasText(numberError), false);
  await f.click("Save all");
  const completedWrites = [
    [{ op: "replace", path: cost, value: 3 }],
    [{ op: "replace", path: token, value: 650 }],
  ];
  assert.deepEqual(f.patches, completedWrites);
  assert.equal(f.input(token).props.value, "650");
  assert.equal(f.hasText(retainedWarning), true);

  await f.enter(token, "", true);
  await f.enter(token, "650");
  assert.equal(f.button("Save all"), undefined);
  assert.equal(f.hasText(retainedWarning), true);
  await f.enter(token, "", true);
  await f.click("Discard all");
  assert.equal(f.input(token).props.value, "650");
  assert.equal(f.hasText(retainedWarning), false);
  assert.deepEqual(f.patches, completedWrites);
});

for (const [control, input, exact] of [
  ["Save", "9007199254740993", "9007199254740993"],
  ["Save all", "9.223372036854775807e18", "9223372036854775807"],
] as const) {
  test(`${control} submits and reloads the exact large token limit`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(token, input);
    await f.click(control);
    assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: exact }]]);
    await f.show("away");
    await f.show();
    assert.equal(f.input(token).props.value, exact);
  });
}

for (const control of ["Save", "Save all"]) {
  for (const outcome of ["warn", "reject"] as const) {
    test(`an older ${control} keeps its ${outcome === "warn" ? "warning" : "error"} and a later invalid number draft`, async (t) => {
      const f = await fixture(t, 500, outcome);
      await f.show();
      await f.enter(cost, "3");
      f.hold();
      await f.click(control);
      await f.enter(token, "", true);
      await f.finish();
      assert.equal(f.button("Save")?.props.disabled, true);
      assert.equal(f.button("Save all")?.props.disabled, true);
      assert.equal(f.hasText(numberError), true);
      assert.equal(f.hasText(outcome === "warn" ? retainedWarning : rejectedSave), true);
      await assert.rejects(f.store().saveAll(), { message: numberError });
      assert.deepEqual(f.patches, [[{ op: "replace", path: cost, value: 3 }]]);
    });
  }
}

for (const control of ["Save", "Save all"]) {
  test(`a corrected same-path edit made while ${control} is pending remains saveable`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(token, "600");
    f.hold();
    await f.click(control);
    assert.notEqual(f.input(token).props.disabled, true);
    await f.enter(token, "", true);
    await f.enter(token, "650");
    assert.equal(f.staged(token), 650);
    await f.finish();
    assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
    assert.equal(f.staged(token), 650, "the later edit should still be pending");
    assert.equal(f.input(token).props.value, "650");
    await f.show("away");
    await f.show();
    assert.equal(f.input(token).props.value, "650");
    await f.click(control);
    assert.deepEqual(f.patches[1], [{ op: "replace", path: token, value: 650 }]);
  });

  test(`a later edit matching the saved value is reconciled after ${control}`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(token, "600");
    f.hold();
    await f.click(control);
    await f.enter(token, "500");
    await f.enter(token, "600");
    assert.equal(f.staged(token), 600);
    await f.finish();
    assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
    assert.equal(f.store().drafts[token], undefined);
    assert.equal(f.input(token).props.value, "600");
    assert.equal(f.button("Save all"), undefined);
  });

  test(`an edit matching ${control}'s pending readback is cleared only on refresh`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(token, "600");
    f.holdRefresh();
    await f.click(control);
    await f.enter(token, "650");
    await f.enter(token, "600");
    assert.equal(f.staged(token), 600);
    await f.finishRefresh();
    assert.equal(f.store().drafts[token], undefined);
    assert.equal(f.input(token).props.value, "600");
    assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
  });

  test(`a rejected ${control} does not reconcile an edit to the former baseline`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(token, "600");
    f.hold();
    f.reject();
    await f.click(control);
    await f.enter(token, "500");
    const before = f.listRequests();
    await f.finish();
    assert.equal(f.staged(token), 500);
    assert.equal(f.listRequests(), before);
    assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
  });

  test(`a different-path correction remains visible and saveable after ${control} refreshes`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(cost, "3");
    f.hold();
    await f.click(control);
    await f.enter(token, "", true);
    await f.enter(token, "750");
    await f.finish();
    assert.deepEqual(f.patches, [[{ op: "replace", path: cost, value: 3 }]]);
    assert.equal(f.store().drafts[cost], undefined);
    assert.equal(f.input(cost).props.value, "3");
    assert.equal(f.staged(token), 750);
    assert.equal(f.input(token).props.value, "750");
    await f.show("away");
    await f.show();
    assert.equal(f.input(token).props.value, "750");
    await f.click(control);
    assert.deepEqual(f.patches[1], [{ op: "replace", path: token, value: 750 }]);
  });

  test(`a change to the former baseline during ${control} is not treated as a no-op`, async (t) => {
    const f = await fixture(t, 500, "warn");
    await f.show();
    await f.enter(token, "600");
    f.hold();
    f.holdRefresh();
    await f.click(control);
    await f.finish();
    assert.equal(f.hasText(retainedWarning), true, "the committed warning does not wait for readback");
    // The PATCH succeeded but the GET that supplies the new baseline is
    // outstanding. Returning to 500 is a newer write, not a revert to 600.
    await f.enter(token, "500");
    await f.finishRefresh();
    assert.equal(f.input(token).props.value, "500");
    assert.equal(f.staged(token), 500);
    assert.equal(f.hasText(retainedWarning), true, "settling the older snapshot keeps its warning and newer draft");
    assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
    f.hold();
    f.reject();
    await f.click(control);
    assert.equal(f.hasText(retainedWarning), true);
    await f.finish();
    assert.equal(f.hasText(rejectedRetry), true);
    assert.equal(f.hasText(retainedWarning), true);
    assert.equal(f.staged(token), 500);
    assert.deepEqual(f.patches[1], [{ op: "replace", path: token, value: 500 }]);
    await f.click(control);
    assert.deepEqual(f.patches[2], [{ op: "replace", path: token, value: 500 }]);
    assert.equal(f.input(token).props.value, "500");
    assert.equal(f.staged(token), undefined);
  });

  test(`a failed ${control} preserves the newer edit and does not adopt the rejected value`, async (t) => {
    const f = await fixture(t);
    await f.show();
    await f.enter(token, "600");
    f.hold();
    f.reject();
    await f.click(control);
    await f.enter(token, "650");
    await f.finish();
    assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
    assert.equal(f.input(token).props.value, "650");
    assert.equal(f.staged(token), 650);
    await f.click("Discard all");
    assert.equal(f.input(token).props.value, "500");
  });

  test(`blank and zero both become the authoritative visible baseline through ${control}`, async (t) => {
    const f = await fixture(t);
    await f.show();
    for (const [input, value] of [["", null], ["0", 0]] as const) {
      await f.enter(token, input);
      await f.click(control);
      assert.equal(f.input(token).props.value, input);
      await f.enter(token, "", true);
      await f.click("Discard all");
      assert.equal(f.input(token).props.value, input);
      assert.deepEqual(f.patches[f.patches.length - 1], [{ op: "replace", path: token, value }]);
    }
    assert.equal(f.patches.length, 2);
  });
}

test("a different save and a remount cannot clear a path held by an in-flight save", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  f.hold();
  await f.click("Save all");
  await f.enter(token, "500");
  await f.show("scoped");
  assert.equal(f.staged(token), 500);
  await f.enter(cost, "3");
  await f.click("Save");
  assert.deepEqual(f.patches[1], [{ op: "replace", path: cost, value: 3 }]);
  assert.equal(f.staged(token), 500);
  await f.finish();
  assert.equal(f.staged(token), 500);
  await f.show();
  await f.click("Save all");
  assert.deepEqual(f.patches[2], [{ op: "replace", path: token, value: 500 }]);
});

test("revisiting a section reconciles a same-value draft left by an unmounted save", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  f.hold();
  await f.click("Save all");
  await f.enter(token, "500");
  await f.enter(token, "600");
  await f.show("away");
  await f.finish();
  assert.equal(f.staged(token), 600);
  await f.show();
  assert.equal(f.store().drafts[token], undefined);
  assert.equal(f.input(token).props.value, "600");
  assert.equal(f.button("Save all"), undefined);
  assert.equal(f.patches.length, 1);
});

test("reconciling the saved value keeps a comment staged during Save all", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  f.hold();
  await f.click("Save all");
  await f.enter(token, "500");
  await f.enter(token, "600");
  await f.edit((store) => store.setComment(token, "A newer comment."));
  await f.finish();
  assert.equal(f.store().drafts[token], undefined);
  assert.equal(f.store().comments[token]?.text, "A newer comment.");
  await f.click("Save all");
  assert.deepEqual(f.patches[1], [{ op: "comment", path: token, comment: "A newer comment." }]);
});

test("a form remounted before Save all completes cannot refresh from the older coalesced list", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  f.hold();
  await f.click("Save all");
  await f.show("away");
  f.holdRefresh();
  await f.show();
  assert.equal(f.input(token), undefined, "the precommit list is still pending");
  assert.equal(f.listRequests(), 2);
  await f.finish();
  assert.equal(f.listRequests(), 3, "the committed write requires a fresh list");
  assert.equal(f.input(token).props.value, "600");
  await f.finishRefresh();
  assert.equal(f.input(token).props.value, "600", "the older list must not replace the accepted baseline");
  assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
});

test("a refused PATCH still coalesces overlapping property lists", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  f.holdRefresh();
  const first = f.list();
  f.reject();
  await f.click("Save all");
  const second = f.list();
  assert.equal(f.listRequests(), 2, "the unsuccessful write did not break the in-flight list");
  await f.finishRefresh();
  assert.deepEqual(await first, await second);
  assert.equal((await second).entries.find((entry) => entry.path === token)?.value, "500");
});

test("after a successful write with failed readback, Retry restores the baseline without resubmitting", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  f.rejectRefresh();
  await f.click("Save all");
  assert.equal(f.input(token), undefined, "the old value cannot be displayed as saved");
  assert.ok(tree!.root.findAllByProps({ role: "alert" }).some((node) => node.children.includes("[fixture_read_failed] Synthetic readback failure")));
  assert.equal(f.staged(token), undefined);
  await f.click("Retry");
  assert.equal(f.input(token).props.value, "600");
  assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
});

test("scoped Save only acknowledges sent paths, preserving unrelated sections, comments and tombstones", async (t) => {
  const f = await fixture(t);
  await f.show("scoped");
  await f.enter(cost, "3");
  await f.edit((store) => {
    store.setComment(cost, "Only the scoped comment should be submitted.");
    store.setDraft("fixture.other", "1", 1);
    store.stageTombstone(token);
  });
  f.hold();
  await f.click("Save");
  await f.edit((store) => store.setComment(cost, "A newer comment."));
  await f.finish();
  assert.deepEqual(f.patches, [[{
    op: "replace", path: cost, value: 3, comment: "Only the scoped comment should be submitted.",
  }]]);
  assert.equal(f.store().drafts[cost], undefined);
  assert.ok(f.store().comments[cost]);
  assert.equal(f.staged("fixture.other"), 1);
  assert.equal(f.store().tombstones.has(token), true);
  await f.click("Save");
  assert.deepEqual(f.patches[1], [{ op: "replace", path: cost, value: 3, comment: "A newer comment." }]);
});

test("discard after Save all restores the latest saved number in the still-mounted form", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  await f.click("Save all");
  assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 600 }]]);
  await f.enter(token, "", true);
  await f.click("Discard all");
  assert.equal(f.input(token).props.value, "600", "the last accepted value should be displayed");
});

test("the value from before Save all can be deliberately saved again without remounting", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  await f.click("Save all");
  await f.enter(token, "", true);
  await f.enter(token, "500");
  assert.equal(f.staged(token), 500, "500 differs from the saved value 600");
  await f.click("Save all");
  assert.deepEqual(f.patches[1], [{ op: "replace", path: token, value: 500 }]);
});

test("an edit made while the Discard all refresh is pending stays staged and is the only value saved", async (t) => {
  const f = await fixture(t);
  await f.show();
  await f.enter(token, "600");
  f.holdRefresh();
  await f.click("Discard all");
  assert.equal(f.input(token).props.value, "500", "Discard all restores the applied baseline before its refresh lands");
  await f.enter(token, "650");
  await f.finishRefresh();
  assert.equal(f.staged(token), 650);
  assert.equal(f.input(token).props.value, "650");
  await f.click("Save");
  assert.deepEqual(f.patches, [[{ op: "replace", path: token, value: 650 }]]);
});

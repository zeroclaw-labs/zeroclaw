import assert from "node:assert/strict";
import test from "node:test";
import { suggestConfigAlias } from "./configAlias.ts";

test("suggest the first free default alias, including gaps", () => {
  assert.equal(suggestConfigAlias(["default_2"]), "default");
  assert.equal(suggestConfigAlias(["default"]), "default_2");
  assert.equal(suggestConfigAlias(["default_4", "default", "default_2"]), "default_3");
});

test("check default_100 and keep looking when it is taken", () => {
  const aliases = ["default", ...Array.from({ length: 98 }, (_, i) => `default_${i + 2}`)];
  assert.equal(suggestConfigAlias(aliases), "default_100");
  aliases.push("default_100", "default_102");
  assert.equal(suggestConfigAlias(aliases), "default_101");
  aliases.push("default_101");
  assert.equal(suggestConfigAlias(aliases), "default_103");
});

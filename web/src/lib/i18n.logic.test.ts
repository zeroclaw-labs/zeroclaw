import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";
import type { t, tLocale, useLocale } from "./i18n";

// These checks run in the existing dashboard typecheck. Missing mandatory
// English keys must be rejected by every non-optional translation entry point.
type AssertFalse<T extends false> = T;
type Missing = "test.not_a_translation";
export type TranslationKeyContract = [
  AssertFalse<Missing extends Parameters<typeof t>[0] ? true : false>,
  AssertFalse<Missing extends Parameters<typeof tLocale>[0] ? true : false>,
  AssertFalse<Missing extends Parameters<ReturnType<typeof useLocale>["t"]>[0] ? true : false>,
];

test("all defined dashboard translations have a nonempty string value", () => {
  const source = ts.createSourceFile(
    "i18n.ts",
    readFileSync(new URL("./i18n.ts", import.meta.url), "utf8"),
    ts.ScriptTarget.Latest,
    true,
  );
  const dictionary = source.statements
    .filter(ts.isVariableStatement)
    .flatMap((statement) => [...statement.declarationList.declarations])
    .find((declaration) => declaration.name.getText(source) === "translations");
  assert.ok(dictionary?.initializer && ts.isObjectLiteralExpression(dictionary.initializer));
  assert.ok(dictionary.initializer.properties.length > 0);
  for (const locale of dictionary.initializer.properties) {
    assert.ok(ts.isPropertyAssignment(locale) && ts.isObjectLiteralExpression(locale.initializer));
    assert.ok(locale.initializer.properties.length > 0, locale.name.getText(source));
    for (const property of locale.initializer.properties) {
      assert.ok(ts.isPropertyAssignment(property) && ts.isStringLiteralLike(property.initializer));
      const key = property.name.getText(source);
      assert.ok(property.initializer.text.trim(), `${locale.name.getText(source)}:${key}`);
    }
  }
});

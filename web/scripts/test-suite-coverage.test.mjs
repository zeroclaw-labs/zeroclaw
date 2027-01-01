import assert from "node:assert/strict";
import { globSync, readFileSync } from "node:fs";
import test from "node:test";

const { scripts } = JSON.parse(readFileSync("package.json", "utf8"));

// Expand the npm lifecycle and the same file globs used by Node's test runner.
function testFiles(script) {
  return [`pre${script}`, script, `post${script}`].flatMap((name) =>
    (scripts[name] ?? "").split(" && ").flatMap((command) => {
      const nested = /^npm run (\S+)$/.exec(command);
      if (nested) return testFiles(nested[1]);
      return [...command.matchAll(/(?:src\/[^\s"]+\.test\.ts|scripts\/test-canvas-html\.ts)/g)]
        .flatMap(([pattern]) => globSync(pattern));
    }),
  );
}

test("npm test includes each dashboard test file exactly once", () => {
  const expected = [
    ...globSync("src/**/*.test.ts"),
    "scripts/test-canvas-html.ts",
  ].sort();
  assert.deepEqual(testFiles("test").sort(), expected);
});

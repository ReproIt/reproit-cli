// A long test module runs in parts, so that the test runner runs the parts
// at the same time. Each part is a test file of its own (`<module>.partN.
// test.ts`) that picks its part and then imports the module. So each part
// runs in its own process, with its own servers, folders, and ports, as
// each test file does. The module names the tests of each part by a pattern
// of their names, and the last part takes the tests that no pattern names.
// So each test runs in exactly one part, and the suite keeps all its tests.
// A run of the module itself (`node --test test/<module>.ts`) runs all of
// its tests in one process.
import assert from "node:assert/strict";
import { after, test } from "node:test";

let picked: number | undefined;

/** Picks the part that this process runs. A part file calls it before it
 * imports the module. */
export function pickPart(part: number): void {
  assert.ok(Number.isInteger(part) && part >= 1, `part ${part} is not a positive integer`);
  assert.equal(picked, undefined, `part ${picked} is picked already`);
  picked = part;
}

/** `test` of `node:test` for a module in parts. Test names that match
 * `patterns[i]` and no earlier pattern are part i + 1. The other names are
 * part `patterns.length + 1`. It registers only the tests of the picked part,
 * or all tests when no part is picked. */
export function testsInParts(patterns: RegExp[]): typeof test {
  let registered = 0;
  const partOf = (name: string): number => {
    const found = patterns.findIndex((pattern) => pattern.test(name));
    return found < 0 ? patterns.length + 1 : found + 1;
  };
  if (picked !== undefined) {
    const part = picked;
    assert.ok(part <= patterns.length + 1, `part ${part} is past the last part, ${patterns.length + 1}`);
    // A pattern that names no test leaves its part empty, which hides a
    // renamed test from its part.
    after(() => assert.ok(registered > 0, `part ${part} has no test: a pattern names no test`));
  }
  const inPart = ((name: string, ...rest: unknown[]) => {
    if (picked !== undefined && partOf(name) !== picked) return Promise.resolve();
    registered += 1;
    return (test as (name: string, ...rest: unknown[]) => Promise<void>)(name, ...rest);
  }) as typeof test;
  return inPart;
}

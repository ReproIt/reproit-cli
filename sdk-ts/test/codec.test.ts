import assert from "node:assert/strict";
import { test } from "node:test";

import { decodeValue, encodeValue } from "../src/hooks/pg.ts";
import { appFrame } from "../src/mode.ts";

void test("values with dates, bytes, and big integers round-trip", () => {
  const value = { at: new Date("2026-01-02T03:04:05.000Z"), data: Buffer.from("hi"), big: 12n, list: [1, null] };
  const decoded = decodeValue(JSON.parse(JSON.stringify(encodeValue(value)))) as typeof value;
  assert.equal(decoded.at.toISOString(), value.at.toISOString());
  assert.equal(decoded.data.toString(), "hi");
  assert.equal(decoded.big, 12n);
  assert.deepEqual(decoded.list, [1, null]);
});

void test("the app frame skips dependencies and runtime frames", () => {
  const stack = [
    "Error: x",
    "    at inner (node:internal/process/task_queues:10:5)",
    "    at lib (/srv/app/node_modules/lib/index.js:1:1)",
    "    at handler (file:///srv/app/src/routes.ts:42:7)",
  ].join("\n");
  assert.equal(appFrame(stack), "/srv/app/src/routes.ts:42");
});

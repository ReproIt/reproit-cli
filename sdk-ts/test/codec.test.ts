import assert from "node:assert/strict";
import { test } from "node:test";

import { cryptoDigest, native } from "../src/engine.ts";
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

void test("result dates are stored as milliseconds, parameter dates keep their form", () => {
  const at = new Date("2026-01-02T03:04:05.006Z");
  assert.deepEqual(encodeValue([at], true), [{ $date_ms: at.getTime() }]);
  // A parameter is part of the call key, so recordings keep matching.
  assert.deepEqual(encodeValue([at]), [{ $date: "2026-01-02T03:04:05.006Z" }]);
  assert.equal((decodeValue({ $date_ms: at.getTime() }) as Date).getTime(), at.getTime());
  const legacy = decodeValue({ $date: "2026-01-02T03:04:05.006Z" }) as Date;
  assert.equal(legacy.getTime(), at.getTime());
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

void test("the crypto digest matches the engine's for plain values and masks", () => {
  const mask = `redacted-${"0123456789abcdef".repeat(2)}`;
  for (const input of ["hunter22", "", mask, `${mask}@redacted.invalid`, `postgres://${mask}.invalid`]) {
    assert.equal(cryptoDigest(input), native.cryptoDigest(Buffer.from(input)), input);
  }
});

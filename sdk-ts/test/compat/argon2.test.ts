// argon2 hash and verify are recorded and replayed (decision 33).
import assert from "node:assert/strict";
import { test } from "node:test";

import { recordThenCheck } from "./record.ts";

void test("argon2: record, then replay a hash and a verify", async () => {
  const capture = await recordThenCheck("hash.ts", ["argon2"], "/hash", { args: ["argon2"] });
  for (const op of ["argon2_hash", "argon2_verify"]) assert.ok(capture.includes(`"op":"${op}"`), `no ${op} call`);
});

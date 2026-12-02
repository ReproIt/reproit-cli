// bcrypt hash and verify are recorded and replayed (decision 33).
import assert from "node:assert/strict";
import { test } from "node:test";

import { recordThenCheck } from "./record.ts";

void test("bcrypt: record, then replay a hash and a verify", async () => {
  const capture = await recordThenCheck("hash.ts", ["bcrypt"], "/hash", { args: ["bcrypt"] });
  for (const op of ["bcrypt_hash", "bcrypt_verify"]) assert.ok(capture.includes(`"op":"${op}"`), `no ${op} call`);
});

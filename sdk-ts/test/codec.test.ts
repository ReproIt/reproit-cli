import assert from "node:assert/strict";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { cryptoDigest, native } from "../src/engine.ts";
import { decodeValue, encodeValue } from "../src/hooks/pg.ts";
import { appFrame, calledByRuntime } from "../src/mode.ts";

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
  // Absolute paths of this platform. On Windows a stack holds C:\ paths and
  // file:///C:/ URLs, and Node.js rejects a POSIX file URL there.
  const library = resolve("/srv/app/node_modules/lib/index.js");
  const handler = resolve("/srv/app/src/routes.ts");
  const stack = [
    "Error: x",
    "    at inner (node:internal/process/task_queues:10:5)",
    `    at lib (${library}:1:1)`,
    `    at handler (${pathToFileURL(handler).href}:42:7)`,
  ].join("\n");
  assert.equal(appFrame(stack), `${handler.replaceAll("\\", "/")}:42`);
});

// `reproit debug` runs the app on a terminal, where Node.js reads FORCE_COLOR
// when it prints. That read is the runtime's, so it never diverges. A read
// from the app or a library is the app's.
void test("an env read is the runtime's only when Node.js itself made it", () => {
  const hook = pathToFileURL(join(dirname(fileURLToPath(import.meta.url)), "..", "src", "hooks", "env.ts")).href;
  const app = pathToFileURL(resolve("/srv/app/src/server.ts")).href;
  const library = resolve("/srv/app/node_modules/lib/index.js");
  const stack = (caller: string): string => ["Error", `    at read (${hook}:20:5)`, `    at Object.get (${hook}:40:9)`, caller].join("\n");
  assert.equal(calledByRuntime(stack("    at getColorDepth (node:internal/tty:98:3)")), true);
  assert.equal(calledByRuntime(stack(`    at handler (${app}:12:7)`)), false);
  assert.equal(calledByRuntime(stack(`    at load (${library}:3:1)`)), false);
  assert.equal(calledByRuntime(undefined), false);
});

void test("the crypto digest matches the engine's for plain values and masks", () => {
  const mask = `redacted-${"0123456789abcdef".repeat(2)}`;
  const bcrypt = `$2b$04$redacted${"0".repeat(13)}.${"a".repeat(30)}.`;
  const argon2 = `$argon2id$v=19$m=19456,t=2,p=1$redacted${"A".repeat(14)}$${"B".repeat(43)}`;
  const hashes = [bcrypt, argon2, bcrypt.replace("redacted", "redactex"), argon2.replace("$redacted", "$redactex")];
  for (const input of ["hunter22", "", mask, `${mask}@redacted.invalid`, `postgres://${mask}.invalid`, ...hashes]) {
    assert.equal(cryptoDigest(input), native.cryptoDigest(Buffer.from(input)), input);
  }
  for (const input of [bcrypt, argon2]) assert.equal(cryptoDigest(input), input);
});

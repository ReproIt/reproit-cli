import assert from "node:assert/strict";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { cryptoDigest, native } from "../src/engine.ts";
import { decodeValue, encodeValue } from "../src/hooks/pg.ts";
import { appPlace, calledByRuntime, seededFromEnv } from "../src/mode.ts";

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

// Regression (decision 249): `BigInt` threw on a masked `$bigint`.
void test("a masked big integer comes back as its mask", () => {
  const mask = "redacted-0123456789abcdef0123456789abcdef";
  assert.equal(decodeValue({ $bigint: mask }), mask);
  assert.equal(decodeValue({ $bigint: "-4111111111111111" }), -4111111111111111n);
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
  assert.equal(appPlace(stack).frame, `${handler.replaceAll("\\", "/")}:42`);
});

// Decision 339: a capture from any system names an app file by one path,
// relative to the project root, so a replay on another system compares it.
void test("the app frame is the same project path on Linux, macOS, and Windows", () => {
  const at = (file: string): string => ["Error: x", `    at handler (${file}:3:5)`].join("\n");
  const forms: [string, string][] = [
    ["/srv/proj", "/srv/proj/src/a.ts"],
    ["/private/var/proj", "/private/var/proj/src/a.ts"],
    ["C:\\proj", "C:\\proj\\src\\a.ts"],
    // A Windows working directory can name the drive in another case than the stack.
    ["c:\\proj", "C:\\proj\\src\\a.ts"],
  ];
  for (const [root, file] of forms) assert.equal(appPlace(at(file), root).frame, "src/a.ts:3", root);
  // A file outside the project keeps its whole path, with `/`.
  assert.equal(appPlace(at("D:\\lib\\b.js"), "C:\\proj").frame, "D:/lib/b.js:3");
});

// Trial 10: one bug split into `server.js:93` and `:94` after an unrelated
// edit above it. The engine keys a group by the file and the function, not
// the line (decision 178), so the SDK must give the same function.
void test("a moved line keeps the function of the app frame", () => {
  const server = resolve("/srv/app/server.js");
  const at = (frame: string): string => ["Error: x", "    at next (node:internal/x:1:1)", frame].join("\n");
  const before = appPlace(at(`    at async createOrder (${server}:93:11)`));
  const moved = appPlace(at(`    at createOrder [as handle] (${pathToFileURL(server).href}:94:11)`));
  assert.equal(before.function, "createOrder");
  assert.equal(moved.function, before.function);
  assert.notEqual(moved.frame, before.frame);
  assert.equal(appPlace(at(`    at OrderService.create (${server}:5:1)`)).function, "OrderService.create");
  // An anonymous handler has no name, so its group is the file.
  assert.deepEqual(appPlace(at(`    at ${server}:7:3`)), { frame: `${server.replaceAll("\\", "/")}:7` });
  const long = appPlace(at(`    at ${"f".repeat(500)} (${server}:1:1)`));
  assert.equal(long.function?.length, 200);
});

// `reproit <id> --debugger` runs the app on a terminal, where Node.js reads FORCE_COLOR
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
  for (const input of ["hunter22", "", mask, `${mask}@redacted.invalid`, `postgres://${mask}.invalid`, `postgres://redacted:redacted@${mask}.invalid:1/redacted`, `redis://redacted:redacted@${mask}.invalid:1/0`, ...hashes]) {
    assert.equal(cryptoDigest(input), native.cryptoDigest(Buffer.from(input)), input);
  }
  for (const input of [bcrypt, argon2]) assert.equal(cryptoDigest(input), input);
});

void test("seeded replay takes each store that the capture used", () => {
  const pg = { sqlSystem: "postgres", database: "app" };
  assert.deepEqual(seededFromEnv({ REPROIT_SEEDED_STORES: "postgres,redis", REPROIT_SEEDED_DATABASE: "app" }),
    { sql: pg, redis: true, mongodb: false });
  assert.deepEqual(seededFromEnv({ REPROIT_SEEDED_STORES: "redis,mysql", REPROIT_SEEDED_DATABASE: "app" }),
    { sql: { sqlSystem: "mysql", database: "app" }, redis: true, mongodb: false });
  assert.equal(seededFromEnv({}), null);
  // A SQL store needs its database, and the database needs a SQL store.
  assert.equal(seededFromEnv({ REPROIT_SEEDED_STORES: "redis", REPROIT_SEEDED_DATABASE: "app" }), null);
  assert.equal(seededFromEnv({ REPROIT_SEEDED_STORES: "postgres,mysql", REPROIT_SEEDED_DATABASE: "app" }), null);
  assert.equal(seededFromEnv({ REPROIT_SEEDED_STORES: "postgres" }), null);
  // An unknown store is a CLI fault: nothing is seeded.
  assert.equal(seededFromEnv({ REPROIT_SEEDED_STORES: "redis,sqlite" }), null);
});

// Decision 338: the app gets the names of the stores and never a path. A
// path variable of the old relays seeds nothing.
void test("seeded replay needs no variable of a store that the capture did not use", () => {
  assert.deepEqual(seededFromEnv({ REPROIT_SEEDED_STORES: "postgres", REPROIT_SEEDED_DATABASE: "app" }),
    { sql: { sqlSystem: "postgres", database: "app" }, redis: false, mongodb: false });
  assert.deepEqual(seededFromEnv({ REPROIT_SEEDED_STORES: "redis" }), { sql: null, redis: true, mongodb: false });
  assert.deepEqual(seededFromEnv({ REPROIT_SEEDED_STORES: "mongodb" }), { sql: null, redis: false, mongodb: true });
  // Trial 47: an Express app with MongoDB and Redis and no SQL store.
  assert.deepEqual(seededFromEnv({ REPROIT_SEEDED_STORES: "mongodb,redis" }), { sql: null, redis: true, mongodb: true });
  assert.equal(seededFromEnv({ REPROIT_SEEDED_REDIS: "/r/redis.sock" }), null);
});

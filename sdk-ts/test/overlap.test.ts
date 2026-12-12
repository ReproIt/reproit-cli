// A capture waits for the operations that overlapped its target. In an outside
// trial the order that took the last unit ended after the failing order, so
// the prefix missed it and seeded replay gave a false `fixed`. Drives the
// buffer with the real engine in record mode. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { mock, test } from "node:test";

import { localConfig, readCapture } from "./keys.ts";
import { tempDir } from "./project.ts";

import type { Finished } from "../src/buffer.ts";

interface Captured {
  prefix: { id: string; span: { start_us: number; end_us: number } }[];
  target: { id: string; span: { start_us: number; end_us: number } };
}

const dir = tempDir("reproit-overlap-");
process.chdir(dir);
writeFileSync(join(dir, "reproit.toml"), localConfig);
process.env.REPROIT_MODE = "record";
// Before the SDK loads, so its saved real `setTimeout` is the mock.
mock.timers.enable({ apis: ["setTimeout"] });
const { native } = await import("../src/engine.ts");
const { finish, opened } = await import("../src/buffer.ts");
assert.equal(native.init("abcdef0", "0.1.0"), "record");
const waitMs = (JSON.parse(native.limits()) as { capture_wait_ms: number }).capture_wait_ms;

function operation(id: string, name: string, span: [number, number], status = 201): Finished {
  const body = { raw: "", content_type: null };
  const input = { method: "POST", path: "/orders", headers: [], body };
  return {
    id,
    name,
    parent: null,
    input: id === "startup" ? { kind: "startup", input: {} } : { kind: "http", input },
    effects: [],
    outcome: { status, headers: [], body, error: null },
    incomplete: null,
    span: { start_us: span[0], end_us: span[1] },
    request: Buffer.alloc(0),
    response: Buffer.alloc(0),
  };
}

const seen = new Set<string>();

// The sink writes `<id>.partial` and then renames it to `<id>.json`, so only a
// `.json` file is a whole capture. A slow machine shows the partial file.
const isFailure = (file: string): boolean => file.startsWith("f-") && file.endsWith(".json");

/** The next failure capture, while the real event loop runs. */
async function nextFailure(): Promise<Captured> {
  const captures = join(dir, ".reproit", "captures");
  for (let attempt = 0; attempt < 300; attempt += 1) {
    const files = existsSync(captures) ? readdirSync(captures) : [];
    const found = files.find((file) => isFailure(file) && !seen.has(file));
    if (found) {
      seen.add(found);
      return JSON.parse(await readCapture(join(captures, found))) as Captured;
    }
    await new Promise((resolve) => setImmediate(resolve));
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10);
  }
  throw new Error(`no new failure capture in ${captures}`);
}

function failures(): number {
  const captures = join(dir, ".reproit", "captures");
  return existsSync(captures) ? readdirSync(captures).filter(isFailure).length : 0;
}

finish(operation("startup", "startup", [0, 1]));

void test("an operation that overlapped the target and ended after it is in the prefix", async () => {
  opened();
  opened();
  finish(operation("target", "POST /orders", [10, 20], 500));
  // It starts after the target ended, so it does not belong.
  opened();
  finish(operation("later", "GET /items", [25, 30]));
  finish(operation("other", "POST /orders other", [5, 40]));
  const capture = await nextFailure();
  assert.deepEqual(
    capture.prefix.map((op) => op.id),
    ["other"],
  );
  const [other] = capture.prefix;
  assert.ok(other && other.span.start_us <= capture.target.span.start_us);
  assert.ok(other.span.end_us > capture.target.span.end_us);
});

void test("the wait ends at its time limit, and a later end stays out", async () => {
  opened();
  opened();
  finish(operation("slow-target", "POST /slow", [100, 110], 500));
  const before = failures();
  mock.timers.tick(waitMs - 1);
  for (let turn = 0; turn < 20; turn += 1) await new Promise((resolve) => setImmediate(resolve));
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 100);
  assert.equal(failures(), before, "still waiting just before the limit");
  mock.timers.tick(1);
  // Beyond the limit: the open operation ends too late to join.
  finish(operation("stuck", "POST /stuck", [90, 200]));
  const capture = await nextFailure();
  assert.equal(capture.target.id, "slow-target");
  assert.ok(!capture.prefix.some((op) => op.id === "stuck"), JSON.stringify(capture.prefix));
});

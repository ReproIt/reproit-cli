import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { native } from "../src/engine.ts";
import { JournalWriter } from "../src/journal.ts";
import { readJournal } from "./keys.ts";

const here = dirname(fileURLToPath(import.meta.url));

/** A writer over a test buffer of `bytes`. Each drain reads the published
 * frames as the engine does (native/src/staging.rs) into `drains`, and its
 * `now` into `nows`. Each direct record goes to `direct`. */
function stubbed(bytes = 1 << 12): { writer: JournalWriter; drains: string[][]; nows: boolean[]; direct: string[]; restore: () => void } {
  const buffer = new ArrayBuffer(bytes);
  const end = new Int32Array(buffer, 0, 1);
  Atomics.store(end, 0, 8);
  const view = Buffer.from(buffer);
  const drains: string[][] = [];
  const nows: boolean[] = [];
  const direct: string[] = [];
  const real = ["journalDrain", "journalRecord"].map((name) => [name, Object.getOwnPropertyDescriptor(native, name)] as const);
  native.journalDrain = (now: boolean) => {
    nows.push(now);
    const records: string[] = [];
    for (let at = 8; at < Atomics.load(end, 0); ) {
      const length = view.readUInt32LE(at + 1);
      records.push(`${view[at]}:${view.toString("utf8", at + 5, at + 5 + length)}`);
      at += 5 + length;
    }
    drains.push(records);
    Atomics.store(end, 0, 8);
  };
  native.journalRecord = (json: string, how: number) => void direct.push(`${how}:${json}`);
  const restore = (): void => {
    for (const [name, descriptor] of real) if (descriptor) Object.defineProperty(native, name, descriptor);
  };
  return { writer: new JournalWriter(buffer), drains, nows, direct, restore };
}

const turn = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

void test("the records of one turn are drained in one call, in order, with their redaction", async () => {
  const { writer, drains, nows, restore } = stubbed();
  try {
    writer.append({ t: "begin" }, '{"t":"begin","name":"caf\u00e9 é"}');
    writer.append({ t: "effect", call: { kind: "env" } }, '{"t":"effect"}');
    writer.append({ t: "end", error: null }, '{"t":"end"}');
    assert.equal(drains.length, 0);
    await turn();
    assert.deepEqual(drains, [['1:{"t":"begin","name":"caf\u00e9 é"}', '2:{"t":"effect"}', '0:{"t":"end"}']]);
    // The next turn starts at the front of the buffer.
    writer.appendPlain("x");
    await turn();
    assert.deepEqual(drains[1], ["0:x"]);
    // A turn hands the records to the journal thread: the event loop does not
    // wait for their redaction and seal (decision 258).
    assert.deepEqual(nows, [false, false]);
  } finally {
    restore();
  }
});

void test("a fatal record is drained at once, after the records staged before it", () => {
  const { writer, drains, nows, restore } = stubbed();
  try {
    writer.append({ t: "begin" }, "1");
    writer.append({ t: "fatal" }, "2");
    assert.deepEqual(drains, [["1:1", "1:2"]]);
    // The process may end next: the records are in the journal on return.
    assert.deepEqual(nows, [true]);
  } finally {
    restore();
  }
});

void test("a full buffer is drained at once, and a record larger than it goes direct, in order", () => {
  const { writer, drains, direct, restore } = stubbed(48);
  try {
    // A record of 4 units reserves 5 + 3 * 4 = 17 bytes and uses 9. After
    // three, 8 + 27 + 17 > 48.
    for (let n = 0; n < 3; n += 1) writer.appendPlain("abcd");
    assert.equal(drains.length, 0);
    writer.appendPlain("efgh");
    assert.deepEqual(drains, [["0:abcd", "0:abcd", "0:abcd"]]);
    writer.appendPlain("y".repeat(20));
    assert.deepEqual(drains[1], ["0:efgh"]);
    assert.deepEqual(direct, [`0:${"y".repeat(20)}`]);
  } finally {
    restore();
  }
});

void test("with no staging buffer each record goes to the engine in its own call", () => {
  const real = Object.getOwnPropertyDescriptor(native, "journalRecord");
  const direct: string[] = [];
  native.journalRecord = (json: string, how: number) => void direct.push(`${how}:${json}`);
  try {
    const writer = new JournalWriter(null);
    writer.appendPlain("a");
    writer.append({ t: "fatal" }, "b");
    assert.deepEqual(direct, ["0:a", "1:b"]);
  } finally {
    if (real) Object.defineProperty(native, "journalRecord", real);
  }
});

// Needs `npm run build:native`.
void test("an exit writes the queued records, and a secret in them is masked on disk", () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-exit-"));
  const secret = "exit-secret-4f5e6d7c";
  try {
    const env = {
      ...process.env,
      EXIT_SECRET: secret,
      REPROIT_REVISION: "abcdef0",
      REPROIT_MODE: "record",
      REPROIT_CONFIG: join(dir, "reproit.toml"),
      REPROIT_JOURNAL_DIR: join(dir, "journal"),
    };
    const run = spawnSync(process.execPath, [join(here, "fixtures", "exit.ts")], { cwd: join(here, ".."), env, timeout: 30_000 });
    assert.equal(run.status, 0, run.stderr.toString());
    const name = readdirSync(join(dir, "journal")).find((file) => file.endsWith(".journal"));
    assert.ok(name, "the journal is kept: startup did not end");
    const records = readJournal(readFileSync(join(dir, "journal", name))).join("\n");
    assert.ok(records.includes('"name":"EXIT_SECRET"'), records);
    assert.ok(!records.includes(secret), records);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

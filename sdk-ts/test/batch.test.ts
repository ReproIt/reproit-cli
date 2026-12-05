import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { native } from "../src/engine.ts";
import { BATCH_CHARS, BATCH_RECORDS, JournalWriter } from "../src/journal.ts";
import { readJournal } from "./keys.ts";

const here = dirname(fileURLToPath(import.meta.url));

/** A writer whose batches go to `calls` instead of the engine. */
function stubbed(): { writer: JournalWriter; calls: string[][]; restore: () => void } {
  const calls: string[][] = [];
  const real = Object.getOwnPropertyDescriptor(native, "journalRecords");
  native.journalRecords = (jsons: string[]) => void calls.push(jsons);
  return { writer: new JournalWriter(), calls, restore: () => real && Object.defineProperty(native, "journalRecords", real) };
}

const turn = (): Promise<void> => new Promise((resolve) => setImmediate(resolve));

void test("the records of one turn go to the engine in one call, in order", async () => {
  const { writer, calls, restore } = stubbed();
  try {
    for (const t of ["begin", "effect", "end"]) writer.append({ t }, `{"t":"${t}"}`);
    assert.equal(calls.length, 0);
    await turn();
    assert.deepEqual(calls, [['{"t":"begin"}', '{"t":"effect"}', '{"t":"end"}']]);
  } finally {
    restore();
  }
});

void test("a fatal record is written at once, after the records queued before it", () => {
  const { writer, calls, restore } = stubbed();
  try {
    writer.append({ t: "begin" }, "1");
    writer.append({ t: "fatal" }, "2");
    assert.deepEqual(calls, [["1", "2"]]);
  } finally {
    restore();
  }
});

void test("a full queue is written at once, at its record and size bounds", () => {
  const { writer, calls, restore } = stubbed();
  try {
    for (let n = 0; n < BATCH_RECORDS - 1; n += 1) writer.appendPlain("x");
    assert.equal(calls.length, 0);
    writer.appendPlain("x");
    assert.equal(calls.length, 1);
    assert.equal(calls[0]?.length, BATCH_RECORDS);
    writer.appendPlain("y".repeat(BATCH_CHARS - 1));
    assert.equal(calls.length, 1);
    writer.appendPlain("z");
    assert.equal(calls.length, 2);
  } finally {
    restore();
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

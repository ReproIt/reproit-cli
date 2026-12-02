import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { JournalWriter } from "../src/journal.ts";

const here = dirname(fileURLToPath(import.meta.url));

// A small journal: 32-byte header, 32-byte startup area, two 24-byte halves.
const layout = { state_at: 8, active_at: 12, lossy_at: 16, header_bytes: 32, startup_bytes: 32, ring_at: 64, half_bytes: 24, clean: 1 };

void test("the journal writer follows the engine layout", () => {
  const memory = Buffer.alloc(112, 0xff);
  const writer = new JournalWriter(memory, layout);
  writer.append('"é"');
  // The JSON, then its byte length, then a zero length after it.
  assert.equal(memory.readUInt32LE(32), 4);
  assert.equal(memory.subarray(36, 40).toString(), '"é"');
  assert.equal(memory.readUInt32LE(40), 0);
  writer.endStartup();
  assert.equal(memory.readUInt32LE(layout.active_at), 0);
  writer.append("[1,2,3,4,5,6,7,8]");
  assert.equal(memory.readUInt32LE(64), 17);
  // The next record does not fit in half 0, so half 1 starts.
  writer.append("[1,2]");
  assert.equal(memory.readUInt32LE(layout.active_at), 1);
  assert.equal(memory.readUInt32LE(88), 5);
  assert.equal(memory.readUInt32LE(layout.lossy_at), 0xffffffff);
  // A record larger than a half is dropped, and the journal is lossy.
  writer.append("x".repeat(40));
  assert.equal(memory.readUInt32LE(layout.lossy_at), 1);
  writer.markClean();
  assert.equal(memory.readUInt32LE(layout.state_at), 1);
});

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function until(what: string, done: () => boolean | Promise<boolean>): Promise<void> {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if (await done()) return;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`timed out: ${what}`);
}

// Disk full: a journal directory that cannot be written gives one warning,
// the app serves on, and the journal is made and used when it returns.
// Needs `npm run build:native`.
void test("a journal that cannot be created at start is used once its directory returns", async () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-disk-"));
  // A regular file where the journal directory should be: creation fails.
  const blocked = join(dir, "blocked");
  writeFileSync(blocked, "");
  const port = await freePort();
  const env = {
    ...process.env,
    PORT: String(port),
    REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record",
    REPROIT_CONFIG: join(dir, "reproit.toml"),
    REPROIT_JOURNAL_DIR: join(blocked, "journal"),
    REPROIT_WANTED_INTERVAL_MS: "200",
  };
  // The SDK patches libraries through the require of the working directory.
  const child = spawn(process.execPath, [join(here, "fixtures", "app.ts")], { cwd: join(here, ".."), env, stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  const lines = (text: string): number => stderr.split("\n").filter((line) => line.includes(text)).length;
  const work = async (): Promise<boolean> => (await fetch(`http://127.0.0.1:${port}/work`).catch(() => null))?.ok ?? false;
  const journal = (): string => {
    const journals = join(blocked, "journal");
    const name = existsSync(journals) ? readdirSync(journals).find((file) => file.endsWith(".journal")) : undefined;
    return name ? readFileSync(join(journals, name)).toString("latin1") : "";
  };
  try {
    await until("the app serves", work);
    // Several retries fail: still one warning.
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    assert.ok(await work());
    assert.equal(lines("reproit: cannot write the journal"), 1, stderr);
    rmSync(blocked);
    await until("the engine makes the journal", () => lines("the journal and the spool resume") === 1);
    await until("the SDK writes the startup operation", () => journal().includes('{"t":"begin","id":"startup"'));
    const ended = (): number => journal().split('{"t":"end","id":"h').length - 1;
    const before = ended();
    assert.ok(await work());
    await until("the request is journaled", () => ended() === before + 1);
    assert.equal(lines("reproit: cannot write"), 1, stderr);
    assert.equal(lines("the journal and the spool resume"), 1, stderr);
  } finally {
    child.kill();
    rmSync(dir, { recursive: true, force: true });
  }
});

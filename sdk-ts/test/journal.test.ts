import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { howToWrite } from "../src/journal.ts";
import { localConfig, readCapture, readJournal } from "./keys.ts";
import { endApp, killApp } from "./project.ts";

const here = dirname(fileURLToPath(import.meta.url));

void test("a record that can hold a secret is redacted, and one with no text is not", () => {
  const effect = (kind: string): { t: string; call: unknown } => ({ t: "effect", call: { kind, call: {} } });
  for (const kind of ["clock", "random", "timer", "spawn"]) assert.equal(howToWrite(effect(kind)), 0, kind);
  assert.equal(howToWrite({ t: "end", error: null }), 0);
  // An HTTP record is scanned (decision 209); privacy.test.ts checks its secrets.
  for (const kind of ["database", "cache", "http"]) assert.equal(howToWrite(effect(kind)), 1, kind);
  for (const t of ["begin", "input", "incomplete", "fatal"]) assert.equal(howToWrite({ t }), 1, t);
  assert.equal(howToWrite({ t: "end", error: { message: "x" } }), 1);
  for (const kind of ["env", "crypto"]) assert.equal(howToWrite(effect(kind)), 2, kind);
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

// Regression (trial 12): a sampled Fastify request wrote its effects and
// its end, but no begin record, so the journal reader dropped them and a
// crash during the request gave no capture. Needs `npm run build:native`.
void test("a Fastify request is journaled from its start, then with its body", async () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-fastify-"));
  const port = await freePort();
  const journals = join(dir, "journal");
  const env = {
    ...process.env,
    PORT: String(port),
    REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record",
    REPROIT_CONFIG: join(dir, "reproit.toml"),
    REPROIT_JOURNAL_DIR: journals,
  };
  const app = join(here, "fixtures", "app.ts");
  const child = spawn(process.execPath, [app, "fastify"], { cwd: join(here, ".."), env, stdio: ["ignore", "ignore", "ignore", "ipc"] });
  type Journaled = { t: string; id: string; name?: string; input?: { input: { body: { raw: string }; headers: unknown[] } } };
  try {
    await until("the app serves", async () => (await fetch(`http://127.0.0.1:${port}/work`).catch(() => null))?.ok ?? false);
    const echo = await fetch(`http://127.0.0.1:${port}/echo`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ item: "pen" }),
    });
    assert.equal(echo.status, 200);
    // The journal of a live app is locked: it is read after the app ends.
    await endApp(child);
    const name = readdirSync(journals).find((file) => file.endsWith(".journal"));
    assert.ok(name, "no journal");
    const records = readJournal(readFileSync(join(journals, name))).map((json) => JSON.parse(json) as Journaled);
    const begin = records.find((r) => r.t === "begin" && r.name === "POST /echo");
    assert.ok(begin, "the request has no begin record");
    const id = begin.id;
    const order = records.filter((r) => r.id === id).map((r) => r.t);
    assert.deepEqual([order[0], order[1], order.at(-1)], ["begin", "input", "end"], order.join(" "));
    const input = records.find((r) => r.t === "input" && r.id === id);
    // The begin record holds the headers, and the body record none (decision 209).
    assert.ok((begin.input?.input.headers.length ?? 0) > 0);
    assert.deepEqual(input?.input?.input.headers, []);
    // The engine stores a parsed body in the record format: raw base64, or JSON.
    const body = input?.input?.input.body as { raw?: string; value?: unknown } | undefined;
    const text = body?.raw ? Buffer.from(body.raw, "base64").toString() : JSON.stringify(body?.value);
    assert.equal(text, '{"item":"pen"}', JSON.stringify(body));
    assert.ok(records.some((r) => r.t === "begin" && r.name === "GET /work"));
  } finally {
    await killApp(child);
    rmSync(dir, { recursive: true, force: true });
  }
});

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
    REPROIT_DISK_RETRY_MS: "200",
  };
  // The SDK patches libraries through the require of the working directory.
  const child = spawn(process.execPath, [join(here, "fixtures", "app.ts")], { cwd: join(here, ".."), env, stdio: ["ignore", "ignore", "pipe", "ipc"] });
  let stderr = "";
  child.stderr?.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  const lines = (text: string): number => stderr.split("\n").filter((line) => line.includes(text)).length;
  const work = async (): Promise<boolean> => (await fetch(`http://127.0.0.1:${port}/work`).catch(() => null))?.ok ?? false;
  try {
    await until("the app serves", work);
    // Several retries fail: still one warning.
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    assert.ok(await work());
    assert.equal(lines("reproit: cannot write the journal"), 1, stderr);
    rmSync(blocked);
    await until("the engine makes the journal", () => lines("the journal and the spool resume") === 1);
    // The journal of a live app is locked, so the test cannot see when the
    // SDK takes it. The SDK looks for it once a second (JOURNAL_POLL_MS in
    // src/mode.ts): after two seconds it writes the startup operation, and
    // then the records of each request.
    await new Promise((resolve) => setTimeout(resolve, 2_000));
    assert.ok(await work());
    await endApp(child);
    const journals = join(blocked, "journal");
    const name = readdirSync(journals).find((file) => file.endsWith(".journal"));
    assert.ok(name, "no journal");
    const journal = readJournal(readFileSync(join(journals, name))).join("\n");
    assert.ok(journal.includes('{"t":"begin","id":"startup"'), "the SDK did not write the startup operation");
    // The requests before were not journaled: the journal did not exist.
    assert.equal(journal.split('{"t":"end","id":"h').length - 1, 1, "the request is not journaled once");
    assert.equal(lines("reproit: cannot write"), 1, stderr);
    assert.equal(lines("the journal and the spool resume"), 1, stderr);
  } finally {
    await killApp(child);
    rmSync(dir, { recursive: true, force: true });
  }
});

// Decision 216: the SDK queues the journal records of an event loop turn
// (decision 209). A memory pressure report must write them first, or the
// capture misses the effects of the turn, and a request that began in it.
// Here the turn that begins GET /grow also makes the pressure, and holds the
// thread while the watch sees it. Needs `npm run build:native`.
void test("a memory pressure report first writes the queued records of the turn", async () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-pressure-"));
  symlinkSync(join(here, "..", "node_modules"), join(dir, "node_modules"), "junction");
  writeFileSync(join(dir, "reproit.toml"), localConfig);
  const group = join(dir, "cgroup");
  mkdirSync(group);
  writeFileSync(join(group, "memory.max"), "1000\n");
  writeFileSync(join(group, "memory.current"), "100\n");
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_MEMORY_CGROUP: group };
  const child = spawn(process.execPath, [join(here, "fixtures", "pressure.ts")], { cwd: dir, env, stdio: "ignore" });
  const grow = new AbortController();
  const captures = join(dir, ".reproit", "captures");
  try {
    await until("the app serves", async () => (await fetch(`http://127.0.0.1:${port}/ready`).catch(() => null))?.ok ?? false);
    // The request never answers: the abort in `finally` ends it.
    fetch(`http://127.0.0.1:${port}/grow`, { signal: grow.signal }).catch(() => undefined);
    type Effect = { kind: string };
    type Target = { id: string; name: string; effects: Effect[]; outcome: { error: { error_type: string } | null } };
    const opened = async (): Promise<Target[]> => {
      const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
      return Promise.all(files.map(async (f) => (JSON.parse(await readCapture(join(captures, f))) as { target: Target }).target));
    };
    const grown = async (): Promise<Target | undefined> => (await opened()).find((t) => t.name === "GET /grow");
    await until("the capture of GET /grow is stored", async () => (await grown()) !== undefined);
    const target = await grown();
    assert.ok(target);
    assert.equal(target.outcome.error?.error_type, "memory_pressure");
    assert.ok(target.effects.some((e) => e.kind === "random"), JSON.stringify(target.effects));
    // The mark follows the records of the turn.
    // The journal of a live app is locked: it is read after the app ends.
    // SIGKILL, the kill that the pressure mark is for, adds no record.
    await killApp(child, "SIGKILL");
    const journals = join(dir, ".reproit", "journal");
    const name = readdirSync(journals).find((file) => file.endsWith(".journal"));
    assert.ok(name, "no journal");
    const records = readJournal(readFileSync(join(journals, name))).map((json) => JSON.parse(json) as { t: string; id: string; call?: Effect });
    const ofGrow = records.filter((r) => r.id === target.id).map((r) => (r.t === "effect" ? `effect ${r.call?.kind}` : r.t));
    assert.deepEqual(ofGrow, ["begin", "effect random", "pressure"]);
  } finally {
    grow.abort();
    await killApp(child);
    // Removes the link, not the SDK's own packages.
    const link = join(dir, "node_modules");
    if (lstatSync(link, { throwIfNoEntry: false })?.isSymbolicLink()) unlinkSync(link);
    rmSync(dir, { recursive: true, force: true });
  }
});

// SIGTERM in record mode: the SDK drains the uploads and the process still
// ends by SIGTERM. An app with its own SIGTERM listener behaves as in off
// mode. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { connect, createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localConfig, sinkKey } from "./keys.ts";

const here = dirname(fileURLToPath(import.meta.url));

interface Ended {
  code: number | null;
  signal: NodeJS.Signals | null;
  stdout: string;
  /** Milliseconds from SIGTERM to exit. */
  elapsed: number;
}

function start(script: string, args: string[], dir: string, env: Record<string, string>): { child: ChildProcess; ready: Promise<void>; output: () => string } {
  const child = spawn(process.execPath, [join(here, "fixtures", script), ...args], {
    cwd: dir,
    env: { ...process.env, REPROIT_REVISION: "abcdef0", REPROIT_JOURNAL_DIR: join(dir, "journal"), ...env },
    // The IPC channel lets a test ask the fixture app for a clean exit.
    stdio: ["ignore", "pipe", "inherit", "ipc"],
  });
  let stdout = "";
  const ready = new Promise<void>((resolve) => {
    child.stdout?.on("data", (chunk: Buffer) => {
      stdout += chunk.toString();
      if (stdout.includes("ready")) resolve();
    });
  });
  return { child, ready, output: () => stdout };
}

async function terminate(child: ChildProcess, output: () => string, stop = (): unknown => child.kill("SIGTERM")): Promise<Ended> {
  const started = performance.now();
  const ended = new Promise<Ended>((resolve) => {
    child.on("exit", (code, signal) => resolve({ code, signal, stdout: output(), elapsed: performance.now() - started }));
  });
  stop();
  return ended;
}

async function idleRun(mode: string, args: string[]): Promise<Ended> {
  const dir = mkdtempSync(join(tmpdir(), "reproit-shutdown-"));
  try {
    const { child, ready, output } = start("idle.ts", args, dir, { REPROIT_MODE: mode });
    await ready;
    return await terminate(child, output);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

void test("without an app listener, the process still ends by SIGTERM", async () => {
  for (const mode of ["off", "record"]) {
    const ended = await idleRun(mode, []);
    assert.deepEqual([ended.code, ended.signal], [null, "SIGTERM"], mode);
    console.log(`${mode}: ended by SIGTERM in ${ended.elapsed.toFixed(0)} ms`);
  }
});

void test("an app SIGTERM listener behaves the same as in off mode", async () => {
  const off = await idleRun("off", ["handler"]);
  const record = await idleRun("record", ["handler"]);
  // On Windows, kill("SIGTERM") is TerminateProcess: no listener runs, in
  // any mode, and Node.js reports the signal it was asked to send.
  const want = process.platform === "win32" ? [null, "SIGTERM", "ready\n"] : [7, null, "ready\napp handler\n"];
  assert.deepEqual([off.code, off.signal, off.stdout], want);
  assert.deepEqual([record.code, record.signal, record.stdout], [off.code, off.signal, off.stdout]);
  console.log(`app listener: off ${off.elapsed.toFixed(0)} ms, record ${record.elapsed.toFixed(0)} ms`);
});

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function listening(port: number): Promise<void> {
  for (let attempt = 0; attempt < 200; attempt += 1) {
    const open = await new Promise<boolean>((resolve) => {
      const socket = connect(port, "127.0.0.1", () => {
        socket.end();
        resolve(true);
      });
      socket.on("error", () => resolve(false));
    });
    if (open) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`nothing listens on ${port}`);
}

function spooled(dir: string): string[] {
  const spool = join(dir, "journal", "spool");
  return existsSync(spool) ? readdirSync(spool).filter((name) => name.endsWith(".capture")) : [];
}

// On Windows, kill("SIGTERM") is TerminateProcess, so the SDK cannot drain
// (decision 66 needs a SIGTERM listener). There the first run ends by a
// clean exit instead, and the exit path spools the queue.
const cleanExit = process.platform === "win32";

void test("SIGTERM (Windows: a clean exit) with a stopped sink spools the queue, and the next start uploads it", async () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-shutdown-"));
  try {
    // Nothing listens on the sink port, so each upload fails at once.
    const sinkPort = await freePort();
    writeFileSync(
      join(dir, "reproit.toml"),
      `[app]\nstart = "node app.ts"\n\n[sink]\nurl = "s3://captures/test"\nendpoint = "http://127.0.0.1:${sinkPort}"\n${sinkKey}`,
    );
    const port = await freePort();
    const env = { REPROIT_MODE: "record", PORT: String(port), FIXTURE_SECRET: "fixture-secret-value", AWS_ACCESS_KEY_ID: "test", AWS_SECRET_ACCESS_KEY: "test" };
    const { child, output } = start("app.ts", ["express"], dir, env);
    await listening(port);
    for (const path of ["/work", "/boom", "/check"]) await fetch(`http://127.0.0.1:${port}${path}`);
    // The captures reach the uploader over a few event-loop turns.
    await new Promise((resolve) => setTimeout(resolve, 200));
    const ended = await terminate(child, output, cleanExit ? () => child.send("exit") : undefined);
    console.log(`stopped sink: ended by ${ended.signal ?? `exit ${ended.code}`} in ${ended.elapsed.toFixed(0)} ms`);
    assert.deepEqual([ended.code, ended.signal], cleanExit ? [0, null] : [null, "SIGTERM"]);
    assert.ok(ended.elapsed < 5_500, `${ended.elapsed} ms`);
    assert.equal(spooled(dir).length, 3);

    // The sink works again: the local store, with only the key in [sink].
    writeFileSync(join(dir, "reproit.toml"), localConfig);
    const nextPort = await freePort();
    const next = start("app.ts", ["express"], dir, { ...env, PORT: String(nextPort) });
    await listening(nextPort);
    for (let attempt = 0; attempt < 100 && spooled(dir).length > 0; attempt += 1) {
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
    await terminate(next.child, next.output);
    assert.equal(spooled(dir).length, 0);
    assert.equal(readdirSync(join(dir, ".reproit", "captures")).length, 3);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// A capture is encoded one operation per event-loop turn, so a failure after
// 40 requests takes more than 40 turns. A SIGTERM in those turns must still
// store it: the drain must not end first (decision 217).
void test("SIGTERM right after a failure still stores its capture", { skip: cleanExit && "Windows has no SIGTERM listener" }, async () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-shutdown-"));
  try {
    writeFileSync(join(dir, "reproit.toml"), localConfig);
    const port = await freePort();
    const { child, output } = start("app.ts", ["express"], dir, { REPROIT_MODE: "record", PORT: String(port) });
    await listening(port);
    for (let index = 0; index < 40; index += 1) await (await fetch(`http://127.0.0.1:${port}/pid`)).text();
    assert.equal((await fetch(`http://127.0.0.1:${port}/boom`)).status, 500);
    const ended = await terminate(child, output);
    assert.deepEqual([ended.code, ended.signal], [null, "SIGTERM"]);
    const captures = join(dir, ".reproit", "captures");
    const names = existsSync(captures) ? readdirSync(captures) : [];
    assert.ok(names.some((name) => name.startsWith("f-")), `no failure capture: ${names.join(" ")}`);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

// `reproit run` with each framework (trial 12). A request that a finished
// operation served is found by `want`. A kill of the app during a request
// gives one crashed capture and one log line. A kill with no request in
// flight gives the line only. Needs `npm run build:native`. Unix only:
// Windows has no SIGKILL that a test can send.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { existsSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { sinkKey } from "./keys.ts";
import { projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", "reproit");
const skip = process.platform === "win32" ? "Windows has no SIGKILL to send" : false;

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

interface Supervised {
  child: ChildProcess;
  base: string;
  /** The PID of the app, the child of the supervisor. */
  app: number;
  stderr: () => string;
  exited: Promise<number | null>;
}

/** Starts the fixture app under `reproit run` and waits until it serves. */
async function supervise(dir: string, framework: string): Promise<Supervised> {
  const port = await freePort();
  const env = {
    ...process.env,
    PORT: String(port),
    REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record",
    REPROIT_JOURNAL_DIR: join(dir, "journal"),
    REPROIT_WANTED_INTERVAL_MS: "200",
  };
  const app = join(dir, "test", "fixtures", "app.ts");
  const args = ["run", "--", process.execPath, app, framework];
  const child = spawn(cli, args, { cwd: dir, env, stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr?.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  const exited = new Promise<number | null>((resolve) => child.once("exit", resolve));
  const base = `http://127.0.0.1:${port}`;
  for (let attempt = 0; attempt < 300 && child.exitCode === null; attempt += 1) {
    const answer = await fetch(`${base}/pid`).catch(() => null);
    if (answer?.ok) {
      const { pid } = (await answer.json()) as { pid: number };
      return { child, base, app: pid, stderr: () => stderr, exited };
    }
    await pause(100);
  }
  child.kill("SIGKILL");
  throw new Error(`the app did not start: ${stderr}`);
}

/** Ends the app and the supervisor after a failed check. On macOS the app
 * outlives a killed supervisor (decision 171) and holds its stderr open. */
function stopAll(run: Supervised): void {
  // A supervisor that ended has reaped the app, and its PID can be reused.
  if (run.child.exitCode !== null || run.child.signalCode !== null) return;
  for (const pid of [run.app, run.child.pid]) {
    try {
      if (pid !== undefined) process.kill(pid, "SIGKILL");
    } catch {
      // It has already ended.
    }
  }
}

function reproit(dir: string, args: string[]): string {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8" });
  assert.equal(result.status, 0, `reproit ${args.join(" ")}: ${result.stderr}`);
  return result.stdout;
}

interface Listed {
  route: string;
  error: string | null;
}

for (const framework of ["express", "fastify"]) {
  void test(`${framework} under reproit run: want, a crash in a request, and an idle crash`, { skip }, async () => {
    assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
    const dir = projectWithApp();
    const start = `node test/fixtures/app.ts ${framework}`;
    writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "${start}"\n\n[sink]\nkind = "dir"\nurl = "store"\n${sinkKey}`);
    const first = await supervise(dir, framework);
    try {
      // `want` answers from the journal of a finished request.
      const requestId = `want-${framework}-1`;
      assert.ok((await fetch(`${first.base}/work`, { headers: { "x-request-id": requestId } })).ok);
      const wanted = JSON.parse(reproit(dir, ["want", requestId, "--wait", "10", "--json"])) as { capture: string | null };
      assert.ok(wanted.capture, `want found no capture: ${first.stderr()}`);

      const body = JSON.stringify({ note: "in flight" });
      const headers = { "content-type": "application/json" };
      void fetch(`${first.base}/hang`, { method: "POST", headers, body }).catch(() => null);
      await pause(500);
      process.kill(first.app, "SIGKILL");
      assert.equal(await first.exited, 137);
      assert.match(first.stderr(), /reproit run: the app ended with SIGKILL: 1 crash capture\n/);
      const listed = JSON.parse(reproit(dir, ["list", "--json"])) as Listed[];
      const crashes = listed.filter((row) => row.route === "POST /hang");
      assert.equal(crashes.length, 1, JSON.stringify(listed));
      assert.match(crashes[0]!.error ?? "", /^crashed:SIGKILL/);
    } finally {
      stopAll(first);
    }

    const idle = await supervise(dir, framework);
    try {
      // The app can end its last /pid request just after the client has the
      // answer, so the kill waits until that request is surely done.
      await pause(300);
      process.kill(idle.app, "SIGKILL");
      assert.equal(await idle.exited, 137);
      const line = "reproit run: the app ended with SIGKILL: no operation was in flight, so there is no crash capture";
      assert.equal(idle.stderr().split("\n").filter((text) => text === line).length, 1, idle.stderr());
    } finally {
      stopAll(idle);
    }
  });
}

// Decision 256 (trial 21): with `[capture] required = true` in reproit.toml,
// a start with capture off fails with one line and exit code 78, so the
// deploy notices. A fault after the start (a full disk, a sink outage, an
// engine panic) never stops the app. Without the request the app runs with
// capture off, as before. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, readdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";

import { redactKey, sinkKey } from "./keys.ts";
import { appPort, refusedPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";

const WAIT_MS = 30_000;
const REQUIRED = "[capture]\nrequired = true\n";
const KEY_FIX =
  "Set it to a random secret of 32 or more bytes, for example from `openssl rand -hex 32`, " +
  "or set REPROIT_REDACT_KEY_FILE to the mask key file of `reproit init`";
const stopped = (reason: string): string =>
  `reproit: [capture] required is set, so the app does not start with capture off: ${reason}. ` +
  "To run without capture, set REPROIT_MODE=off";

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

interface Start {
  sink?: string;
  tail?: string;
  /** Changes to a valid environment. `undefined` removes the variable. */
  env?: Record<string, string | undefined>;
  /** A regular file stands where the journal directory should be, so the
   * journal cannot be made (a full disk). */
  blocked?: boolean;
}

interface App {
  child: ChildProcess;
  /** The port, once the app listens. A start that fails never listens. */
  port: () => Promise<number>;
  dir: string;
  stderr: () => string;
}

/** Starts the fixture app with `[sink]` lines `sink` and then `tail` in its
 * reproit.toml. The default is a valid start that asks for capture. */
function start({ sink = sinkKey, tail = REQUIRED, env = {}, blocked = false }: Start): App {
  const dir = projectWithApp([], "linked");
  if (blocked) writeFileSync(join(dir, "blocked"), "");
  const journal = blocked ? join("blocked", "journal") : "journal";
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node app.ts"\n\n[sink]\n${sink}\n${tail}`);
  const listen = appPort(dir);
  const all: NodeJS.ProcessEnv = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0",
    REPROIT_REDACT_KEY: redactKey, REPROIT_JOURNAL_DIR: join(dir, journal), REPROIT_DISK_RETRY_MS: "200",
    AWS_ACCESS_KEY_ID: "test", AWS_SECRET_ACCESS_KEY: "test", AWS_REGION: "us-east-1" };
  for (const name of ["REPROIT_MODE", "REPROIT_FAULT", "REPROIT_PRIVATE_KEY", "REPROIT_CONFIG"]) delete all[name];
  for (const [name, value] of Object.entries(env)) {
    if (value === undefined) delete all[name];
    else all[name] = value;
  }
  const app = join(dir, "test", "fixtures", "app.ts");
  const child = spawn(process.execPath, [app], { cwd: dir, env: all, stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr?.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  let port: Promise<number> | undefined;
  return { child, port: () => (port ??= listen.port(child)), dir, stderr: () => stderr };
}

/** The exit code, when the app ends within WAIT_MS. */
async function exitCode(app: App): Promise<number | null> {
  if (app.child.exitCode === null) {
    const ended = new Promise((resolve) => app.child.once("exit", resolve));
    await Promise.race([ended, pause(WAIT_MS)]);
  }
  if (app.child.exitCode === null) await killApp(app.child);
  return app.child.exitCode;
}

/** The status of a GET and its body, once the app answers. */
async function get(app: App, path: string): Promise<[number, string]> {
  const port = await app.port().catch((error: unknown) => {
    throw new Error(`${String(error)}: ${app.stderr()}`);
  });
  const deadline = performance.now() + WAIT_MS;
  for (;;) {
    const response = await fetch(`http://127.0.0.1:${port}${path}`).catch(() => null);
    if (response) return [response.status, await response.text()];
    if (performance.now() > deadline || app.child.exitCode !== null) {
      throw new Error(`the app did not answer: ${app.stderr()}`);
    }
    await pause(100);
  }
}

async function capturing(app: App): Promise<boolean> {
  return (JSON.parse((await get(app, "/health"))[1]) as { capturing: boolean }).capturing;
}

async function failsWith(options: Start, line: string | RegExp): Promise<void> {
  const app = start(options);
  assert.equal(await exitCode(app), 78, app.stderr());
  const lines = app.stderr().trimEnd().split("\n");
  assert.equal(lines.length, 1, app.stderr());
  if (typeof line === "string") assert.equal(lines[0], line);
  else assert.match(lines[0] ?? "", line);
}

void test("capture required fails the start of each invalid config with one line", async () => {
  const key = (problem: string): string => stopped(`REPROIT_REDACT_KEY ${problem}. ${KEY_FIX}`);
  await failsWith({ env: { REPROIT_REDACT_KEY: undefined } }, key("is not set"));
  await failsWith({ env: { REPROIT_REDACT_KEY: "" } }, key("is empty"));
  await failsWith({ env: { REPROIT_REDACT_KEY: "k".repeat(31) } }, key("has 31 bytes, below 32"));
  await failsWith({ sink: "" }, stopped("[sink] public_key is not set in reproit.toml"));
  await failsWith({ env: { REPROIT_MODE: "recrod" } }, stopped('REPROIT_MODE is "recrod", not record, replay, or off'));
  const prefix = /^reproit: \[capture\] required is set, so the app does not start with capture off: /;
  await failsWith({ sink: 'public_key = "age1nope"\n' }, prefix);
  // No REPROIT_REVISION, no .reproit-revision, and no git repository.
  await failsWith({ env: { REPROIT_REVISION: undefined } }, prefix);
});

void test("capture required allows an explicit REPROIT_MODE=off", async () => {
  const app = start({ env: { REPROIT_MODE: "off", REPROIT_REDACT_KEY: undefined } });
  try {
    assert.equal((await get(app, "/work"))[0], 200);
  } finally {
    await killApp(app.child);
  }
  assert.equal(app.stderr(), "");
});

void test("capture required starts and captures with a valid config", async () => {
  const app = start({});
  try {
    assert.equal(await capturing(app), true);
    assert.equal((await get(app, "/boom"))[0], 500);
    const captures = join(app.dir, ".reproit", "captures");
    const deadline = performance.now() + WAIT_MS;
    while (!existsSync(captures) || !readdirSync(captures).some((name) => name.endsWith(".json"))) {
      if (performance.now() > deadline) throw new Error(`no capture: ${app.stderr()}`);
      await pause(100);
    }
  } finally {
    await killApp(app.child);
  }
});

void test("capture required never stops the app after the start", async () => {
  // A full disk (a file where the journal directory should be) and a sink
  // that does not answer.
  const closed = await refusedPort();
  const sink = `url = "s3://caps/p"\nendpoint = "http://127.0.0.1:${closed.port}"\n${sinkKey}`;
  const down = start({ sink, blocked: true });
  // An engine panic at the end of each request.
  const fault = start({ env: { REPROIT_FAULT: "end" } });
  try {
    for (const app of [down, fault]) {
      for (let round = 0; round < 3; round += 1) {
        assert.equal((await get(app, "/work"))[0], 200, app.stderr());
        assert.equal((await get(app, "/boom"))[0], 500, app.stderr());
      }
      assert.equal(app.child.exitCode, null);
    }
  } finally {
    await killApp(down.child);
    await killApp(fault.child);
    await closed.close();
  }
});

void test("without the request capture off still runs, with one line", async () => {
  const app = start({ tail: "", env: { REPROIT_REDACT_KEY: undefined } });
  try {
    assert.equal(await capturing(app), false);
    assert.equal((await get(app, "/work"))[0], 200);
  } finally {
    await killApp(app.child);
  }
  const line = `reproit: record mode is off: REPROIT_REDACT_KEY is not set. ${KEY_FIX}`;
  assert.deepEqual(app.stderr().trimEnd().split("\n"), [line]);
});

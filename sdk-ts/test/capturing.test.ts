// Decision 242 (trial 20): `reproit.capturing()` tells a health endpoint
// whether this process makes captures now. Each state runs the fixture app
// and reads its `/health` route. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { chmodSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";

import { localConfig, redactKey, sinkKey } from "./keys.ts";
import { appPort, refusedPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";

const WAIT_MS = 30_000;

/** The `capturing` value of `/health`, once the app answers. The route never fails. */
async function capturing(port: number): Promise<boolean> {
  const deadline = performance.now() + WAIT_MS;
  for (;;) {
    const response = await fetch(`http://127.0.0.1:${port}/health`).catch(() => null);
    if (response) {
      assert.equal(response.status, 200);
      return ((await response.json()) as { capturing: boolean }).capturing;
    }
    if (performance.now() > deadline) throw new Error("the app did not answer");
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

/** Runs the fixture app with `config` as reproit.toml and `key` as
 * REPROIT_REDACT_KEY. `blocked`: a regular file stands where the journal
 * or spool directory should be, so it cannot be made (a full disk). */
async function withApp(
  config: string,
  key: string | undefined,
  check: (port: number, dir: string) => Promise<void>,
  blocked?: "journal" | "spool",
): Promise<void> {
  const dir = projectWithApp([], "linked");
  writeFileSync(join(dir, "reproit.toml"), config);
  if (blocked === "journal") writeFileSync(join(dir, "blocked"), "");
  if (blocked === "spool") {
    mkdirSync(join(dir, "journal"));
    writeFileSync(join(dir, "journal", "spool"), "");
  }
  const app = await start(dir, join(dir, blocked === "journal" ? join("blocked", "journal") : "journal"), key);
  try {
    await check(app.port, dir);
  } finally {
    await killApp(app.child);
  }
}

interface App {
  child: ChildProcess;
  port: number;
  /** How often the app's stderr holds `line`. */
  logged: (line: string) => number;
}

/** Starts the fixture app in `dir` with its journal in `journal`. */
async function start(dir: string, journal: string, key: string | undefined): Promise<App> {
  const listen = appPort(dir);
  const env: NodeJS.ProcessEnv = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record", REPROIT_JOURNAL_DIR: journal, REPROIT_DISK_RETRY_MS: "200",
    REPROIT_JOURNAL_KEY: "11".repeat(32), AWS_ACCESS_KEY_ID: "test", AWS_SECRET_ACCESS_KEY: "test",
    AWS_REGION: "us-east-1" };
  if (key === undefined) delete env.REPROIT_REDACT_KEY;
  else env.REPROIT_REDACT_KEY = key;
  delete env.REPROIT_PRIVATE_KEY;
  const app = join(dir, "test", "fixtures", "app.ts");
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "pipe"] });
  let log = "";
  child.stderr.on("data", (chunk: Buffer) => (log += chunk.toString()));
  return { child, port: await listen.port(child), logged: (line) => log.split(line).length - 1 };
}

void test("capturing() is true in record mode with a key and a journal", async () => {
  await withApp(localConfig, redactKey, async (port) => assert.equal(await capturing(port), true));
});

void test("capturing() is false without REPROIT_REDACT_KEY", async () => {
  await withApp(localConfig, undefined, async (port) => assert.equal(await capturing(port), false));
});

void test("capturing() is false without a public key", async () => {
  const config = `[app]\nstart = "node app.ts"\n`;
  await withApp(config, redactKey, async (port) => assert.equal(await capturing(port), false));
});

// Disk full: the journal cannot be made. When its directory can be written
// again, the engine makes it, the SDK takes it, and capturing() is true.
void test("capturing() is false while the disk is full and true after", async () => {
  await withApp(
    localConfig,
    redactKey,
    async (port, dir) => {
      assert.equal(await capturing(port), false);
      rmSync(join(dir, "blocked"));
      const deadline = performance.now() + WAIT_MS;
      while (!(await capturing(port))) {
        if (performance.now() > deadline) throw new Error("capturing() never became true");
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    },
    "journal",
  );
});

/** Asks until `capturing` is `want`, for at most WAIT_MS. */
async function until(port: number, want: boolean): Promise<void> {
  const deadline = performance.now() + WAIT_MS;
  while ((await capturing(port)) !== want) {
    if (performance.now() > deadline) throw new Error(`capturing() never became ${want}`);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

// Trial 26: a full disk with the sink down lost a capture while capturing()
// stayed true. A spool that cannot be written makes it false before a
// capture needs the spool. It stays false while a failed upload is dropped,
// and it is true again when the directory can be written.
void test("capturing() is false while the spool cannot be written and the sink is down", async () => {
  const closed = await refusedPort();
  const sink = `[sink]\nurl = "s3://caps/p"\nendpoint = "http://127.0.0.1:${closed.port}"\n${sinkKey}`;
  const config = `[app]\nstart = "node app.ts"\n${sink}`;
  try {
    // A regular file where the spool directory should be, from before the
    // start: writes fail. The app probes the spool and makes the folder
    // again by design, so a file put there later races the probe.
    await withApp(config, redactKey, async (port, dir) => {
      const spool = join(dir, "journal", "spool");
      await until(port, false);
      assert.equal((await fetch(`http://127.0.0.1:${port}/boom`)).status, 500);
      // Four refused attempts and their pauses take about 1.4 s (2 s each on Windows).
      await new Promise((resolve) => setTimeout(resolve, 10_000));
      assert.equal(await capturing(port), false);
      assert.equal(readFileSync(spool, "utf8"), "", "the capture was dropped, not written");
      rmSync(spool);
      await until(port, true);
    }, "spool");
  } finally {
    await closed.close();
  }
});

/** Polls `done` for at most WAIT_MS. */
async function waitFor(what: string, done: () => boolean): Promise<void> {
  const deadline = performance.now() + WAIT_MS;
  while (!done()) {
    if (performance.now() > deadline) throw new Error(`timed out: ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

/** The files in `dir` whose names start with `prefix`. */
function files(dir: string, prefix = ""): number {
  try {
    return readdirSync(dir).filter((name) => name.startsWith(prefix)).length;
  } catch {
    return 0;
  }
}

/** The failure captures in the sink. A success with a new path is a capture too. */
const failures = (captures: string): number => files(captures, "f-");

/** The disk fills for the spool: a regular file stands where it should be. */
/** Makes the spool folder refuse new files, as a full disk does. A file in
 * its place raced with the app, which makes the folder again by design
 * between the removal and the write (decision 350). The folder stays, and
 * only the right to add a file to it is taken away. */
function fill(spool: string): void {
  mkdirSync(spool, { recursive: true });
  if (process.platform !== "win32") return chmodSync(spool, 0o500);
  const denied = spawnSync("icacls", [spool, "/deny", `${process.env.USERNAME}:(WD,AD)`], { encoding: "utf8" });
  assert.equal(denied.status, 0, denied.stdout + denied.stderr);
}

/** Gives the spool folder back its space. */
function unfill(spool: string): void {
  if (process.platform !== "win32") return chmodSync(spool, 0o700);
  const removed = spawnSync("icacls", [spool, "/remove:d", `${process.env.USERNAME}`], { encoding: "utf8" });
  assert.equal(removed.status, 0, removed.stdout + removed.stderr);
}

/** A failure with its own status, so the failure sampler takes each one. */
async function fail(port: number, code: number): Promise<void> {
  assert.equal((await fetch(`http://127.0.0.1:${port}/fail/${code}`)).status, code);
}

// Trial 30 (decision 290): a full disk after the journal is made stops only
// the spool. A failure still reaches the sink, a crash still gives a
// capture, and capturing() is false only while the sink is down too.
void test("a full disk stops only the spool", async () => {
  const dir = projectWithApp([], "linked");
  writeFileSync(join(dir, "reproit.toml"), localConfig);
  const [sink, journal] = [join(dir, ".reproit"), join(dir, "journal")];
  const [captures, spool, away] = [join(sink, "captures"), join(journal, "spool"), join(dir, "away")];
  let app = await start(dir, journal, redactKey);
  try {
    await until(app.port, true);
    fill(spool);
    await waitFor("the probe", () => app.logged("cannot write the spool") === 1);
    assert.equal(await capturing(app.port), true, "a failure still uploads");
    await fail(app.port, 500);
    await waitFor("the failure in the sink", () => failures(captures) === 1);
    // The sink goes down too: a failure now is lost, and one line says so.
    renameSync(sink, away);
    writeFileSync(sink, "");
    await fail(app.port, 501);
    await fail(app.port, 502);
    await until(app.port, false);
    // Four refused attempts and their pauses take about 1.4 s per capture.
    await new Promise((resolve) => setTimeout(resolve, 4_000));
    assert.equal(app.logged("the spool cannot take captures"), 1);
    // Space returns: the spool keeps a failure until the sink returns.
    unfill(spool);
    await until(app.port, true);
    await fail(app.port, 503);
    await waitFor("the spooled failure", () => files(spool) > 0);
    rmSync(sink);
    renameSync(away, sink);
    // A failure that uploads makes the worker send the spool.
    await fail(app.port, 504);
    await waitFor("the spool sent", () => failures(captures) === 3 && files(spool) === 0);
    // The disk fills again, and the app is killed in a request.
    fill(spool);
    await waitFor("the second probe", () => app.logged("cannot write the spool") === 2);
    const hung = fetch(`http://127.0.0.1:${app.port}/hang`, { method: "POST" }).catch(() => null);
    await new Promise((resolve) => setTimeout(resolve, 1_000));
    await killApp(app.child, "SIGKILL");
    await hung;
    // The next start makes the crash capture from the journal, and captures.
    app = await start(dir, journal, redactKey);
    await waitFor("the crash capture", () => failures(captures) === 4);
    await until(app.port, true);
  } finally {
    await killApp(app.child);
    // The project folder is removed after the test, which needs the right back.
    unfill(spool);
  }
});

// Decision 242 (trial 20): `reproit.capturing()` tells a health endpoint
// whether this process makes captures now. Each state runs the fixture app
// and reads its `/health` route. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { test } from "node:test";

import { localConfig, redactKey, sinkKey } from "./keys.ts";
import { killApp, projectWithApp } from "./project.ts";

const WAIT_MS = 30_000;

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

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
 * directory should be, so the journal cannot be made (a full disk). */
async function withApp(
  config: string,
  key: string | undefined,
  check: (port: number, dir: string) => Promise<void>,
  blocked = false,
): Promise<void> {
  const dir = projectWithApp();
  writeFileSync(join(dir, "reproit.toml"), config);
  if (blocked) writeFileSync(join(dir, "blocked"), "");
  const journal = blocked ? join("blocked", "journal") : "journal";
  const port = await freePort();
  const env: NodeJS.ProcessEnv = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record", REPROIT_JOURNAL_DIR: join(dir, journal), REPROIT_DISK_RETRY_MS: "200",
    AWS_ACCESS_KEY_ID: "test", AWS_SECRET_ACCESS_KEY: "test", AWS_REGION: "us-east-1" };
  if (key === undefined) delete env.REPROIT_REDACT_KEY;
  else env.REPROIT_REDACT_KEY = key;
  delete env.REPROIT_PRIVATE_KEY;
  const child = spawn(process.execPath, [join(dir, "test", "fixtures", "app.ts")], { cwd: dir, env, stdio: "ignore" });
  try {
    await check(port, dir);
  } finally {
    await killApp(child);
  }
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
    true,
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
  const closed = await freePort();
  const sink = `[sink]\nurl = "s3://caps/p"\nendpoint = "http://127.0.0.1:${closed}"\n${sinkKey}`;
  const config = `[app]\nstart = "node app.ts"\n${sink}`;
  await withApp(config, redactKey, async (port, dir) => {
    await until(port, true);
    // A regular file where the spool directory should be: writes fail.
    const spool = join(dir, "journal", "spool");
    rmSync(spool, { recursive: true, force: true });
    writeFileSync(spool, "");
    await until(port, false);
    assert.equal((await fetch(`http://127.0.0.1:${port}/boom`)).status, 500);
    // Four refused attempts and their pauses take about 1.4 s (2 s each on Windows).
    await new Promise((resolve) => setTimeout(resolve, 10_000));
    assert.equal(await capturing(port), false);
    assert.equal(readFileSync(spool, "utf8"), "", "the capture was dropped, not written");
    rmSync(spool);
    await until(port, true);
  });
});

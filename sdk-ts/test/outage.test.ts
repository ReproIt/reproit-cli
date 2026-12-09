// A sink that stops after startup: one warning when uploads start to fail,
// with the error that names the target, and one line when they work again,
// with the number of spooled captures sent. Never a line per capture. The
// lines come from the engine's uploader, which the Rust SDK uses too. Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { sinkKey } from "./keys.ts";
import { appPort, refusedPort } from "./port.ts";
import { killApp } from "./project.ts";

const app = join(dirname(fileURLToPath(import.meta.url)), "fixtures", "app.ts");

async function until(what: string, done: () => boolean | Promise<boolean>, limitMs = 20_000): Promise<void> {
  const deadline = performance.now() + limitMs;
  while (!(await done())) {
    if (performance.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

void test("a sink outage after startup logs one warning and one line when it ends", async () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-outage-"));
  // The sink fails from the start until it saw 8 capture uploads: each of
  // the two captures 4 times. Then the queue gave both up, and they wait in
  // the spool, where they are from the start (decision 327).
  let failed = 0;
  const sink = createServer((request, response) => {
    const upload = request.method === "PUT" && !request.url?.includes("/check/");
    if (upload && failed < 8) {
      failed++;
      response.statusCode = 503;
    }
    request.resume();
    request.on("end", () => response.end());
  });
  await new Promise<void>((resolve) => sink.listen(0, "127.0.0.1", resolve));
  const sinkPort = (sink.address() as AddressInfo).port;
  writeFileSync(
    join(dir, "reproit.toml"),
    `[app]\nstart = "node app.ts"\n\n[sink]\nurl = "s3://captures/test"\nendpoint = "http://127.0.0.1:${sinkPort}"\n${sinkKey}`,
  );
  const listen = appPort(dir);
  const child = spawn(process.execPath, [app, "express"], {
    cwd: dir,
    env: {
      ...process.env,
      REPROIT_MODE: "record",
      REPROIT_REVISION: "abcdef0",
      REPROIT_JOURNAL_DIR: join(dir, "journal"),
      ...listen.env,
      AWS_ACCESS_KEY_ID: "test",
      AWS_SECRET_ACCESS_KEY: "test",
    },
  });
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  const lines = (): string[] => stderr.split("\n").filter((line) => line.startsWith("reproit: uploads"));
  try {
    const port = await listen.port(child);
    const get = async (path: string): Promise<number> => (await fetch(`http://127.0.0.1:${port}${path}`)).status;
    // Two failures with different identities, so neither is rate limited.
    assert.deepEqual([await get("/boom"), await get("/check")], [500, 200]);
    await until("both captures given up", () => failed === 8, 40_000);
    // A `.claim` file is a capture that a spool retry tries again.
    const spool = join(dir, "journal", "spool");
    const spooled = readdirSync(spool).filter((name) => /\.(capture|claim)$/.test(name));
    assert.equal(spooled.length, 2);
    const failing = lines();
    assert.equal(failing.length, 1, stderr);
    assert.match(
      failing[0]!,
      new RegExp(`^reproit: uploads to the sink fail, captures wait in the spool: S3 PUT http://127\\.0\\.0\\.1:${sinkPort}/captures/test/captures/.+\\.json: 503 Service Unavailable\\.$`),
    );
    // A new success path uploads, and the sink takes the spool after it.
    assert.equal(await get("/work"), 200);
    await until("the end of the outage", () => lines().length > 1);
    assert.deepEqual(lines().slice(1), ["reproit: uploads to the sink work again, 2 spooled captures sent"]);
    console.log(lines().join("\n"));
  } finally {
    await killApp(child);
    sink.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

void test("a kill soon after a failure while the sink is down keeps the capture in the spool", async () => {
  // Trial 51: the capture waited in the upload queue in memory, and the
  // kill lost it (decision 327). Now it is in the spool before the response.
  const dir = mkdtempSync(join(tmpdir(), "reproit-outage-kill-"));
  const down = await refusedPort();
  writeFileSync(
    join(dir, "reproit.toml"),
    `[app]\nstart = "node app.ts"\n\n[sink]\nurl = "s3://captures/test"\nendpoint = "http://127.0.0.1:${down.port}"\n${sinkKey}`,
  );
  const listen = appPort(dir);
  const child = spawn(process.execPath, [app, "express"], {
    cwd: dir,
    env: {
      ...process.env,
      REPROIT_MODE: "record",
      REPROIT_REVISION: "abcdef0",
      REPROIT_JOURNAL_DIR: join(dir, "journal"),
      ...listen.env,
      AWS_ACCESS_KEY_ID: "test",
      AWS_SECRET_ACCESS_KEY: "test",
    },
  });
  try {
    const port = await listen.port(child);
    assert.equal((await fetch(`http://127.0.0.1:${port}/boom`)).status, 500);
    const spool = join(dir, "journal", "spool");
    const files = (): string[] => (existsSync(spool) ? readdirSync(spool).filter((name) => name.endsWith(".capture")) : []);
    // The SDK encodes a capture after the response. Four upload attempts
    // take at least 1.4 s, so a capture that waits only in the queue is not
    // in the spool within 1 s.
    await until("the capture in the spool", () => files().length === 1, 1_000);
    await killApp(child, "SIGKILL");
    assert.deepEqual(files().length, 1);
  } finally {
    await killApp(child);
    await down.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

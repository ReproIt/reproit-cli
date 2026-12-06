// A sink that stops after startup: one warning when uploads start to fail,
// with the error that names the target, and one line when they work again,
// with the number of spooled captures sent. Never a line per capture. The
// lines come from the engine's uploader, which the Rust SDK uses too. Needs
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { connect, createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { sinkKey } from "./keys.ts";
import { killApp } from "./project.ts";

const app = join(dirname(fileURLToPath(import.meta.url)), "fixtures", "app.ts");

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

/** Whether something listens on the port, without an HTTP request that the
 * SDK would record. */
async function listens(port: number): Promise<boolean> {
  return new Promise((resolve) => {
    const socket = connect(port, "127.0.0.1", () => socket.end(() => resolve(true)));
    socket.on("error", () => resolve(false));
  });
}

async function until(what: string, done: () => boolean | Promise<boolean>, limitMs = 20_000): Promise<void> {
  const deadline = performance.now() + limitMs;
  while (!(await done())) {
    if (performance.now() > deadline) throw new Error(`timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

void test("a sink outage after startup logs one warning and one line when it ends", async () => {
  const dir = mkdtempSync(join(tmpdir(), "reproit-outage-"));
  const sinkPort = await freePort();
  writeFileSync(
    join(dir, "reproit.toml"),
    `[app]\nstart = "node app.ts"\n\n[sink]\nurl = "s3://captures/test"\nendpoint = "http://127.0.0.1:${sinkPort}"\n${sinkKey}`,
  );
  const port = await freePort();
  const child = spawn(process.execPath, [app, "express"], {
    cwd: dir,
    env: {
      ...process.env,
      REPROIT_MODE: "record",
      REPROIT_REVISION: "abcdef0",
      REPROIT_JOURNAL_DIR: join(dir, "journal"),
      PORT: String(port),
      AWS_ACCESS_KEY_ID: "test",
      AWS_SECRET_ACCESS_KEY: "test",
    },
  });
  let stderr = "";
  child.stderr.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  const lines = (): string[] => stderr.split("\n").filter((line) => line.startsWith("reproit: uploads"));
  const sink = createHttpServer((_request, response) => response.end());
  try {
    await until("the app", () => listens(port));
    const get = async (path: string): Promise<number> => (await fetch(`http://127.0.0.1:${port}${path}`)).status;
    // Two failures with different identities, so neither is rate limited.
    assert.deepEqual([await get("/boom"), await get("/check")], [500, 200]);
    await until("the warning", () => lines().length > 0);
    // Both captures fail and wait in the spool, with one warning. Each
    // capture is tried 4 times first. On Windows a refused connection takes
    // about 2 s, so the second capture is in the spool some 20 s after the
    // start. A `.claim` file is a capture that a spool retry tries again.
    const spool = join(dir, "journal", "spool");
    const spooled = (): number =>
      existsSync(spool) ? readdirSync(spool).filter((name) => /\.(capture|claim)$/.test(name)).length : 0;
    await until("both captures in the spool", () => spooled() === 2, 40_000);
    const failing = lines();
    assert.equal(failing.length, 1, stderr);
    assert.match(
      failing[0]!,
      new RegExp(`^reproit: uploads to the sink fail, captures wait in the spool: S3 PUT http://127\\.0\\.0\\.1:${sinkPort}/captures/test/captures/.+\\.json: .+\\. .+`),
    );
    await new Promise<void>((resolve) => sink.listen(sinkPort, "127.0.0.1", resolve));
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

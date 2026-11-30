// Test-only routes that end the process, for the crash acceptance test
// (examples/crash.sh). They exist only when EXAMPLE_CRASH_ROUTES is set.
// Each has a `// CRASH` line that the test edits to fix it.

import type express from "express";
import { setTimeout as sleep } from "node:timers/promises";

/** Memory the /crash/memory route holds: more than the container limit. */
const ALLOCATION_BYTES = 512 * 1024 * 1024;
const CHUNK_BYTES = 8 * 1024 * 1024;
const pause = new Int32Array(new SharedArrayBuffer(4));

export function addCrashRoutes(app: express.Express): void {
  app.get("/crash/throw", (_request, response) => {
    // Thrown outside the request's promise chain, so Express cannot catch it.
    setImmediate(() => {
      throw new Error("fatal throw in /crash/throw"); // CRASH throw
    });
    setImmediate(() => response.send("ok"));
  });
  app.get("/crash/segfault", (_request, response) => {
    process.kill(process.pid, "SIGSEGV"); // CRASH segfault
    response.send("ok");
  });
  app.get("/crash/memory", (_request, response) => {
    const total = ALLOCATION_BYTES; // CRASH memory
    const held: Buffer[] = [];
    while (held.length * CHUNK_BYTES < total) {
      // Filled with ones, so every page is really used.
      held.push(Buffer.alloc(CHUNK_BYTES, 1));
      // Slow growth, so the supervisor can see the memory pressure.
      Atomics.wait(pause, 0, 0, 10);
    }
    response.send(`held ${held.length * CHUNK_BYTES} bytes`);
  });
  app.get("/crash/slow", async (_request, response) => {
    await sleep(30_000);
    response.send("ok");
  });
}

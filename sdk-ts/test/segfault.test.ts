// Decision 232: a segfault in the event loop turn of a request's begin
// record still gives a crash capture. The fatal signal handler of the addon
// drains the staging buffer into the journal before the process ends. The
// journal holds only redacted, sealed records, and no file holds a secret of
// the request. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, readdirSync, readFileSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localConfig, readCapture, readJournal } from "./keys.ts";
import { killApp, tempDir } from "./project.ts";

const here = dirname(fileURLToPath(import.meta.url));

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function until<T>(what: string, found: () => Promise<T | undefined>): Promise<T> {
  for (let attempt = 0; attempt < 150; attempt += 1) {
    const value = await found();
    if (value !== undefined) return value;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`timed out: ${what}`);
}

/** Every file under `dir`, but not the linked SDK packages. */
function filesUnder(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (name === "node_modules") return [];
    return statSync(path).isDirectory() ? filesUnder(path) : [path];
  });
}

void test("a segfault in the turn of a request's begin record gives a crash capture, and no file holds its secrets", { skip: process.platform === "win32" && "Unix only: Windows has no SIGSEGV handler, so the addon drains the staging buffer once per turn (decision 232)" }, async () => {
  const dir = tempDir("reproit-segfault-");
  symlinkSync(join(here, "..", "node_modules"), join(dir, "node_modules"), "junction");
  writeFileSync(join(dir, "reproit.toml"), localConfig);
  const [token, envSecret] = ["segv-bearer-5d4c3b2a1f0e", "segv-env-9a8b7c6d5e4f"];
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", SEGFAULT_SECRET: envSecret };
  const start = (): ChildProcess => spawn(process.execPath, [join(here, "fixtures", "segfault.ts")], { cwd: dir, env, stdio: "ignore" });
  const ready = async (): Promise<true | undefined> => ((await fetch(`http://127.0.0.1:${port}/ready`).catch(() => null))?.ok ? true : undefined);
  let child = start();
  try {
    await until("the app serves", ready);
    // A WebAssembly trap still reaches V8, and the process goes on.
    assert.equal(await (await fetch(`http://127.0.0.1:${port}/wasm`)).text(), "trapped");
    const exited = once(child, "exit");
    await fetch(`http://127.0.0.1:${port}/segfault`, { headers: { authorization: `Bearer ${token}` } }).catch(() => null);
    const [code, signal] = (await Promise.race([exited, new Promise((_, reject) => setTimeout(() => reject(new Error("no exit")), 10_000))])) as [number | null, string | null];
    // The handler chains: the process still ends with the same signal.
    assert.deepEqual([code, signal], [null, "SIGSEGV"]);

    const journals = join(dir, ".reproit", "journal");
    const name = readdirSync(journals).find((file) => file.endsWith(".journal"));
    assert.ok(name, "no journal");
    const raw = readFileSync(join(journals, name));
    const records = readJournal(raw);
    const begin = records.find((json) => json.includes('"t":"begin"') && json.includes('"name":"GET /segfault"'));
    assert.ok(begin, `the journal holds no begin record of the request:\n${records.join("\n")}`);
    assert.ok(records.some((json) => json.includes('"name":"SEGFAULT_SECRET"')), "the env read is not journaled");

    child = start();
    await until("the app serves again", ready);
    const captures = join(dir, ".reproit", "captures");
    type Target = { name: string; outcome: { error: { error_type: string } | null } };
    const capture = await until("the crash capture of GET /segfault", async () => {
      const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
      const opened = await Promise.all(files.map((f) => readCapture(join(captures, f))));
      return opened.find((text) => (JSON.parse(text) as { target: Target }).target.name === "GET /segfault");
    });
    const target = (JSON.parse(capture) as { target: Target }).target;
    assert.match(target.outcome.error?.error_type ?? "", /^crashed:/);

    // No secret in a record (redacted), the journal file (sealed), or any
    // other file that the SDK wrote.
    for (const secret of [token, envSecret]) {
      assert.ok(!records.join("\n").includes(secret), `a journal record holds ${secret}`);
      assert.ok(!capture.includes(secret), `the capture holds ${secret}`);
      for (const file of filesUnder(dir)) {
        assert.ok(!readFileSync(file).includes(secret), `${file} holds ${secret}`);
      }
    }
  } finally {
    await killApp(child);
  }
});

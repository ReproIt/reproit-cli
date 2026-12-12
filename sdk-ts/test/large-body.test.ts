// Trial 31 (decision 302): a request body of 1 MiB, above the capture limit
// of 256 KiB. The SDK wrote a crash object that the CLI made into a
// `complete` capture with the body as a digest only. Validation refused it,
// and `bugs`, `reproit <id>`, and `remove` stopped for the whole project. Now the
// failure of the live process and the crash both give an `incomplete`
// capture that names the body size and the limit. `bugs` lists them, and
// `reproit <id>` says why replay cannot reproduce them. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { journalKey, localSink, readCapture } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", process.platform === "win32" ? "reproit.exe" : "reproit");
const BODY_BYTES = 1024 * 1024;
const REASON = `the request body of ${BODY_BYTES} bytes is over the capture limit of 262144 bytes`;
const WAIT_MS = 30_000;
const CLI_MS = 300_000;
/** The held request waits this long before the kill, so its records are in the journal. */
const HELD_MS = 1_500;

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function until<T>(what: string, found: () => Promise<T | undefined>): Promise<T> {
  const deadline = Date.now() + WAIT_MS;
  while (Date.now() < deadline) {
    const value = await found();
    if (value !== undefined) return value;
    await pause(100);
  }
  throw new Error(`timed out after ${WAIT_MS} ms: ${what}`);
}

async function start(dir: string, key: string): Promise<{ child: ChildProcess; port: number }> {
  const listen = appPort(dir);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_JOURNAL_KEY: key };
  const child = spawn(process.execPath, [join(dir, "test", "fixtures", "large-body.ts")], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    const port = await listen.port(child);
    const ready = async (): Promise<true | undefined> =>
      (await fetch(`http://127.0.0.1:${port}/ready`, { signal: AbortSignal.timeout(WAIT_MS) }).catch(() => null))?.ok ? true : undefined;
    await until("the app serves", ready);
    return { child, port };
  } catch (error) {
    await killApp(child, "SIGKILL");
    throw error;
  }
}

/** POST /customers with a JSON body of exactly `BODY_BYTES` bytes. */
function post(port: number, signal: AbortSignal): Promise<Response> {
  const body = `{"name":"${"a".repeat(BODY_BYTES - 11)}"}`;
  return fetch(`http://127.0.0.1:${port}/customers`, { method: "POST", headers: { "content-type": "application/json" }, body, signal });
}

/** The stored objects by ID: a capture, or a sealed crash object. */
async function stored(dir: string): Promise<Map<string, string>> {
  const folder = join(dir, ".reproit", "captures");
  const files = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : [];
  return new Map(await Promise.all(files.map(async (file) => [file.slice(0, -5), await readCapture(join(folder, file))] as [string, string])));
}

function reproit(dir: string, ...args: string[]): { status: number | null; stdout: string; out: string } {
  const result = spawnSync(cli, args, { cwd: dir, encoding: "utf8", timeout: CLI_MS });
  if (result.error) throw new Error(`reproit ${args.join(" ")} (limit ${CLI_MS} ms): ${result.error.message}`);
  return { status: result.status, stdout: result.stdout, out: result.stdout + result.stderr };
}

void test("a request body above the capture limit gives an incomplete capture that names it", { timeout: 900_000 }, async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp([], "linked");
  const app = join(dir, "test", "fixtures", "large-body.ts").replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);

  // The failure of the live process: the SDK made a capture that validation
  // refused, and dropped it. The app also captures some successes of GET /ready.
  const SEALED = '{"sealed_crash":';
  const isPost = (text: string): boolean => !text.startsWith(SEALED) && (JSON.parse(text) as { target: { name: string } }).target.name === "POST /customers";
  const find = async (match: (text: string) => boolean): Promise<string | undefined> => [...(await stored(dir))].find(([, text]) => match(text))?.[0];
  let { child, port } = await start(dir, journalKey);
  const requests = new AbortController();
  let ids: string[];
  try {
    assert.equal((await post(port, requests.signal)).status, 500);
    const live = await until("the failure capture", () => find(isPost));
    const capture = JSON.parse((await stored(dir)).get(live) ?? "") as { replayability: unknown; target: { input: { body: { encoding: string; size: number } } } };
    assert.deepEqual(capture.replayability, { state: "incomplete", reason: REASON });
    assert.deepEqual([capture.target.input.body.encoding, capture.target.input.body.size], ["digest", BODY_BYTES]);

    // A crash during the request, and a next start with another journal key:
    // the sealed crash object that only the CLI opens (decision 176).
    writeFileSync(join(dir, "hold"), "");
    void post(port, requests.signal).catch(() => undefined);
    await pause(HELD_MS);
    await killApp(child, "SIGKILL");
    rmSync(join(dir, "hold"));
    ({ child, port } = await start(dir, randomBytes(32).toString("hex")));
    ids = [live, await until("the sealed crash object", () => find((text) => text.startsWith(SEALED)))];
  } finally {
    requests.abort();
    await killApp(child, "SIGKILL");
  }

  const listed = reproit(dir, "bugs", "--captures", "--json");
  assert.equal(listed.status, 0, listed.out);
  const rows = JSON.parse(listed.stdout) as { id: string; route: string }[];
  for (const id of ids) assert.ok(rows.some((row) => row.id === id), `${id} is not listed: ${listed.out}`);
  for (const id of ids) {
    const fixed = reproit(dir, id, "--no-sandbox", "--json");
    const found = JSON.parse(fixed.stdout || "{}") as { verdict?: string; detail?: string };
    assert.equal(found.verdict, "incomplete", fixed.out);
    assert.equal(found.detail, REASON, fixed.out);
  }
});

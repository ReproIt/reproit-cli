// Record mode keeps no secret on disk: the journal and the spool hold only
// redacted data, and an exit with code 0 and nothing left deletes the
// journal. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readJournal, readSpooled, sinkKey } from "./keys.ts";
import { tempDir } from "./project.ts";

const here = dirname(fileURLToPath(import.meta.url));
const TOKEN = "tok-auth-9f8e7d6c";
const EMAIL = "alice@corp.example";
const PASSWORD = "hunter22-pw";
// A bare name next to an email is masked with no rule (trial 19, decision 234).
const NAME = "Zelda Quartz";
const ENV_SECRET = "env-api-5ecret-42";
const RULES = '[redact]\nfields = ["$.email", "$.password"]\n';
// An outbound call's secrets, new to the journal: the app sends the first
// four (fixtures/privacy.ts), and the upstream answers with the last two.
const OUTBOUND_SECRETS = ["out-bearer-5a6b7c8d", "out-cookie-1e2f3a4b", "out-auth-9c8d7e6f", "out-body-key-3c4d5e6f"];
const UPSTREAM_SECRETS = ["up-cookie-7a8b9c0d", "up-token-2b3c4d5e"];

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

/** An upstream whose JSON answer holds a field the rules redact. */
async function upstream(): Promise<{ url: string; close: () => void }> {
  const server = createHttpServer((req, res) => {
    req.resume();
    res.setHeader("content-type", "application/json");
    res.setHeader("set-cookie", `session=${UPSTREAM_SECRETS[0]}; HttpOnly`);
    res.end(JSON.stringify({ email: EMAIL, accessToken: UPSTREAM_SECRETS[1] }));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  const port = typeof address === "object" && address ? address.port : 0;
  return { url: `http://127.0.0.1:${port}`, close: () => server.close() };
}

function login(port: number, fail: boolean): Promise<Response> {
  return fetch(`http://127.0.0.1:${port}/login`, {
    method: "POST",
    headers: { authorization: `Bearer ${TOKEN}`, "content-type": "application/json" },
    body: JSON.stringify({ email: EMAIL, password: PASSWORD, name: NAME, fail }),
  });
}

function files(dir: string): string[] {
  if (!existsSync(dir)) return [];
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    return statSync(path).isDirectory() ? files(path) : [path];
  });
}

/** Runs the app with `config`, sends `work`, then ends it with code 0.
 * Returns the files left in the journal directory with their bytes. */
async function run(config: string, work: (port: number, dir: string) => Promise<void>): Promise<Map<string, Buffer>> {
  const dir = tempDir("reproit-privacy-");
  writeFileSync(join(dir, "reproit.toml"), config);
  const port = await freePort();
  const stub = await upstream();
  const env = {
    ...process.env,
    PORT: String(port),
    PRIVACY_API_TOKEN: ENV_SECRET,
    PRIVACY_UPSTREAM: stub.url,
    REPROIT_REVISION: "abcdef0",
    REPROIT_MODE: "record",
    REPROIT_CONFIG: join(dir, "reproit.toml"),
    REPROIT_JOURNAL_DIR: join(dir, "journal"),
  };
  // The SDK patches libraries through the require of the working directory.
  const child = spawn(process.execPath, [join(here, "fixtures", "privacy.ts")], { cwd: join(here, ".."), env, stdio: "inherit" });
  const exited = new Promise<number | null>((resolve) => child.on("exit", resolve));
  try {
    for (let attempt = 0; ; attempt += 1) {
      try {
        await fetch(`http://127.0.0.1:${port}/none`);
        break;
      } catch (error) {
        if (attempt > 100) throw error;
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
    await work(port, dir);
    await fetch(`http://127.0.0.1:${port}/quit`);
    assert.equal(await exited, 0);
    return new Map(files(join(dir, "journal")).map((path) => [path, readFileSync(path)]));
  } finally {
    child.kill();
    stub.close();
  }
}

void test("the journal and the spool hold no secret", async () => {
  // The sink is a file, so every upload fails and the capture is spooled.
  const config = `[app]\nstart = "x"\n[sink]\nurl = "reproit.toml"\n${sinkKey}${RULES}`;
  const left = await run(config, async (port) => {
    assert.equal((await login(port, false)).status, 200);
    assert.equal((await login(port, true)).status, 500);
  });
  const names = [...left.keys()];
  assert.ok(names.some((name) => name.endsWith(".journal")), `a spool keeps the journal: ${names.join(" ")}`);
  assert.ok(names.some((name) => name.endsWith(".capture")), `the failure is spooled: ${names.join(" ")}`);
  for (const [name, bytes] of left) {
    // A sealed capture hides any secret, so the check reads it opened too.
    const opened = name.endsWith(".capture") ? await readSpooled(bytes) : "";
    // The journal is sealed: its file shows no record, and its opened
    // records hold no secret either.
    const journaled = name.endsWith(".journal") ? readJournal(bytes).join("\n") : "";
    if (name.endsWith(".journal")) assert.ok(!bytes.toString("latin1").includes("POST /login"), "the journal is sealed");
    const text = bytes.toString("latin1") + opened + journaled;
    const keyDigest = createHash("sha256").update(ENV_SECRET).digest("hex");
    const secrets = [TOKEN, EMAIL, PASSWORD, NAME, ENV_SECRET, keyDigest, ...OUTBOUND_SECRETS, ...UPSTREAM_SECRETS];
    for (const secret of secrets) assert.ok(!text.includes(secret), `${secret} in ${name}`);
    if (name.endsWith(".journal")) assert.ok(text.includes("POST /login") && text.includes("redacted-"), "the requests are journaled");
  }
});

void test("an exit with code 0 and nothing left deletes the journal", async () => {
  const left = await run(`[app]\nstart = "x"\n${localSink}${RULES}`, async (port, dir) => {
    assert.equal((await login(port, false)).status, 200);
    // The success is uploaded before the exit, so the spool stays empty.
    const captures = join(dir, ".reproit", "captures");
    for (let attempt = 0; attempt < 100 && files(captures).length === 0; attempt += 1) {
      await new Promise((resolve) => setTimeout(resolve, 50));
    }
  });
  assert.deepEqual([...left.keys()].filter((name) => name.endsWith(".journal")), []);
});

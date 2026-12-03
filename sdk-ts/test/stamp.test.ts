// Regression: the card rule masks a millisecond time that passes the Luhn
// check (1 time in 10), also as a JSON number, so the recording holds a
// string mask. "fastify: record, then replay each capture" then failed at
// random with `$.now: "redacted-..." became 1796315793713`. The fixture app
// sends a fixed time of this kind to an upstream and answers with it, as a
// number and as text, so this test is not random. Needs `npm run
// build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer as createHttpServer } from "node:http";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { projectWithApp } from "./project.ts";

const here = dirname(fileURLToPath(import.meta.url));
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const target = process.env.CARGO_TARGET_DIR ?? join(here, "..", "..", "target");
const cli = join(target, "debug", exe);
const STAMP = "1796315793713";
// The same key in record and in check, so compare can find a real change.
const REDACT_KEY = randomBytes(32).toString("hex");

const pause = (ms: number): Promise<void> => new Promise((resolve) => setTimeout(resolve, ms));

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

/** An upstream that takes the time and answers with an empty JSON object. */
async function upstream(): Promise<{ url: string; close: () => void }> {
  const server = createHttpServer((req, res) => {
    req.resume();
    res.setHeader("content-type", "application/json");
    res.end("{}");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  const port = typeof address === "object" && address ? address.port : 0;
  return { url: `http://127.0.0.1:${port}`, close: () => server.close() };
}

/** Records a success and a failure of `/stamp`. Returns the capture texts. */
async function record(dir: string, app: string): Promise<string[]> {
  const port = await freePort();
  const stub = await upstream();
  const env = { ...process.env, PORT: String(port), STAMP_UPSTREAM: stub.url, REPROIT_REDACT_KEY: REDACT_KEY,
    REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_CONFIG: join(dir, "reproit.toml") };
  const child = spawn(process.execPath, [app], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  const folder = join(dir, ".reproit", "captures");
  try {
    for (let attempt = 0; ; attempt += 1) {
      try {
        assert.equal((await fetch(`http://127.0.0.1:${port}/stamp`)).status, 200);
        break;
      } catch (error) {
        if (attempt > 300 || child.exitCode !== null) throw error;
        await pause(100);
      }
    }
    assert.equal((await fetch(`http://127.0.0.1:${port}/stamp?fail=1`)).status, 200);
    for (let attempt = 0; attempt < 200; attempt += 1) {
      const names = existsSync(folder) ? readdirSync(folder).filter((f) => f.endsWith(".json")) : [];
      if (names.length >= 2) return Promise.all(names.map((name) => readCapture(join(folder, name))));
      await pause(50);
    }
    throw new Error(`fewer than 2 captures in ${folder}`);
  } finally {
    const exited = new Promise((resolve) => child.once("exit", resolve));
    if (child.exitCode === null && child.signalCode === null && child.kill()) await exited;
    stub.close();
  }
}

/** The verdict and detail of each capture, by its label. */
function check(dir: string, app: string, mode: string, ids: string[]): Map<string, { verdict: string; detail: string }> {
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app} ${mode}"\n${localSink}`);
  const env = { ...process.env, REPROIT_REDACT_KEY: REDACT_KEY };
  const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8", env });
  const verdicts = JSON.parse(result.stdout) as { label: string; verdict: string; detail: string }[];
  assert.equal(verdicts.length, 2, result.stderr);
  return new Map(verdicts.map(({ label, verdict, detail }) => [label, { verdict, detail }]));
}

void test("a masked time that was a JSON number replays as the same value", async () => {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp();
  const app = join(dir, "test", "fixtures", "stamp.ts").replaceAll("\\", "/");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app}"\n${localSink}`);
  const captures = await record(dir, app);
  for (const text of captures) {
    assert.ok(!text.includes(STAMP), "the card rule masks the time in each form");
    assert.match(text, /"at":"redacted-/);
  }
  const ids = captures.map((text) => (JSON.parse(text) as { id: string }).id);
  const expect = (mode: string, success: string, failure: string): Map<string, { verdict: string; detail: string }> => {
    const verdicts = check(dir, app, mode, ids);
    for (const [label, want] of [["success", success], ["failure", failure]] as const) {
      const got = verdicts.get(label);
      assert.equal(got?.verdict, want, `${mode || "unchanged"} ${label}: ${got?.detail}`);
    }
    return verdicts;
  };
  expect("", "same", "still_fails");
  expect("fixed", "same", "fixed");
  // With the key of the masks, another time is a real change. It is again a
  // card, so the outbound request still matches its recording.
  const later = expect("later", "changed", "still_fails");
  assert.match(later.get("success")?.detail ?? "", /^\$\.at: "redacted-[0-9a-f]+" became 1796315793721/);

  // Keep stores the new outcome as expected, masked as record masks it,
  // so the scan finds no card. The failure is kept as CI would keep it,
  // without the key: its masks then match any card number (decision 158).
  const label = (id: string): string => (JSON.parse(captures[ids.indexOf(id)] ?? "{}") as { label: string }).label;
  const idOf = (want: string): string => ids.find((id) => label(id) === want) ?? "";
  const [success, failure] = [idOf("success"), idOf("failure")];
  const keep = (mode: string, id: string, key: string | undefined): string => {
    writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app} ${mode}"\n${localSink}`);
    const env = { ...process.env, REPROIT_REDACT_KEY: key };
    if (key === undefined) delete env.REPROIT_REDACT_KEY;
    const kept = spawnSync(cli, ["keep", "--json", id], { cwd: dir, encoding: "utf8", env });
    assert.equal(kept.status, 0, kept.stderr);
    const text = readFileSync(join(dir, "reproit", "kept", `${id}.json`), "utf8");
    assert.ok(!text.includes(STAMP) && !text.includes("1796315793721"), "the kept check holds no time in clear");
    return text;
  };
  const keptFailure = JSON.parse(keep("fixed", failure, undefined)) as { mask_key?: string };
  assert.equal(keptFailure.mask_key, undefined, "a mask from another key: the capture names no key");
  expect("fixed", "same", "fixed");
  // The success is kept with the key, so a real change of the time is found.
  const keptSuccess = JSON.parse(keep("later", success, REDACT_KEY)) as { mask_key?: string };
  assert.ok(keptSuccess.mask_key, "the kept success keeps its key");
  expect("later", "same", "still_fails");
  const back = expect("fixed", "changed", "fixed");
  assert.match(back.get("success")?.detail ?? "", /^\$\.at: "redacted-[0-9a-f]+" became 1796315793713/);
});

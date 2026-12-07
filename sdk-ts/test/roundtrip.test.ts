// Records real requests to the fixture app, then replays each capture with
// the real CLI inside the sandbox. Needs `cargo build -p reproit-cli` and
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { localSink, readCapture } from "./keys.ts";
import { projectWithApp } from "./project.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const exe = process.platform === "win32" ? "reproit.exe" : "reproit";
const target = process.env.CARGO_TARGET_DIR ?? join(sdk, "..", "target");
const cli = join(target, "debug", exe);

async function freePort(): Promise<number> {
  return new Promise((resolve) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const address = server.address();
      server.close(() => resolve(typeof address === "object" && address ? address.port : 0));
    });
  });
}

async function waitForCaptures(dir: string, count: number): Promise<string[]> {
  const captures = join(dir, ".reproit", "captures");
  for (let attempt = 0; attempt < 200; attempt += 1) {
    const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
    if (files.length >= count) return files.map((f) => f.replace(/\.json$/, ""));
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error(`fewer than ${count} captures in ${captures}`);
}

async function recordThenReplay(framework: string): Promise<void> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp();
  const app = join(dir, "test", "fixtures", "app.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")} ${framework}"\n${localSink}`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), FIXTURE_SECRET: "fixture-secret-value", TAX_RATE: "0.08", DATABASE_URL: "postgres://shop:fixture-db-password@db/shop", REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
  const child = spawn(process.execPath, [app, framework], { cwd: dir, env, stdio: ["ignore", "ignore", "inherit"] });
  try {
    let statuses: number[] = [];
    // On the Windows VM the first start of the fresh copy took up to 16 s,
    // against under 1 s on macOS. An app that exits stops the wait.
    const started = performance.now();
    const deadline = started + 60_000;
    while (statuses.length === 0 && performance.now() < deadline && child.exitCode === null) {
      try {
        statuses = [];
        for (const path of ["/work", "/boom", "/check"]) statuses.push((await fetch(`http://127.0.0.1:${port}${path}`)).status);
        for (const [path, body] of [["/price", priceBody], ["/cards", cardsBody], ["/order", orderBody]] as const) {
          const headers = { "content-type": "application/json" };
          statuses.push((await fetch(`http://127.0.0.1:${port}${path}`, { method: "POST", headers, body })).status);
        }
      } catch {
        statuses = [];
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
    console.log(`${framework}: the app answered after ${(performance.now() - started).toFixed(0)} ms`);
    assert.deepEqual(statuses, [200, 500, 200, 200, 200, 200], `app exit code ${child.exitCode}`);
    const ids = await waitForCaptures(dir, 6);
    const opened = await Promise.all(ids.map((id) => readCapture(join(dir, ".reproit", "captures", `${id}.json`))));
    const stored = opened.join("");
    assert.ok(!stored.includes("fixture-secret-value"), "an environment value leaked");
    assert.ok(!stored.includes("fixture-db-password"), "a database password leaked");
    assert.ok(stored.includes('"0.08"') && stored.includes('"priceCents":1080'), "TAX_RATE is not raw");
    numbersRawAndCardsMasked(opened);
    personFieldsMasked(opened);
    const checking = performance.now();
    const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
    console.log(`${framework}: check took ${(performance.now() - checking).toFixed(0)} ms`);
    const verdicts = JSON.parse(result.stdout) as { route: string; label: string; verdict: string; detail: string }[];
    for (const verdict of verdicts) {
      const want = verdict.label === "failure" ? "still_fails" : "same";
      assert.equal(verdict.verdict, want, `${verdict.route}: ${verdict.detail}`);
    }
    assert.equal(verdicts.length, 6);
    if (framework === "express") {
      keepOrder(dir, ids, opened);
      const work = await keepWithFreshRandom(dir, ids);
      await portWithFreshRandom(dir, work);
      newEnvReadDiverges(dir, ids, app);
    }
  } finally {
    // Windows cannot remove the files of a process that still runs.
    const exited = new Promise((resolve) => child.once("exit", resolve));
    if (child.exitCode === null && child.signalCode === null && child.kill()) await exited;
    rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
  }
}

/** The request bodies of decision 219: a long float and a decimal whose
 * whole part passes the card rule, and the cards that must stay masked. The
 * CSV row has its own card, so no other form masks it (decision 220). */
const priceBody = '{"rate":0.24285714285714285,"quantity":70,"big":"4111111111111111.5"}';
const cardsBody = '{"spaced":"4111 1111 1111 1111","dashed":"4111-1111-1111-1111","quoted":"4111111111111111","csv":"5555555555554444,123"}';

/** The rate and the decimal stay raw in the request, so the replayed price
 * is the same, and each card form is masked. The text body gets its default
 * mask (decision 244), and replay still gives `same`. */
function numbersRawAndCardsMasked(opened: string[]): void {
  const route = (name: string): string => {
    const found = opened.find((each) => (JSON.parse(each) as { target: { name: string } }).target.name === name);
    assert.ok(found, `no capture of ${name}`);
    return found;
  };
  const price = route("POST /price");
  const expected = `rate 0.24285714285714285 big 4111111111111111.5 price ${0.24285714285714285 * 70}`;
  for (const raw of ['"rate":0.24285714285714285', '"big":"4111111111111111.5"']) {
    assert.ok(price.includes(raw), `${raw} changed: ${price}`);
  }
  assert.ok(!price.includes(expected), `the text body is raw: ${price}`);
  assert.match(price, /"expected":\{"body":\{"encoding":"text","text":"redacted-[0-9a-f]{32}"\}/);
  const cards = route("POST /cards");
  for (const card of ["4111 1111", "4111-1111", "4111111111111111", "5555555555554444"]) assert.ok(!cards.includes(card), `${card} leaked: ${cards}`);
}

/** The order body of trial 17 (decision 221). */
const orderBody = '{"customer_name":"Jane  Doe","shipping_address":"1 Main St","product_name":"Blue Mug"}';

function captureOf(opened: string[], name: string): string {
  const found = opened.find((each) => (JSON.parse(each) as { target: { name: string } }).target.name === name);
  assert.ok(found, `no capture of ${name}`);
  return found;
}

/** With no `[redact]` rule the customer name and the shipping address are
 * masked, also where the answer echoes them. The answer then gets its
 * default mask, and so does the product name (decision 244). */
function personFieldsMasked(opened: string[]): void {
  const order = captureOf(opened, "POST /order");
  for (const raw of ["Jane", "Main St", "Blue Mug"]) assert.ok(!order.includes(raw), `${raw} leaked: ${order}`);
  assert.match(order, /"expected":\{"body":\{"encoding":"text","text":"redacted-[0-9a-f]{32}"\}/);
}

/** A kept check of the order replays as `same`: replay sends the masked name,
 * and the app answers with the mask that the check holds. */
function keepOrder(dir: string, ids: string[], opened: string[]): void {
  const order = captureOf(opened, "POST /order");
  const { id } = JSON.parse(order) as { id: string };
  assert.ok(ids.includes(id), `${id} is not in ${ids.join(" ")}`);
  const kept = spawnSync(cli, ["keep", id], { cwd: dir, encoding: "utf8" });
  assert.equal(kept.status, 0, kept.stderr);
  const text = readFileSync(join(dir, "reproit", "kept", `${id}.json`), "utf8");
  for (const raw of ["Jane", "Main St"]) assert.ok(!text.includes(raw), `the kept check holds ${raw}`);
  const check = spawnSync(cli, ["check", "--json", id], { cwd: dir, encoding: "utf8" });
  assert.equal((JSON.parse(check.stdout) as { verdict: string }[])[0]?.verdict, "same", check.stderr);
}

/** The recorded bytes of each random result in a capture, as hex. */
function randomHex(capture: string): string[] {
  const found: string[] = [];
  JSON.stringify(JSON.parse(capture), (_key, value: unknown) => {
    const effect = value as { kind?: string; result?: { ok?: string } } | null;
    if (effect?.kind === "random" && effect.result?.ok) found.push(effect.result.ok);
    return value;
  });
  return found;
}

/** The UUID that `crypto.randomUUID` makes from 16 random bytes. */
function uuidOf(hex: string): string {
  const variant = ((parseInt(hex[16] ?? "0", 16) & 0x3) | 0x8).toString(16);
  const v4 = `${hex.slice(0, 12)}4${hex.slice(13, 16)}${variant}${hex.slice(17)}`;
  return [v4.slice(0, 8), v4.slice(8, 12), v4.slice(12, 16), v4.slice(16, 20), v4.slice(20)].join("-");
}

/** Keep gives a kept check fresh random values (decision on step 13 trial 8).
 * `/work` answers with `Math.random()` and `crypto.randomUUID()`. The random
 * number changes the response, so keep refuses and names it. With the field
 * ignored, keep writes a check that holds no random value of the capture,
 * and the UUID it answers with is the new one. */
async function keepWithFreshRandom(dir: string, ids: string[]): Promise<string> {
  const opened = new Map<string, string>();
  for (const each of ids) opened.set(each, await readCapture(join(dir, ".reproit", "captures", `${each}.json`)));
  const read = (id: string): string => opened.get(id) ?? "";
  const id = ids.find((each) => (JSON.parse(read(each)) as { target: { name: string } }).target.name === "GET /work");
  assert.ok(id, "no capture of GET /work");
  const recorded = randomHex(read(id));
  const uuid = recorded.filter((hex) => hex.length === 32).map(uuidOf);
  assert.ok(uuid.some((each) => read(id).includes(each)), `random values: ${recorded.join(" ")}`);
  const refused = spawnSync(cli, ["keep", id], { cwd: dir, encoding: "utf8" });
  console.log(`express: keep refused: ${refused.stderr.trim()}`);
  assert.notEqual(refused.status, 0, refused.stdout);
  assert.match(refused.stderr, /GET \/work effect \d+: random 8 bytes from Math.random: same -> changed/);
  assert.doesNotMatch(refused.stderr, /randomUUID/);
  writeFileSync(join(dir, "reproit.toml"), `${readFileSync(join(dir, "reproit.toml"), "utf8")}[compare]\nignore = ["$.random"]\n`);
  const kept = spawnSync(cli, ["keep", id], { cwd: dir, encoding: "utf8" });
  assert.equal(kept.status, 0, kept.stderr);
  const text = readFileSync(join(dir, "reproit", "kept", `${id}.json`), "utf8");
  for (const old of [...recorded, ...uuid]) assert.ok(!text.includes(old), `the kept check holds ${old}`);
  assert.equal(randomHex(text).length, recorded.length);
  const check = spawnSync(cli, ["check", "--json", id], { cwd: dir, encoding: "utf8" });
  assert.equal((JSON.parse(check.stdout) as { verdict: string }[])[0]?.verdict, "same", check.stderr);
  return id;
}

/** Regression (trial 13, blocker 1): `port` wrote the value of a
 * `crypto.randomUUID()` call, a live user credential in the trial, into the
 * kept check, where `keep` gave it fresh bytes. Port now writes through the
 * pipeline of keep. The port starts from the sealed capture, so the kept
 * check of the keep test goes first. */
async function portWithFreshRandom(dir: string, id: string): Promise<void> {
  rmSync(join(dir, "reproit", "kept", `${id}.json`));
  const capture = await readCapture(join(dir, ".reproit", "captures", `${id}.json`));
  const recorded = randomHex(capture);
  const uuid = recorded.filter((hex) => hex.length === 32).map(uuidOf);
  assert.ok(uuid.length > 0 && uuid.every((each) => capture.includes(each)), capture);
  const headers = (JSON.parse(capture) as { target: { input: { headers: [string, string][] } } }).target.input.headers;
  const agent = headers.findIndex(([name]) => name === "user-agent");
  assert.ok(agent >= 0, JSON.stringify(headers));
  const set = `/target/input/headers/${agent}/1="reproit-port-test"`;
  const ported = spawnSync(cli, ["keep", id, "--set", set], { cwd: dir, encoding: "utf8" });
  assert.equal(ported.status, 0, ported.stderr);
  assert.match(ported.stdout, /stored fields \(review before you commit\):/);
  const text = readFileSync(join(dir, "reproit", "kept", `${id}.json`), "utf8");
  for (const old of [...recorded, ...uuid]) assert.ok(!text.includes(old), `the ported check holds ${old}`);
  assert.equal(randomHex(text).length, recorded.length);
  assert.match(text, /reproit-port-test/);
  const check = spawnSync(cli, ["check", "--json", id], { cwd: dir, encoding: "utf8" });
  assert.equal((JSON.parse(check.stdout) as { verdict: string }[])[0]?.verdict, "same", check.stderr);
}

/** Regression (trial 9): a fix read an environment variable that the
 * capture never read. Replay gave `undefined`, so the app failed with
 * `different_failure`. Now replay stops with `diverged` and names the read. */
function newEnvReadDiverges(dir: string, ids: string[], app: string): void {
  const config = readFileSync(join(dir, "reproit.toml"), "utf8");
  writeFileSync(join(dir, "reproit.toml"), config.replace(" express\"", " express fixed\""));
  const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
  const verdicts = JSON.parse(result.stdout) as { route: string; verdict: string; detail: string }[];
  const boom = verdicts.find((verdict) => verdict.route === "GET /boom");
  assert.ok(boom, `no check of GET /boom in ${app}: ${result.stdout}`);
  assert.equal(boom.verdict, "diverged", boom.detail);
  assert.match(boom.detail, /^env PAYMENTS_URL/);
}

void test("express: record, then replay each capture", async () => recordThenReplay("express"));
void test("fastify: record, then replay each capture", async () => recordThenReplay("fastify"));
void test("express after a body parser: record, then replay each capture", async () => recordThenReplay("express-late"));

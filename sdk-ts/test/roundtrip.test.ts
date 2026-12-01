// Records real requests to the fixture app, then replays each capture with
// the real CLI inside the sandbox. Needs `cargo build -p reproit-cli` and
// `npm run build:native`.
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, relative, sep } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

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

/** The installed package directories that `names` need at run time, from
 * their `dependencies` and the optional ones that are installed. Each one is
 * resolved as Node.js does: the nearest `node_modules` up from its user. */
function packageClosure(names: string[]): Set<string> {
  const found = new Set<string>();
  const pending = names.map((name) => ({ from: sdk, name, optional: false }));
  while (pending.length > 0) {
    const { from, name, optional } = pending.pop()!;
    let dir = from;
    let resolved: string | undefined;
    while (!resolved && dir.startsWith(sdk)) {
      const candidate = join(dir, "node_modules", name);
      if (existsSync(join(candidate, "package.json"))) resolved = candidate;
      dir = dirname(dir);
    }
    if (!resolved) {
      if (optional) continue;
      throw new Error(`${name} is not installed for ${from}: run npm ci`);
    }
    if (found.has(resolved)) continue;
    found.add(resolved);
    const manifest = JSON.parse(readFileSync(join(resolved, "package.json"), "utf8")) as Record<string, Record<string, string> | undefined>;
    for (const dep of Object.keys(manifest.dependencies ?? {})) pending.push({ from: resolved, name: dep, optional: false });
    for (const dep of Object.keys(manifest.optionalDependencies ?? {})) pending.push({ from: resolved, name: dep, optional: true });
  }
  return found;
}

/** A temporary project that holds the fixture app, the SDK, and the
 * packages the app imports, in the layout of `sdk-ts`. The Windows
 * AppContainer reads only the project (decision 43), so nothing may load
 * from outside it. */
function projectWithApp(): string {
  const dir = mkdtempSync(join(tmpdir(), "reproit-sdk-project-"));
  for (const part of ["package.json", "src", "native", join("test", "fixtures")]) {
    cpSync(join(sdk, part), join(dir, part), { recursive: true });
  }
  const modules = join(sdk, "node_modules");
  for (const found of packageClosure(["express", "fastify", "jsonwebtoken"])) {
    // A nested package is copied with the top-level package that holds it.
    const [first = "", second = ""] = relative(modules, found).split(sep);
    const top = first.startsWith("@") ? join(first, second) : first;
    const copy = join(dir, "node_modules", top);
    if (!existsSync(copy)) cpSync(join(modules, top), copy, { recursive: true });
  }
  return dir;
}

async function recordThenReplay(framework: string): Promise<void> {
  assert.ok(existsSync(cli), `build the CLI first: ${cli}`);
  const dir = projectWithApp();
  const app = join(dir, "test", "fixtures", "app.ts");
  writeFileSync(join(dir, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")} ${framework}"\n`);
  const port = await freePort();
  const env = { ...process.env, PORT: String(port), FIXTURE_SECRET: "fixture-secret-value", REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record" };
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
      } catch {
        statuses = [];
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
    }
    console.log(`${framework}: the app answered after ${(performance.now() - started).toFixed(0)} ms`);
    assert.deepEqual(statuses, [200, 500, 200], `app exit code ${child.exitCode}`);
    const ids = await waitForCaptures(dir, 3);
    const stored = ids.map((id) => readFileSync(join(dir, ".reproit", "captures", `${id}.json`), "utf8")).join("");
    assert.ok(!stored.includes("fixture-secret-value"), "an environment value leaked");
    const checking = performance.now();
    const result = spawnSync(cli, ["check", "--json", ...ids], { cwd: dir, encoding: "utf8" });
    console.log(`${framework}: check took ${(performance.now() - checking).toFixed(0)} ms`);
    const verdicts = JSON.parse(result.stdout) as { route: string; label: string; verdict: string; detail: string }[];
    for (const verdict of verdicts) {
      const want = verdict.label === "failure" ? "still_fails" : "same";
      assert.equal(verdict.verdict, want, `${verdict.route}: ${verdict.detail}`);
    }
    assert.equal(verdicts.length, 3);
  } finally {
    // Windows cannot remove the files of a process that still runs.
    const exited = new Promise((resolve) => child.once("exit", resolve));
    if (child.exitCode === null && child.signalCode === null && child.kill()) await exited;
    rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
  }
}

void test("express: record, then replay each capture", async () => recordThenReplay("express"));
void test("fastify: record, then replay each capture", async () => recordThenReplay("fastify"));

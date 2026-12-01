// The install test of @reproit/sdk, run in a clean Node.js environment with
// no Rust toolchain. It installs the packed SDK into a tiny Express app,
// records a request that fails, and replays it with `npx reproit check`.
// examples/install-test.sh runs it on each platform.
//
// Usage: node install-test.mjs TARBALL [WORK_DIR]
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const [tarball, base = tmpdir()] = process.argv.slice(2);
if (!tarball) throw new Error("usage: node install-test.mjs TARBALL [WORK_DIR]");
mkdirSync(base, { recursive: true });
const app = mkdtempSync(join(base, "reproit-install-"));
const port = 18_000 + Math.floor(Math.random() * 1000);
const windows = process.platform === "win32";

function step(message) {
  console.log(`install-test: ${message}`);
}

// npm and npx are .cmd files on Windows, which only a shell runs. Node.js
// warns when a shell gets separate arguments, so it gets one quoted line.
// Returns the exit code and stdout.
function npm(tool, args) {
  const line = [tool, ...args.map((arg) => `"${arg}"`)].join(" ");
  const options = { cwd: app, encoding: "utf8", stdio: ["ignore", "pipe", "inherit"] };
  const result = windows ? spawnSync(line, { ...options, shell: true }) : spawnSync(tool, args, options);
  if (result.error) throw result.error;
  return [result.status, result.stdout];
}

writeFileSync(
  join(app, "package.json"),
  JSON.stringify({ name: "install-test", private: true, type: "module", scripts: { start: "node server.js" } }),
);
writeFileSync(
  join(app, "server.js"),
  `import "@reproit/sdk/register";
import * as reproit from "@reproit/sdk";
import express from "express";

const app = express();
app.use(reproit.express());
app.get("/ok", (req, res) => res.json({ ok: true }));
app.get("/boom", (req, res) => res.json({ total: req.query.items.length }));
app.listen(Number(process.env.PORT ?? 8080));
`,
);
writeFileSync(join(app, "reproit.toml"), `[app]\nstart = "node server.js"\nport = 8080\n`);

step(`node ${process.version} ${process.platform}-${process.arch}, app in ${app}`);
const [installed] = npm("npm", ["install", "--no-audit", "--no-fund", "--loglevel=error", resolve(tarball), "express@5"]);
if (installed !== 0) throw new Error(`npm install exited with ${installed}`);
step("installed the SDK and express");

const env = { ...process.env, PORT: String(port), REPROIT_MODE: "record", REPROIT_REVISION: "0123456789abcdef0123456789abcdef01234567" };
// Express prints the stack of the planted error. It is shown only on a failure.
const server = spawn(process.execPath, ["server.js"], { cwd: app, env, stdio: ["ignore", "inherit", "pipe"] });
let serverErrors = "";
server.stderr.on("data", (chunk) => (serverErrors += chunk));
let id;
try {
  let status;
  for (let attempt = 0; attempt < 100 && status === undefined; attempt += 1) {
    try {
      status = (await fetch(`http://127.0.0.1:${port}/boom`)).status;
    } catch {
      await new Promise((done) => setTimeout(done, 100));
    }
  }
  if (status !== 500) throw new Error(`GET /boom gave ${status}, want 500`);
  step("GET /boom gave 500");
  const captures = join(app, ".reproit", "captures");
  for (let attempt = 0; attempt < 100 && !id; attempt += 1) {
    const files = existsSync(captures) ? readdirSync(captures).filter((f) => f.endsWith(".json")) : [];
    id = files[0]?.replace(/\.json$/, "");
    if (!id) await new Promise((done) => setTimeout(done, 100));
  }
  if (!id) throw new Error(`no capture in ${captures}`);
  step(`capture ${id} in .reproit/captures`);
} catch (error) {
  console.error(serverErrors);
  throw error;
} finally {
  server.kill();
}

// A check that still fails blocks, so the CLI exits with 1.
const [code, output] = npm("npx", ["--no-install", "reproit", "check", id, "--json"]);
const [result] = JSON.parse(output);
step(`npx reproit check ${id}: ${result.verdict}, sandboxed ${result.sandboxed}, exit ${code} (${result.detail})`);
if (code !== 1) throw new Error(`exit code ${code}, want 1`);
if (result.verdict !== "still_fails") throw new Error(`verdict ${result.verdict}, want still_fails`);
step("PASS");

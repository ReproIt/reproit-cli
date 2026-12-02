// The install test of @reproit/sdk, run in a clean Node.js environment with
// no Rust toolchain. It installs the SDK from a registry into a tiny Express
// app, checks that npm installed only this platform's package, records a
// request that fails, and replays it with `npx reproit check`. `reproit init`
// makes the key pair that seals the capture, and check opens it with the
// private key that init printed.
// examples/install-test.sh runs it on each platform, and
// examples/registry/registry.sh starts the registry.
//
// Usage: node install-test.mjs REGISTRY_URL [WORK_DIR]
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const [registry, base = tmpdir()] = process.argv.slice(2);
if (!/^https?:\/\//.test(registry ?? "")) throw new Error("usage: node install-test.mjs REGISTRY_URL [WORK_DIR]");
mkdirSync(base, { recursive: true });
const app = mkdtempSync(join(base, "reproit-install-"));
const port = 18_000 + Math.floor(Math.random() * 1000);
const windows = process.platform === "win32";

function step(message) {
  console.log(`install-test: ${message}`);
}

// This machine as the SDK names it. A glibc process reports its glibc
// version, and a musl process does not.
function platform() {
  const base = `${process.platform}-${process.arch}`;
  if (process.platform !== "linux") return base;
  return `${base}-${process.report.getReport().header.glibcVersionRuntime ? "gnu" : "musl"}`;
}

/** The size of the files under DIR, in bytes. */
function size(dir) {
  return readdirSync(dir, { recursive: true }).reduce((sum, name) => {
    const stat = statSync(join(dir, name));
    return stat.isFile() ? sum + stat.size : sum;
  }, 0);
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

const npmVersion = npm("npm", ["--version"])[1].trim();
step(`node ${process.version}, npm ${npmVersion}, ${platform()}, app in ${app}`);
const install = ["install", "--no-audit", "--no-fund", "--loglevel=error", `--registry=${registry}`];
const [installed] = npm("npm", [...install, "@reproit/sdk", "express@5"]);
if (installed !== 0) throw new Error(`npm install exited with ${installed}`);
const scope = join(app, "node_modules", "@reproit");
const packages = readdirSync(scope).sort();
step(`installed node_modules/@reproit: ${packages.join(", ")}, ${(size(scope) / 2 ** 20).toFixed(1)} MiB`);
if (packages.join() !== ["sdk", `sdk-${platform()}`].join()) {
  throw new Error(`want only sdk and sdk-${platform()} in node_modules/@reproit`);
}
const [versioned, version] = npm("npx", ["--no-install", "reproit", "--version"]);
if (versioned !== 0) throw new Error(`npx reproit --version exited with ${versioned}`);
step(`npx reproit --version: ${version.trim()}`);
const loaded = spawnSync(
  process.execPath,
  ["--input-type=module", "-e", 'console.log(Object.keys(await import("@reproit/sdk")).join(" "))'],
  { cwd: app, encoding: "utf8" },
);
if (loaded.status !== 0) throw new Error(`import("@reproit/sdk") failed: ${loaded.stderr}`);
step(`import("@reproit/sdk") loaded the addon: ${loaded.stdout.trim()}`);
const [initialized, report] = npm("npx", ["--no-install", "reproit", "init", "--json", "--redact", "$.email"]);
if (initialized !== 0) throw new Error(`npx reproit init exited with ${initialized}`);
const privateKey = JSON.parse(report).private_key;
if (!privateKey?.startsWith("AGE-SECRET-KEY-PQ-1")) throw new Error("reproit init printed no private key");
if (!readFileSync(join(app, "reproit.toml"), "utf8").includes("public_key = \"age1pq1")) {
  throw new Error("reproit init wrote no public key");
}
step("npx reproit init wrote [sink] public_key and printed the private key");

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
  const head = readFileSync(join(captures, `${id}.json`)).subarray(0, 21).toString();
  if (head !== "age-encryption.org/v1") throw new Error(`capture ${id} is not sealed: ${head}`);
  step(`capture ${id} in .reproit/captures, sealed`);
} catch (error) {
  console.error(serverErrors);
  throw error;
} finally {
  server.kill();
}

// The user exports the private key that init printed.
process.env.REPROIT_PRIVATE_KEY = privateKey;
// A check that still fails blocks, so the CLI exits with 1.
const [code, output] = npm("npx", ["--no-install", "reproit", "check", id, "--json"]);
const [result] = JSON.parse(output);
step(`npx reproit check ${id}: ${result.verdict}, sandboxed ${result.sandboxed}, exit ${code} (${result.detail})`);
if (code !== 1) throw new Error(`exit code ${code}, want 1`);
if (result.verdict !== "still_fails") throw new Error(`verdict ${result.verdict}, want still_fails`);
step("PASS");

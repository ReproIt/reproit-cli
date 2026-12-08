// The install test of @reproit/sdk, run in a clean Node.js environment with
// no Rust toolchain. It installs the SDK from a registry into a tiny Express
// app, checks that npm installed only this platform's package, records a
// request that fails, and replays it with
// `npx -p @reproit/sdk reproit check`. `reproit init` makes the key pair
// that seals the capture, and check opens it with the key file that init
// wrote.
// It installs exactly VERSION with an empty npm cache, so no older build of
// the same version can come from a cache. The CLI must print VERSION, and its
// help must list each flag that README.md names (see readmeFlags).
// examples/install-test.sh runs it on each platform with README.md next to
// it, and examples/registry/registry.sh starts the registry.
//
// Usage: node install-test.mjs REGISTRY_URL VERSION [WORK_DIR]
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const usage = "usage: node install-test.mjs REGISTRY_URL VERSION [WORK_DIR]";
const [registry, wanted, base = tmpdir()] = process.argv.slice(2);
if (!/^https?:\/\//.test(registry ?? "")) throw new Error(usage);
if (!/^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$/.test(wanted ?? "")) throw new Error(usage);
mkdirSync(base, { recursive: true });
const app = mkdtempSync(join(base, "reproit-install-"));
// npm and npx get this empty cache from the environment.
process.env.npm_config_cache = join(app, ".npm-cache");
const readme = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "README.md"), "utf8");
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

/**
 * The flags that README.md names, by subcommand. The rule: a command is
 * `reproit X` at the start of a line, after a backtick, or after `$(`. Each
 * `--flag` after it belongs to subcommand X, up to a backtick, a pipe, a
 * comment, or a closing parenthesis. So `reproit init --rotate-key` names
 * --rotate-key of init. `reproit <command> --help` names no subcommand.
 */
function readmeFlags(text) {
  const flags = new Map();
  const command = /(?:^\s*|`|\$\()reproit ([a-z][a-z-]*)([^`|#)\n]*)/gm;
  for (const [, name, rest] of text.matchAll(command)) {
    const names = flags.get(name) ?? new Set();
    for (const [flag] of rest.matchAll(/--[a-z][a-z0-9-]*/g)) names.add(flag);
    flags.set(name, names);
  }
  return flags;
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
const [installed] = npm("npm", [...install, `@reproit/sdk@${wanted}`, "express@5"]);
if (installed !== 0) throw new Error(`npm install exited with ${installed}`);
const scope = join(app, "node_modules", "@reproit");
const packages = readdirSync(scope).sort();
step(`installed node_modules/@reproit: ${packages.join(", ")}, ${(size(scope) / 2 ** 20).toFixed(1)} MiB`);
if (packages.join() !== ["sdk", `sdk-${platform()}`].join()) {
  throw new Error(`want only sdk and sdk-${platform()} in node_modules/@reproit`);
}
for (const name of packages) {
  const { version } = JSON.parse(readFileSync(join(scope, name, "package.json"), "utf8"));
  if (version !== wanted) throw new Error(`@reproit/${name} is ${version}, want ${wanted}`);
}
// The README form, which names the owned package. --no makes the test fail,
// not fetch, when the local install has no CLI (decision 310).
const cli = ["--no", "-p", "@reproit/sdk", "reproit"];
const [versioned, version] = npm("npx", [...cli, "--version"]);
if (versioned !== 0) throw new Error(`npx -p @reproit/sdk reproit --version exited with ${versioned}`);
step(`npx -p @reproit/sdk reproit --version: ${version.trim()}`);
if (!version.includes(wanted)) throw new Error(`npx -p @reproit/sdk reproit --version does not name ${wanted}`);
const missing = [];
for (const [command, flags] of readmeFlags(readme)) {
  const [helped, help] = npm("npx", [...cli, command, "--help"]);
  if (helped !== 0) missing.push(`reproit ${command} (help exited with ${helped})`);
  for (const flag of flags) {
    if (!new RegExp(`${flag}(?![a-z0-9-])`).test(help)) missing.push(`reproit ${command} ${flag}`);
  }
}
if (missing.length > 0) {
  throw new Error(`README.md names what the CLI lacks: ${missing.join(", ")}`);
}
step("npx -p @reproit/sdk reproit <command> --help lists every flag that README.md names");
const loaded = spawnSync(
  process.execPath,
  ["--input-type=module", "-e", 'console.log(Object.keys(await import("@reproit/sdk")).join(" "))'],
  { cwd: app, encoding: "utf8" },
);
if (loaded.status !== 0) throw new Error(`import("@reproit/sdk") failed: ${loaded.stderr}`);
step(`import("@reproit/sdk") loaded the addon: ${loaded.stdout.trim()}`);
const [initialized, report] = npm("npx", [...cli, "init", "--json", "--redact", "$.email"]);
if (initialized !== 0) throw new Error(`npx -p @reproit/sdk reproit init exited with ${initialized}`);
// Init never prints the private key (trial 19). It writes it to a key file
// that only this user can read, and the CLI reads the file.
const { key_file: keyFile, redact_key_file: redactKeyFile } = JSON.parse(report);
if (report.includes("AGE-SECRET-KEY")) throw new Error("reproit init printed a private key");
if (!readFileSync(keyFile ?? "", "utf8").startsWith("AGE-SECRET-KEY-PQ-1")) {
  throw new Error(`reproit init wrote no key file: ${report}`);
}
if (!readFileSync(join(app, "reproit.toml"), "utf8").includes("public_key = \"age1pq1")) {
  throw new Error("reproit init wrote no public key");
}
// The server secret: init writes it to a file and never prints it (trial 23).
// Without it the SDK does not record.
const redactKey = readFileSync(redactKeyFile ?? "", "utf8");
if (!/^[0-9a-f]{64}$/.test(redactKey)) throw new Error(`reproit init wrote no mask key file: ${report}`);
if (report.includes(redactKey)) throw new Error("reproit init printed the mask key");
step(`npx -p @reproit/sdk reproit init wrote [sink] public_key, ${keyFile}, and ${redactKeyFile}`);

const env = {
  ...process.env,
  PORT: String(port),
  REPROIT_MODE: "record",
  REPROIT_REDACT_KEY_FILE: redactKeyFile,
  REPROIT_REVISION: "0123456789abcdef0123456789abcdef01234567",
};
// The app reads one of the two. Both set is an error.
delete env.REPROIT_REDACT_KEY;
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

// The CLI opens the capture with the key file. A check that still fails
// blocks, so the CLI exits with 1.
delete process.env.REPROIT_PRIVATE_KEY;
const [code, output] = npm("npx", [...cli, "check", id, "--json"]);
// The key of this test app only. It is in the user config folder.
rmSync(keyFile, { force: true });
rmSync(redactKeyFile, { force: true });
const [result] = JSON.parse(output);
step(`npx -p @reproit/sdk reproit check ${id}: ${result.verdict}, sandboxed ${result.sandboxed}, exit ${code} (${result.detail})`);
if (code !== 1) throw new Error(`exit code ${code}, want 1`);
if (result.verdict !== "still_fails") throw new Error(`verdict ${result.verdict}, want still_fails`);
step("PASS");

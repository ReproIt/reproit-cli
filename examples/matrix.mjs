// The cross-OS replay matrix, a release check. A capture recorded on one
// system must replay with the same verdict on Linux, macOS, and Windows, in
// strict replay and in seeded replay. Node.js runs it, so Windows needs no
// bash. examples/matrix.sh drives it on several hosts.
//
//   node examples/matrix.mjs keys KEYS_FILE
//   node examples/matrix.mjs record APP --keys KEYS_FILE --out DIR [--revision SHA]
//   node examples/matrix.mjs replay DIR --keys KEYS_FILE
//   node examples/matrix.mjs table FILE...
//
// keys    makes one key pair and mask key with `reproit init`, as
//         examples/test-key.sh does, and writes them to KEYS_FILE. Every host
//         uses this one file, so each host opens the captures of the others.
// record  starts Postgres and Redis (and for todo-axum MinIO and Mailpit) in
//         Docker on loopback ports, starts APP in record mode with a folder
//         sink, sends the planted bug request, waits for the capture, and stops
//         everything. The captures go to DIR/<system>-<APP>.
// replay  replays each capture of each DIR/<system>-<app> folder on this
//         system with `reproit fix <id> --json` (strict) and
//         `reproit check <id> --seeded --json` (seeded). It prints one JSON
//         line for each cell.
// table   prints the matrix of the replay lines. It exits with 1 when a cell
//         is missing, or differs from the expected verdict and has no label
//         in KNOWN.
//
// APP is todo-axum or bench-fastify. The Cargo target folder is
// CARGO_TARGET_DIR, else target/ in the repository. Each wait has a limit.
import { spawn, spawnSync } from "node:child_process";
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const EXAMPLES = dirname(fileURLToPath(import.meta.url));
const ROOT = resolve(EXAMPLES, "..");
const WINDOWS = process.platform === "win32";
const EXE = WINDOWS ? ".exe" : "";
const TARGET = resolve(process.env.CARGO_TARGET_DIR ?? join(ROOT, "target"));
const REPROIT = join(TARGET, "debug", `reproit${EXE}`);
const SYSTEM = { linux: "linux", darwin: "macos", win32: "windows" }[process.platform];
const SYSTEMS = ["linux", "macos", "windows"];
const MODES = ["strict", "seeded"];
const EXPECTED = { strict: "still_fails", seeded: "still_fails" };

const MINUTE_MS = 60_000;
const BUILD_TIMEOUT_MS = 60 * MINUTE_MS;
const SERVICE_TIMEOUT_MS = 3 * MINUTE_MS;
const APP_START_TIMEOUT_MS = 2 * MINUTE_MS;
const CAPTURE_TIMEOUT_MS = MINUTE_MS;
const APP_STOP_TIMEOUT_MS = 20_000;
// Seeded replay can pull the store images the first time.
const CELL_TIMEOUT_MS = 10 * MINUTE_MS;
const DETAIL_CHARS = 300;

// Cells whose verdict differs from EXPECTED for a known reason of one
// system. A label matches only its own detail text, so a new failure in the
// same cell still fails the table.
const KNOWN = [
  {
    replay: "windows",
    mode: "seeded",
    verdict: "unsupported",
    detail: "seeded replay does not run on Windows (decision 97)",
    reason:
      "seeded replay on Windows needs the replay channel of decision 338, which is not merged yet",
  },
];

// The services, as examples/services/compose.yml defines them, each on a
// free loopback port that Docker picks.
const SERVICES = {
  postgres: {
    image: "postgres:17-alpine",
    port: 5432,
    env: { POSTGRES_USER: "todo", POSTGRES_PASSWORD: "todo-dev-password", POSTGRES_DB: "todo" },
    // Over TCP: during initdb the server listens only on its socket.
    ready: ["pg_isready", "-U", "todo", "-h", "127.0.0.1"],
  },
  redis: { image: "redis:7-alpine", port: 6379, ready: ["redis-cli", "ping"] },
  minio: {
    image: "minio/minio:latest",
    port: 9000,
    args: ["server", "/data"],
    env: { MINIO_ROOT_USER: "todo-access", MINIO_ROOT_PASSWORD: "todo-secret-key" },
    readyPath: "/minio/health/live",
  },
  mailpit: { image: "axllent/mailpit:v1.27", port: 8025, readyPath: "/livez" },
};

const APPS = {
  // Bug D: an old coupon has a NULL discount, and the route panics.
  "todo-axum": {
    services: ["postgres", "redis", "minio", "mailpit"],
    build: () => cargo(["build", "-p", "reproit-cli", "-p", "todo-axum"]),
    binary: () => join(TARGET, "debug", `todo-axum${EXE}`),
    start: (app) => [app.binary(), []],
    env: (urls) => ({
      DATABASE_URL: `postgres://todo:todo-dev-password@${urls.postgres}/todo`,
      REDIS_URL: `redis://${urls.redis}`,
      S3_ENDPOINT: `http://${urls.minio}`,
      S3_BUCKET: "attachments",
      S3_REGION: "us-east-1",
      S3_ACCESS_KEY: "todo-access",
      S3_SECRET_KEY: "todo-secret-key",
      MAIL_URL: `http://${urls.mailpit}`,
      JWT_SECRET: "matrix-jwt-secret-of-the-test-run",
    }),
    request: {
      method: "POST",
      path: "/coupons/apply",
      body: { code: "LEGACY", amount: 100, email: "matrix@example.test" },
    },
  },
  // The /price bug: an item with no cached discount gives null.
  "bench-fastify": {
    services: ["postgres", "redis"],
    build: buildFastify,
    start: () => [process.execPath, ["src/server.ts"]],
    env: (urls) => ({
      DATABASE_URL: `postgres://todo:todo-dev-password@${urls.postgres}/todo`,
      REDIS_URL: `redis://${urls.redis}`,
      // The app needs it at start. The bug route makes no outbound call.
      PAYMENTS_URL: "http://127.0.0.1:9",
    }),
    request: { method: "GET", path: "/price/1" },
  },
};

// Cleanups run in reverse order at exit, also after Ctrl-C.
const cleanups = [];
function cleanup() {
  while (cleanups.length > 0) {
    try {
      cleanups.pop()();
    } catch (error) {
      console.error(`matrix: cleanup failed: ${error.message}`);
    }
  }
}
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.on(signal, () => {
    cleanup();
    process.exit(130);
  });
}

function log(message) {
  console.error(`matrix: ${message}`);
}

function fail(message) {
  throw new Error(message);
}

/** Runs a command to its end with a limit. Throws unless it exits with 0 or `allowFailure`. */
function run(
  command,
  args,
  { cwd = ROOT, env = process.env, timeoutMs = MINUTE_MS, allowFailure = false } = {},
) {
  // npm is a .cmd file on Windows, which only a shell can start.
  const shell = WINDOWS && command === "npm";
  const result = spawnSync(command, args, {
    cwd,
    env,
    timeout: timeoutMs,
    encoding: "utf8",
    shell,
    maxBuffer: 64 << 20,
  });
  const text = `${command} ${args.join(" ")}`;
  if (result.error) fail(`${text}: ${result.error.message}`);
  if (result.status !== 0 && !allowFailure) {
    const end = result.status ?? result.signal;
    fail(`${text} exited with ${end}: ${tail(result.stderr || result.stdout)}`);
  }
  return result;
}

function tail(text, chars = DETAIL_CHARS) {
  const trimmed = (text ?? "").trim();
  return trimmed.length <= chars ? trimmed : `...${trimmed.slice(-chars)}`;
}

function cargo(args) {
  log(`cargo ${args.join(" ")}`);
  run("cargo", args, { timeoutMs: BUILD_TIMEOUT_MS });
}

function buildFastify() {
  cargo(["build", "-p", "reproit-cli", "-p", "reproit-node"]);
  const sdk = join(ROOT, "sdk-ts");
  run(process.execPath, ["scripts/copy-native.mjs"], { cwd: sdk });
  if (!existsSync(join(sdk, "node_modules")))
    run("npm", ["install", "--silent"], { cwd: sdk, timeoutMs: 10 * MINUTE_MS });
  run("npm", ["run", "--silent", "build"], { cwd: sdk, timeoutMs: 10 * MINUTE_MS });
  run("npm", ["install", "--silent"], {
    cwd: join(EXAMPLES, "bench-fastify"),
    timeoutMs: 10 * MINUTE_MS,
  });
}

function readKeys(file) {
  const keys = JSON.parse(readFileSync(file, "utf8"));
  if (!/^age1pq1[0-9a-z]+$/.test(keys.public_key ?? "")) fail(`${file}: no valid public_key`);
  if (!keys.private_key) fail(`${file}: no private_key`);
  if ((keys.redact_key ?? "").length < 32) fail(`${file}: no redact_key of 32 or more characters`);
  return keys;
}

/** The environment of a CLI call: the private key, and never in the app. */
function cliEnv(keys, revision) {
  return {
    ...process.env,
    REPROIT_PRIVATE_KEY: keys.private_key,
    REPROIT_REDACT_KEY: keys.redact_key,
    REPROIT_REVISION: revision,
  };
}

function makeKeys(file) {
  if (!existsSync(REPROIT)) fail(`${REPROIT} is missing: run cargo build -p reproit-cli`);
  const work = mkdtempSync(join(tmpdir(), "reproit-matrix-keys-"));
  cleanups.push(() => rmSync(work, { recursive: true, force: true }));
  // A package.json project with no entry file: init writes only reproit.toml
  // and .gitignore there.
  writeFileSync(join(work, "package.json"), '{"name":"keygen","private":true}\n');
  const out = run(REPROIT, ["init", "--json", "--redact", "$.email", "--dir", work]).stdout;
  const report = JSON.parse(out);
  const toml = readFileSync(join(work, "reproit.toml"), "utf8");
  const publicKey = /^public_key = "(age1pq1[0-9a-z]+)"$/m.exec(toml)?.[1];
  // A run key goes in the key file of this run only. The user config folder
  // keeps no key of a test run.
  const take = (path) => {
    if (!path || !existsSync(path)) fail(`reproit init wrote no key file: ${out}`);
    const value = readFileSync(path, "utf8").trim();
    rmSync(path, { force: true });
    return value;
  };
  const keys = {
    public_key: publicKey,
    private_key: take(report.key_file),
    redact_key: take(report.redact_key_file),
  };
  mkdirSync(dirname(resolve(file)), { recursive: true });
  writeFileSync(file, `${JSON.stringify(keys)}\n`, { mode: 0o600 });
  readKeys(file);
  log(`wrote the key pair and the mask key to ${file}`);
}

/**
 * Points the app's reproit.toml at the sink folder and the public key, and
 * names the app binary that this host built. Restores the file at exit.
 */
function sealConfig(appDir, sinkDir, keys, binary) {
  const file = join(appDir, "reproit.toml");
  const committed = readFileSync(file, "utf8");
  cleanups.push(() => writeFileSync(file, committed));
  // A relative path, so a Windows drive letter never reads as a URL scheme.
  let url = relative(appDir, sinkDir).replaceAll("\\", "/");
  if (!url.startsWith(".")) url = `./${url}`;
  const lines = [];
  let table = "";
  for (const line of committed.split(/\r?\n/)) {
    const header = /^\[([^\]]+)\]\s*$/.exec(line);
    if (header) table = header[1];
    if (table === "sink") continue;
    if (table === "app" && binary && /^start\s*=/.test(line)) {
      lines.push(`start = "'${binary.replaceAll("\\", "/")}'"`);
      continue;
    }
    lines.push(line);
  }
  lines.push("", "[sink]", `url = "${url}"`, `public_key = "${keys.public_key}"`, "");
  writeFileSync(file, lines.join("\n"));
  // The spool holds captures sealed to the key of an earlier run.
  rmSync(join(appDir, ".reproit", "journal", "spool"), { recursive: true, force: true });
}

async function freePort() {
  const server = createServer();
  await new Promise((done, failed) => server.listen(0, "127.0.0.1", done).on("error", failed));
  const { port } = server.address();
  await new Promise((done) => server.close(done));
  return port;
}

async function until(what, timeoutMs, check) {
  const deadline = Date.now() + timeoutMs;
  for (;;) {
    const value = await check().catch(() => undefined);
    if (value) return value;
    if (Date.now() > deadline) fail(`${what} after ${timeoutMs / 1000} s`);
    await sleep(500);
  }
}

/** Starts the services in Docker, each removed at exit. Returns host:port by name. */
async function startServices(names) {
  const urls = {};
  for (const name of names) {
    const service = SERVICES[name];
    const container = `reproit-matrix-${process.pid}-${name}`;
    const env = Object.entries(service.env ?? {}).flatMap(([key, value]) => [
      "-e",
      `${key}=${value}`,
    ]);
    const args = [
      "run",
      "-d",
      "--name",
      container,
      "--label",
      "reproit.matrix=1",
      "-p",
      `127.0.0.1::${service.port}`,
    ];
    cleanups.push(() => run("docker", ["rm", "-f", "-v", container], { allowFailure: true }));
    run("docker", [...args, ...env, service.image, ...(service.args ?? [])], {
      timeoutMs: 10 * MINUTE_MS,
    });
    const mapped = run("docker", ["port", container, `${service.port}/tcp`])
      .stdout.trim()
      .split(/\r?\n/)[0];
    const port = mapped.slice(mapped.lastIndexOf(":") + 1);
    urls[name] = `127.0.0.1:${port}`;
    await until(`${name} was not ready`, SERVICE_TIMEOUT_MS, async () => {
      if (service.ready)
        return (
          run("docker", ["exec", container, ...service.ready], { allowFailure: true }).status === 0
        );
      const response = await fetch(`http://${urls[name]}${service.readyPath}`, {
        signal: AbortSignal.timeout(5000),
      });
      return response.status < 500;
    });
    log(`${name} is ready on ${urls[name]}`);
  }
  return urls;
}

/** The capture IDs in the sink of the app, as `reproit bugs` lists them. */
function captures(appDir, env, filter = () => true) {
  const result = run(REPROIT, ["bugs", "--captures", "--json"], {
    cwd: appDir,
    env,
    allowFailure: true,
  });
  if (result.status !== 0) return [];
  return JSON.parse(result.stdout).filter(filter);
}

async function stopApp(child) {
  if (child.exitCode !== null || child.signalCode !== null) return;
  const ended = new Promise((done) => child.once("exit", done));
  // SIGTERM drains the capture uploads. Windows has no SIGTERM, and the
  // capture is in the sink before the stop.
  child.kill(WINDOWS ? undefined : "SIGTERM");
  const result = await Promise.race([ended, sleep(APP_STOP_TIMEOUT_MS).then(() => "timeout")]);
  if (result === "timeout") {
    child.kill("SIGKILL");
    fail(`the app did not stop in ${APP_STOP_TIMEOUT_MS / 1000} s after SIGTERM`);
  }
}

async function record(appName, keysFile, outDir, revision) {
  const app =
    APPS[appName] ?? fail(`unknown app ${appName}: use ${Object.keys(APPS).join(" or ")}`);
  const keys = readKeys(keysFile);
  const appDir = join(EXAMPLES, appName);
  const sinkDir = resolve(outDir, `${SYSTEM}-${appName}`);
  process.env.REPROIT_REVISION = revision;
  app.build();
  if (!existsSync(REPROIT)) fail(`${REPROIT} is missing after the build`);
  rmSync(sinkDir, { recursive: true, force: true });
  mkdirSync(sinkDir, { recursive: true });
  sealConfig(appDir, sinkDir, keys, app.binary?.());
  const urls = await startServices(app.services);
  const port = await freePort();
  const [command, args] = app.start(app);
  const { REPROIT_PRIVATE_KEY: _, ...base } = process.env;
  const env = {
    ...base,
    ...app.env(urls),
    REPROIT_MODE: "record",
    PORT: String(port),
    REPROIT_REVISION: revision,
    REPROIT_REDACT_KEY: keys.redact_key,
  };
  const output = [];
  const child = spawn(command, args, { cwd: appDir, env, stdio: ["ignore", "pipe", "pipe"] });
  child.stdout.on("data", (chunk) => output.push(chunk));
  child.stderr.on("data", (chunk) => output.push(chunk));
  const appLog = () => tail(Buffer.concat(output).toString("utf8"), 1500);
  cleanups.push(() => child.kill("SIGKILL"));
  const baseUrl = `http://127.0.0.1:${port}`;
  try {
    await until("the app did not start", APP_START_TIMEOUT_MS, async () => {
      if (child.exitCode !== null) fail(`the app exited with ${child.exitCode}`);
      return (await fetch(`${baseUrl}/health`, { signal: AbortSignal.timeout(5000) })).ok;
    });
    const { method, path, body } = app.request;
    const response = await fetch(`${baseUrl}${path}`, {
      method,
      headers: body ? { "content-type": "application/json" } : {},
      body: body ? JSON.stringify(body) : undefined,
      signal: AbortSignal.timeout(30_000),
    });
    if (response.status !== 500)
      fail(`${method} ${path} answered ${response.status}, want 500: ${await response.text()}`);
    log(`${method} ${path} answered 500`);
    const cli = cliEnv(keys, revision);
    const failure = (capture) => capture.label === "failure";
    await until(
      "no failure capture",
      CAPTURE_TIMEOUT_MS,
      async () => captures(appDir, cli, failure).length > 0,
    );
    await stopApp(child);
    const found = captures(appDir, cli, failure);
    const meta = {
      system: SYSTEM,
      app: appName,
      revision,
      captures: found.map((capture) => capture.id),
      routes: found.map((c) => c.route),
    };
    writeFileSync(join(sinkDir, "matrix.json"), `${JSON.stringify(meta, null, 2)}\n`);
    log(`recorded ${meta.captures.join(", ")} (${meta.routes.join(", ")}) to ${sinkDir}`);
  } catch (error) {
    throw new Error(`${error.message}\napp log:\n${appLog()}`);
  }
}

/** One replay cell: the verdict and the detail of `fix` (strict) or `check --seeded`. */
function replayCell(appDir, env, id, mode) {
  const args = mode === "strict" ? ["fix", id, "--json"] : ["check", id, "--seeded", "--json"];
  const command = `reproit ${args.join(" ")}`;
  const result = spawnSync(REPROIT, args, {
    cwd: appDir,
    env,
    timeout: CELL_TIMEOUT_MS,
    encoding: "utf8",
    maxBuffer: 64 << 20,
  });
  if (result.error)
    return { command, verdict: "error", seeded: null, detail: result.error.message };
  let report;
  try {
    const parsed = JSON.parse(result.stdout);
    report = Array.isArray(parsed) ? parsed[0] : parsed;
  } catch {
    report = undefined;
  }
  if (!report?.verdict) {
    return {
      command,
      verdict: "error",
      seeded: null,
      detail: tail(`exit ${result.status}: ${result.stdout} ${result.stderr}`),
    };
  }
  return {
    command,
    verdict: report.verdict,
    seeded: report.seeded,
    detail: tail(report.detail ?? report.error ?? ""),
  };
}

function replay(dir, keysFile) {
  const keys = readKeys(keysFile);
  const folders = readdirSync(dir)
    .filter((name) => existsSync(join(dir, name, "matrix.json")))
    .map((name) => ({
      sinkDir: resolve(dir, name),
      meta: JSON.parse(readFileSync(join(dir, name, "matrix.json"), "utf8")),
    }));
  if (folders.length === 0) fail(`no <system>-<app>/matrix.json in ${dir}`);
  const built = new Set();
  for (const { sinkDir, meta } of folders) {
    const app = APPS[meta.app] ?? fail(`${sinkDir}: unknown app ${meta.app}`);
    const env = cliEnv(keys, meta.revision);
    process.env.REPROIT_REVISION = meta.revision;
    if (!built.has(meta.app)) {
      app.build();
      built.add(meta.app);
    }
    const appDir = join(EXAMPLES, meta.app);
    // Each folder is its own sink, so each seal is undone before the next.
    const restoreFrom = cleanups.length;
    sealConfig(appDir, sinkDir, keys, app.binary?.());
    for (const id of meta.captures) {
      for (const mode of MODES) {
        log(`replay ${meta.system} ${meta.app} ${id} ${mode}`);
        const cell = replayCell(appDir, env, id, mode);
        const line = { recorded: meta.system, replay: SYSTEM, app: meta.app, mode, id, ...cell };
        console.log(JSON.stringify(line));
      }
    }
    while (cleanups.length > restoreFrom) cleanups.pop()();
  }
}

/** The verdict that a cell shows: a seeded result in a strict cell is not strict. */
function shown(cell) {
  if (cell.verdict === "error") return "error";
  const seeded = cell.seeded === true;
  return seeded === (cell.mode === "seeded")
    ? cell.verdict
    : `${cell.verdict} (${seeded ? "seeded" : "strict"})`;
}

function table(files) {
  const cells = files.flatMap((file) =>
    readFileSync(file, "utf8")
      .split(/\r?\n/)
      .filter((line) => line.startsWith("{"))
      .map((line) => JSON.parse(line)),
  );
  const apps = [...new Set(cells.map((cell) => cell.app))].sort();
  const present = new Set(cells.flatMap((cell) => [cell.recorded, cell.replay]));
  const systems = SYSTEMS.filter((system) => present.has(system));
  const columns = systems.flatMap((replaySystem) => MODES.map((mode) => ({ replaySystem, mode })));
  const head = [
    "app",
    "recorded",
    ...columns.map(({ replaySystem, mode }) => `${replaySystem} ${mode}`),
  ];
  const rows = [head];
  const problems = [];
  const labels = [];
  for (const app of apps) {
    for (const recorded of systems) {
      const row = [app, recorded];
      for (const { replaySystem, mode } of columns) {
        const found = cells.filter(
          (c) =>
            c.app === app &&
            c.recorded === recorded &&
            c.replay === replaySystem &&
            c.mode === mode,
        );
        if (found.length === 0) {
          row.push("missing");
          problems.push({
            app,
            recorded,
            replay: replaySystem,
            mode,
            verdict: "missing",
            detail: "no replay line",
            command: "",
          });
          continue;
        }
        const verdicts = [];
        for (const cell of found) {
          const verdict = shown(cell);
          if (verdict === EXPECTED[mode]) {
            verdicts.push(verdict);
            continue;
          }
          const known = KNOWN.find(
            (k) =>
              k.replay === cell.replay &&
              k.mode === mode &&
              k.verdict === verdict &&
              cell.detail.includes(k.detail),
          );
          if (known) {
            verdicts.push(`${verdict}*`);
            labels.push(`${app} ${recorded} on ${replaySystem} ${mode}: ${known.reason}`);
          } else {
            verdicts.push(`${verdict}!`);
            problems.push({ ...cell, verdict });
          }
        }
        row.push(verdicts.join(","));
      }
      rows.push(row);
    }
  }
  const widths = head.map((_, i) => Math.max(...rows.map((row) => row[i].length)));
  for (const row of rows)
    console.log(
      row
        .map((text, i) => text.padEnd(widths[i]))
        .join("  ")
        .trimEnd(),
    );
  const expected = MODES.map((mode) => `${EXPECTED[mode]} (${mode})`).join(", ");
  console.log(`\nexpected: ${expected}. * a known label, ! a failing cell.`);
  for (const label of [...new Set(labels)]) console.log(`* ${label}`);
  for (const problem of problems) {
    const { app, recorded, replay, mode, verdict } = problem;
    console.log(`! ${app} ${recorded} on ${replay} ${mode}: ${verdict}`);
    if (problem.command) console.log(`  command: ${problem.command} (capture ${problem.id})`);
    console.log(`  detail: ${problem.detail}`);
  }
  return problems.length === 0 ? 0 : 1;
}

function option(args, name) {
  const at = args.indexOf(name);
  if (at < 0) return undefined;
  const value = args[at + 1];
  if (!value || value.startsWith("--")) fail(`${name} needs a value`);
  args.splice(at, 2);
  return value;
}

function revisionOf(args) {
  const revision =
    option(args, "--revision") ??
    process.env.REPROIT_REVISION ??
    run("git", ["rev-parse", "HEAD"], { allowFailure: true }).stdout?.trim();
  if (!/^[0-9a-f]{7,40}$/.test(revision ?? ""))
    fail("no revision: pass --revision SHA or set REPROIT_REVISION");
  return revision;
}

const USAGE = [
  "usage: node examples/matrix.mjs keys FILE",
  "  | record APP --keys FILE --out DIR [--revision SHA]",
  "  | replay DIR --keys FILE | table FILE...",
].join("\n");

async function main() {
  const [command, ...args] = process.argv.slice(2);
  if (!SYSTEM) fail(`no matrix system for ${process.platform}`);
  switch (command) {
    case "keys":
      if (args.length !== 1) fail(USAGE);
      makeKeys(args[0]);
      return 0;
    case "record": {
      const keys = option(args, "--keys");
      const out = option(args, "--out");
      const revision = revisionOf(args);
      if (args.length !== 1 || !keys || !out) fail(USAGE);
      await record(args[0], keys, out, revision);
      return 0;
    }
    case "replay": {
      const keys = option(args, "--keys");
      if (args.length !== 1 || !keys) fail(USAGE);
      replay(args[0], keys);
      return 0;
    }
    case "table":
      if (args.length === 0) fail(USAGE);
      return table(args);
    default:
      fail(USAGE);
  }
}

try {
  process.exitCode = await main();
} catch (error) {
  console.error(`matrix: FAIL ${error.message}`);
  process.exitCode = 2;
} finally {
  cleanup();
}

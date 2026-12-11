// Decision 292 (trial 27): `Fastify({ logger: true })` logs with the pino of
// Fastify's own dependency. When the app's pino has another version, npm
// puts Fastify's copy in node_modules/fastify/node_modules, and the hook on
// the app's pino did not see it: a customer email was printed as it was, and
// a route that logged an error and answered 200 made no capture. The app
// here is an ESM or CJS file outside the SDK's directory, as an app is.
// Needs `npm run build:native`.
import assert from "node:assert/strict";
import { type ChildProcess, spawn } from "node:child_process";
import { cpSync, existsSync, mkdirSync, readdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { identity, openSealed, sinkKey } from "./keys.ts";
import { appPort } from "./port.ts";
import { killApp, tempDir } from "./project.ts";

import { install, LIBRARIES } from "../src/hooks/log.ts";
import { fastify } from "../src/middleware/fastify.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");
const EMAIL = "nora.trial@example.invalid";
const MASKED = /"email":"redacted-[0-9a-f]{32}@redacted\.invalid"/;
const ROUTES = ["/request-log", "/app-log", "/child-log"];
const WAIT_MS = 30_000;
const POLL_MS = 50;

/** A node_modules in `dir` with the SDK's packages, each a link, except the
 * `copies`: real copies, so a package can get its own nested pino. */
function modulesIn(dir: string, copies: string[] = []): string {
  const modules = join(dir, "node_modules");
  mkdirSync(modules);
  for (const name of readdirSync(join(sdk, "node_modules"))) {
    if (name.startsWith(".")) continue;
    const [from, to] = [join(sdk, "node_modules", name), join(modules, name)];
    if (copies.includes(name)) cpSync(from, to, { recursive: true });
    else symlinkSync(from, to, "junction");
  }
  return modules;
}

/** A second copy of a logger in `parent`'s node_modules, as npm installs a
 * second version. */
function nestedCopy(parent: string, name = "pino"): string {
  const copy = join(parent, "node_modules", name);
  cpSync(join(sdk, "node_modules", name), copy, { recursive: true });
  return copy;
}

/** A pino logger that writes to the returned lines. */
function toLines(pino: unknown): { logger: Logger; lines: string[] } {
  const lines: string[] = [];
  const stream = new PassThrough();
  stream.on("data", (chunk: Buffer) => lines.push(chunk.toString()));
  const logger = (pino as (options: object, stream: PassThrough) => Logger)({ base: null, timestamp: false }, stream);
  return { logger, lines };
}

interface Logger {
  info(fields: object, message: string): void;
  child(bindings: object): Logger;
}

install({ notes: true, masks: true });
// The loggers loaded above: the SDK hooks a loaded logger at once (decision 357).
for (const [, hook] of LIBRARIES) hook(createRequire(import.meta.url));

void test("a nested copy of pino is hooked when require resolves it", () => {
  const modules = modulesIn(tempDir("reproit-pino-copy-"), ["fastify"]);
  const copy = nestedCopy(join(modules, "fastify"));
  const fromFastify = createRequire(join(modules, "fastify", "fastify.js"));
  assert.equal(fromFastify.resolve("pino"), join(copy, "pino.js"));
  const { logger, lines } = toLines(fromFastify("pino"));
  logger.child({ part: "billing" }).info({ email: EMAIL }, "signed up");
  assert.match(lines[0] ?? "", MASKED);
});

void test("a nested copy of winston is hooked when require resolves it", () => {
  const modules = modulesIn(tempDir("reproit-winston-copy-"));
  const copy = nestedCopy(join(modules, "lib"), "winston");
  const fromLib = createRequire(join(modules, "lib", "index.js"));
  assert.equal(dirname(dirname(fromLib.resolve("winston"))), copy);
  const winston = fromLib("winston") as typeof import("winston");
  const stream = new PassThrough({ objectMode: true });
  const printed: unknown[] = [];
  stream.on("data", (info: Record<symbol, unknown>) => printed.push(info[Symbol.for("message")]));
  const logger = winston.createLogger({ format: winston.format.json(), transports: [new winston.transports.Stream({ stream })] });
  logger.info("signed up", { email: EMAIL });
  assert.match(String(printed[0]), MASKED);
});

void test("the Fastify plugin hooks the pino of the app's logger, also a copy no require resolved", async () => {
  const modules = modulesIn(tempDir("reproit-pino-plugin-"));
  // Loaded by its path, so only the plugin can find this copy.
  const copy = nestedCopy(join(modules, "lib"));
  const load = createRequire(import.meta.url);
  const { logger, lines } = toLines(load(join(copy, "pino.js")));
  logger.info({ email: EMAIL }, "before");
  const Fastify = load(join(modules, "fastify")) as (options: object) => {
    register(plugin: unknown): Promise<unknown>;
    close(): Promise<void>;
  };
  const app = Fastify({ loggerInstance: logger });
  await app.register(fastify);
  logger.child({ part: "billing" }).info({ email: EMAIL }, "after");
  await app.close();
  assert.ok(lines[0]?.includes(EMAIL), "the copy was not hooked before the plugin");
  assert.match(lines[1] ?? "", MASKED);
});

/** The trial 27 app: the logger of Fastify, the plugin registered after it,
 * and routes that log an error and answer 200. */
function appSource(cjs: boolean): string {
  // CJS requires a path, ESM imports a URL.
  const where = (file: string): string => (cjs ? join(sdk, "src", file) : pathToFileURL(join(sdk, "src", file)).href);
  const [register, index] = [where("register.ts"), where("index.ts")];
  const head = cjs
    ? `require(${JSON.stringify(register)});\nconst reproit = require(${JSON.stringify(index)});\n` +
      'const Fastify = require("fastify");\n'
    : `import ${JSON.stringify(register)};\nimport * as reproit from ${JSON.stringify(index)};\n` +
      'import Fastify from "fastify";\n';
  const body = `const email = ${JSON.stringify(EMAIL)};
async function main() {
  const app = Fastify({ logger: true });
  await app.register(reproit.fastify);
  app.get("/request-log", async (request) => {
    request.log.error({ email }, "vendor response decode failed");
    return { ok: true };
  });
  app.get("/app-log", async () => {
    app.log.error({ email }, "app log failed");
    return { ok: true };
  });
  app.get("/child-log", async (request) => {
    request.log.child({ part: "billing" }).error({ email }, "child log failed");
    return { ok: true };
  });
  await app.listen({ host: "127.0.0.1", port: Number(process.env.PORT ?? "0") });
}
main();
`;
  return `${head}${body}`;
}

/** The app in a project of its own. With `nested`, Fastify has its own copy
 * of pino. */
function layout(cjs: boolean, nested: boolean): { app: string; cwd: string } {
  const cwd = tempDir("reproit-fastify-log-");
  const modules = modulesIn(cwd, ["fastify"]);
  if (nested) nestedCopy(join(modules, "fastify"));
  const app = join(cwd, cjs ? "server.cjs" : "server.mjs");
  writeFileSync(app, appSource(cjs));
  writeFileSync(join(cwd, "reproit.toml"), `[app]\nstart = "node ${app.replaceAll("\\", "/")}"\n\n[sink]\nurl = "store"\n${sinkKey}`);
  return { app, cwd };
}

function files(dir: string): string[] {
  if (!existsSync(dir)) return [];
  return readdirSync(dir, { recursive: true, encoding: "utf8" }).map((name) => join(dir, name)).filter((path) => path.endsWith(".json"));
}

interface Stored {
  target: { name: string };
  expected: { error: { error_type: string } | null };
}

/** Waits until `done` or the limit. */
async function until(done: () => boolean): Promise<void> {
  const deadline = performance.now() + WAIT_MS;
  while (!done() && performance.now() < deadline) await new Promise((resolve) => setTimeout(resolve, POLL_MS));
}

/** The captures in the store once there are `count`, or at the limit. */
async function captures(cwd: string, count: number): Promise<Stored[]> {
  await until(() => files(join(cwd, "store")).length >= count);
  const stored = files(join(cwd, "store"));
  return Promise.all(stored.map(async (path) => JSON.parse(await openSealed(readFileSync(path), identity)) as Stored));
}

async function record(cjs: boolean, nested: boolean): Promise<{ stdout: string; stored: Stored[] }> {
  const { app, cwd } = layout(cjs, nested);
  const listen = appPort(cwd);
  const env = { ...process.env, ...listen.env, REPROIT_REVISION: "abcdef0", REPROIT_MODE: "record", REPROIT_JOURNAL_DIR: join(cwd, "journal") };
  const child: ChildProcess = spawn(process.execPath, [app], { cwd, env, stdio: ["ignore", "pipe", "pipe"] });
  let stdout = "";
  let stderr = "";
  child.stdout?.on("data", (chunk: Buffer) => (stdout += chunk.toString()));
  child.stderr?.on("data", (chunk: Buffer) => (stderr += chunk.toString()));
  try {
    const port = await listen.port(child).catch((error: Error) => {
      throw new Error(`${error.message}: ${stderr}`);
    });
    for (const route of ROUTES) {
      const response = await fetch(`http://127.0.0.1:${port}${route}`);
      assert.equal(response.status, 200, stderr);
    }
    const stored = await captures(cwd, ROUTES.length);
    await until(() => stdout.split("failed").length > ROUTES.length);
    return { stdout, stored };
  } finally {
    await killApp(child);
  }
}

for (const cjs of [false, true]) {
  for (const nested of [true, false]) {
    const name = `${cjs ? "CJS" : "ESM"}, ${nested ? "a nested pino in Fastify" : "one pino"}`;
    void test(`${name}: Fastify's logger and its children are masked and note error logs`, async () => {
      const { stdout, stored } = await record(cjs, nested);
      const lines = stdout.split("\n").filter((line) => line.includes("failed"));
      const masked = lines.map((line) => MASKED.test(line));
      const summary = stored.map((capture) => `${capture.target.name} ${capture.expected.error?.error_type}`).sort();
      const want = { raw: false, masked: ROUTES.map(() => true), captures: ROUTES.map((route) => `GET ${route} error_log`).sort() };
      assert.deepEqual({ raw: stdout.includes(EMAIL), masked, captures: summary }, want, stdout);
    });
  }
}

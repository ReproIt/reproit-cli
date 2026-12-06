// Error-level logs as failures (decision 86). App code here is a module in a
// temporary directory: every file under sdk-ts is the SDK's own, and its
// frames are never the app's. Needs `npm run build:native`.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { PassThrough } from "node:stream";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

// For REPROIT_REDACT_KEY: the fixture records, and record mode needs it.
import "./keys.ts";
import { tempDir } from "./project.ts";

import pino from "pino";
import winston from "winston";

import { install } from "../src/hooks/log.ts";
import { failureFor, newContext, operations, type OpContext } from "../src/mode.ts";

const here = dirname(fileURLToPath(import.meta.url));
const dir = tempDir("reproit-log-");
const APP = "export function fromApp(work) { return work(); }\n";
writeFileSync(join(dir, "app.mjs"), APP);
// A library the app installed: not app code either.
mkdirSync(join(dir, "node_modules", "lib"), { recursive: true });
writeFileSync(join(dir, "node_modules", "lib", "index.mjs"), APP);

type Caller = (work: () => void) => void;
const { fromApp } = (await import(pathToFileURL(join(dir, "app.mjs")).href)) as { fromApp: Caller };
const { fromApp: fromLibrary } = (await import(pathToFileURL(join(dir, "node_modules", "lib", "index.mjs")).href)) as { fromApp: Caller };

install(createRequire(import.meta.url));

/** Runs `log` in a fresh operation and returns what it noted. */
function logged(log: () => void, caller: Caller = fromApp): OpContext["logged"] {
  const context = newContext("h1", "POST /todos/import");
  operations.run(context, () => caller(log));
  return context.logged;
}

/** Runs `work` with stderr captured, and returns what it wrote. */
function stderrOf(work: () => void): string {
  let written = "";
  const capture = (chunk: string | Uint8Array): boolean => {
    written += chunk.toString();
    return true;
  };
  // An own property shadows the stream's write, and deleting it restores it.
  Object.defineProperty(process.stderr, "write", { value: capture, configurable: true, writable: true });
  try {
    work();
  } finally {
    delete (process.stderr as { write?: unknown }).write;
  }
  return written;
}

void test("console.error from app code marks the operation, and the output does not change", () => {
  let noted: OpContext["logged"] = null;
  const output = stderrOf(() => {
    noted = logged(() => {
      console.error("import skipped a todo: %s", "bad_title");
      console.error("second");
    });
  });
  assert.equal(output, "import skipped a todo: bad_title\nsecond\n");
  assert.ok(noted);
  const identity = noted as NonNullable<OpContext["logged"]>;
  assert.equal(identity.error_type, "error_log");
  assert.equal(identity.route, "POST /todos/import");
  assert.equal(identity.message, "import skipped a todo: bad_title");
  assert.match(identity.frame, /app\.mjs:1$/);
});

void test("console.error is not noted outside an operation, from SDK code, or from a library", () => {
  stderrOf(() => {
    fromApp(() => console.error("outside"));
    assert.equal(logged(() => console.error("from the SDK"), (work) => work()), null);
    assert.equal(logged(() => console.error("from a library"), fromLibrary), null);
  });
});

void test("a log message is cut at 1,000 characters", () => {
  stderrOf(() => {
    assert.equal(logged(() => console.error("x".repeat(5_000)))?.message.length, 1_000);
  });
});

void test("pino: error and fatal from app code mark the operation, also from a child logger", () => {
  const stream = new PassThrough();
  const lines: string[] = [];
  stream.on("data", (chunk: Buffer) => lines.push(chunk.toString()));
  const logger = pino({ base: null, timestamp: false }, stream);
  assert.equal(logged(() => logger.info("fine")), null);
  assert.equal(logged(() => logger.warn("careful")), null);
  assert.equal(logged(() => logger.error("pino broke"))?.message, "pino broke");
  assert.equal(logged(() => logger.fatal(new Error("pino fatal")))?.message, "pino fatal");
  const child = logger.child({ request: "r1" });
  assert.equal(logged(() => child.error({ code: 7 }, "child broke"))?.message, "child broke");
  assert.equal(logged(() => logger.error("from a library"), fromLibrary), null);
  logger.error("outside");
  assert.deepEqual(lines[2], '{"level":50,"msg":"pino broke"}\n');
  assert.equal(lines.length, 7);
});

void test("winston: error from app code marks the operation, also from log() and a child logger", () => {
  const stream = new PassThrough({ objectMode: true });
  const infos: unknown[] = [];
  stream.on("data", (info: unknown) => infos.push(info));
  const format = winston.format.printf((info) => `${info.level}: ${String(info.message)}`);
  const logger = winston.createLogger({ format, transports: [new winston.transports.Stream({ stream })] });
  assert.equal(logged(() => logger.info("fine")), null);
  assert.equal(logged(() => logger.warn("careful")), null);
  assert.equal(logged(() => logger.error("winston broke"))?.message, "winston broke");
  assert.equal(logged(() => logger.log("error", "by log"))?.message, "by log");
  assert.equal(logged(() => logger.child({ request: "r1" }).error("child broke"))?.message, "child broke");
  assert.equal(logged(() => logger.error("from a library"), fromLibrary), null);
  const syslog = winston.createLogger({ levels: winston.config.syslog.levels, transports: [new winston.transports.Stream({ stream })] });
  assert.equal(logged(() => syslog.crit("critical"))?.message, "critical");
  assert.equal(logged(() => syslog.warning("careful")), null);
  logger.error("outside");
  const printed = infos.map((info) => (info as Record<symbol, unknown>)[Symbol.for("message")]);
  assert.equal(printed[2], "error: winston broke");
  assert.equal(printed.length, 9);
});

void test("failureFor keeps a 4xx with an error log as a failure, and a thrown 5xx error wins over a log", () => {
  const log = { error_type: "error_log", frame: "src/routes.ts:9", route: "x", message: "skipped" };
  const thrown = { error_type: "TypeError", frame: "src/routes.ts:3", route: "x", message: "null" };
  const context = newContext("h2", "POST /todos/import");
  assert.equal(failureFor(context, 400), null);
  context.logged = log;
  assert.deepEqual(failureFor(context, 400), { ...log, route: "POST /todos/import" });
  assert.deepEqual(failureFor(context, 200), { ...log, route: "POST /todos/import" });
  assert.deepEqual(failureFor(context, 503), { ...log, route: "POST /todos/import" });
  context.failure = thrown;
  assert.deepEqual(failureFor(context, 500), { ...thrown, route: "POST /todos/import" });
  // A thrown error the app turned into a 4xx was handled, but the log was not.
  assert.deepEqual(failureFor(context, 404), { ...log, route: "POST /todos/import" });
  context.failure = { ...thrown, error_type: "assertion" };
  assert.equal(failureFor(context, 200)?.error_type, "assertion");
});

/** Runs the fixture in record mode in `cwd` and returns what it noted. */
function noted(cwd: string): unknown {
  const result = spawnSync(process.execPath, [join(here, "fixtures", "logs.ts"), join(dir, "app.mjs")], {
    cwd,
    env: { ...process.env, REPROIT_MODE: "record", REPROIT_REVISION: "abcdef0", REPROIT_JOURNAL_DIR: join(cwd, "journal") },
    encoding: "utf8",
  });
  assert.equal(result.status, 0, result.stderr);
  return JSON.parse(result.stdout);
}

void test("register installs the log hooks unless [capture] error_logs is false", () => {
  const on = tempDir("reproit-log-on-");
  assert.equal((noted(on) as { error_type: string }).error_type, "error_log");
  const off = tempDir("reproit-log-off-");
  writeFileSync(join(off, "reproit.toml"), '[app]\nstart = "node app.ts"\n\n[capture]\nerror_logs = false\n');
  assert.equal(noted(off), null);
});

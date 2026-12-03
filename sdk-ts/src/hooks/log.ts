// Error-level logs as failures: `console.error`, pino, and winston. An app
// that catches an error, logs it, and answers 200 or 4xx still has a bug, so
// the first error-level log from app code fails its operation (design
// "Capture", decision 86). The log output does not change, and no hook path
// may throw into the app.
//
// The same hooks run in replay, so replay counts the same failures.

import { dirname, join } from "node:path";
import { format } from "node:util";

import { fits, probe } from "../drift.ts";
import { appPlace, current } from "../mode.ts";

const MESSAGE_CHARS = 1_000;
/** pino's numeric level of `error`. `fatal` is 60. */
const PINO_ERROR = 50;
const WINSTON_LEVEL = Symbol.for("level");

type Method = (...args: unknown[]) => unknown;

// A log written while a log is noted (an app's inspect function that logs)
// must not note again.
let noting = false;

/** Marks the current operation as failed by an error-level log. Only the
 * first log counts, and only one that app code made: Express's finalhandler
 * logs every error it handles, and a handled 404 is not a bug. */
export function noteLog(message: () => string): void {
  if (noting) return;
  noting = true;
  try {
    const context = current();
    if (!context || context.logged) return;
    const place = appPlace(new Error().stack);
    if (place.frame === "") return;
    context.logged = { error_type: "error_log", ...place, route: context.name, message: message().slice(0, MESSAGE_CHARS) };
  } catch {
    // The log is not noted. The app is not affected.
  } finally {
    noting = false;
  }
}

/** Runs a hook's check. A fault in it must never reach the app. */
function safely(work: () => void): void {
  try {
    work();
  } catch {
    // The log is not noted. The app is not affected.
  }
}

function installConsole(): void {
  const realError = console.error as Method;
  console.error = function error(this: unknown, ...args: unknown[]): void {
    noteLog(() => format(...args));
    Reflect.apply(realError, this, args);
  };
}

function pinoMessage(object: unknown, message: unknown): string {
  if (typeof message === "string") return message;
  if (object instanceof Error) return object.message;
  return "";
}

/** Every pino logger and child logger inherits one prototype, and each level
 * method ends in its write function with the numeric level. */
function installPino(require: NodeJS.Require): void {
  let pino: { symbols?: { writeSym?: symbol } };
  try {
    pino = require("pino") as typeof pino;
  } catch {
    return;
  }
  const writeSym = pino.symbols?.writeSym;
  // pino.js loads the same file, so this is the prototype of its loggers.
  const prototype = probe(() => {
    const makeProto = require(join(dirname(require.resolve("pino")), "lib", "proto.js")) as () => object;
    return Object.getPrototypeOf(makeProto()) as Record<symbol, unknown>;
  });
  const realWrite = writeSym && prototype?.[writeSym];
  if (!fits(require, "pino", { "prototype[symbols.writeSym]": realWrite }, false) || !writeSym || !prototype) return;
  prototype[writeSym] = function write(this: unknown, ...args: unknown[]): unknown {
    safely(() => {
      const [object, message, level] = args;
      if (typeof level === "number" && level >= PINO_ERROR) noteLog(() => pinoMessage(object, message));
    });
    return Reflect.apply(realWrite as Method, this, args);
  };
}

interface WinstonInfo {
  level?: unknown;
  message?: unknown;
  [WINSTON_LEVEL]?: unknown;
}

/** `error`, or a level more severe than `error` in the logger's own levels
 * (syslog's `crit` and `emerg`). */
function winstonError(levels: Record<string, unknown> | undefined, info: WinstonInfo): boolean {
  const level = info[WINSTON_LEVEL] ?? info.level;
  if (level === "error") return true;
  if (typeof level !== "string" || !levels) return false;
  const rank = levels[level];
  const error = levels.error;
  return typeof rank === "number" && typeof error === "number" && rank < error;
}

/** Every winston level method, `log`, and child logger ends in the Logger's
 * stream write with one info object. */
function installWinston(require: NodeJS.Require): void {
  let winston: { Logger?: { prototype: Record<string, unknown> } };
  try {
    winston = require("winston") as typeof winston;
  } catch {
    return;
  }
  const prototype = winston.Logger?.prototype;
  const realWrite = prototype?.write;
  if (!fits(require, "winston", { "Logger.prototype.write": realWrite }, false) || !prototype) return;
  prototype.write = function write(this: { levels?: Record<string, unknown> }, ...args: unknown[]): unknown {
    safely(() => {
      const info = args[0] as WinstonInfo | null;
      if (info && typeof info === "object" && winstonError(this.levels, info)) {
        noteLog(() => (typeof info.message === "string" ? info.message : format(info.message ?? "")));
      }
    });
    return Reflect.apply(realWrite as Method, this, args);
  };
}

export function install(require: NodeJS.Require): void {
  safely(installConsole);
  safely(() => installPino(require));
  safely(() => installWinston(require));
}

// Error-level logs as failures: `console.error`, pino, and winston. An app
// that catches an error, logs it, and answers 200 or 4xx still has a bug, so
// the first error-level log from app code fails its operation (design
// "Capture", decision 86). No hook path may throw into the app.
//
// The same hooks mask personal data and secrets in each line the app logs, at
// every level (decision 257): the engine masks it with the capture masks. A
// line is never dropped, and a line with nothing to mask does not change.
//
// The same hooks run in replay, so replay counts the same failures.

import { dirname, join } from "node:path";
import { format } from "node:util";

import { fits, probe } from "../drift.ts";
import { native } from "../engine.ts";
import { appPlace, current, guarded } from "../mode.ts";

const MESSAGE_CHARS = 1_000;
/** pino's numeric level of `error`. `fatal` is 60. */
const PINO_ERROR = 50;
const WINSTON_LEVEL = Symbol.for("level");
const WINSTON_SPLAT = Symbol.for("splat");

type Method = (...args: unknown[]) => unknown;

/** What the log hooks do: note error logs (`[capture] error_logs`) and mask
 * lines (`[redact] app_logs`). */
export interface LogHooks {
  notes: boolean;
  masks: boolean;
}

const CONSOLE = ["log", "info", "warn", "error", "debug"] as const;
const LIBRARY_EFFECT = "Its error logs are not noted, and its lines are not masked";

/** The masked line, or null when it needs no change. A fault in the engine
 * or in `line` writes the line as it is: an SDK fault never changes the app. */
function masked(line: () => string): string | null {
  try {
    return native.maskLog(line());
  } catch {
    return null;
  }
}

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

/** A console line with nothing to mask keeps its arguments, so it prints as
 * before. A masked line is one string. */
function installConsole(hooks: LogHooks): void {
  for (const name of CONSOLE) {
    const notes = hooks.notes && name === "error";
    if (!notes && !hooks.masks) continue;
    const real = Reflect.get(console, name) as Method;
    console[name] = function log(this: unknown, ...args: unknown[]): void {
      if (notes) noteLog(() => format(...args));
      const line = hooks.masks ? masked(() => format(...args)) : null;
      Reflect.apply(real, this, line === null ? args : ["%s", line]);
    };
  }
}

function pinoMessage(object: unknown, message: unknown): string {
  if (typeof message === "string") return message;
  if (object instanceof Error) return object.message;
  return "";
}

/** Every pino logger and child logger inherits one prototype. Each level
 * method ends in its write function with the numeric level, and the write
 * function makes the JSON line with `asJson`. */
function installPino(require: NodeJS.Require, hooks: LogHooks): void {
  let pino: { symbols?: { writeSym?: symbol; asJsonSym?: symbol } };
  try {
    pino = require("pino") as typeof pino;
  } catch {
    return;
  }
  const { writeSym, asJsonSym } = pino.symbols ?? {};
  // pino.js loads the same file, so this is the prototype of its loggers.
  const prototype = probe(() => {
    const makeProto = require(join(dirname(require.resolve("pino")), "lib", "proto.js")) as () => object;
    return Object.getPrototypeOf(makeProto()) as Record<symbol, unknown>;
  });
  const realWrite = writeSym && prototype?.[writeSym];
  const realAsJson = asJsonSym && prototype?.[asJsonSym];
  const shape = { "prototype[symbols.writeSym]": realWrite, "prototype[symbols.asJsonSym]": realAsJson };
  if (!fits(require, "pino", shape, LIBRARY_EFFECT) || !writeSym || !asJsonSym || !prototype) return;
  if (hooks.notes) {
    prototype[writeSym] = function write(this: unknown, ...args: unknown[]): unknown {
      guarded(() => {
        const [object, message, level] = args;
        if (typeof level === "number" && level >= PINO_ERROR) noteLog(() => pinoMessage(object, message));
      });
      return Reflect.apply(realWrite as Method, this, args);
    };
  }
  if (hooks.masks) {
    prototype[asJsonSym] = function asJson(this: unknown, ...args: unknown[]): unknown {
      const line = Reflect.apply(realAsJson as Method, this, args);
      return typeof line === "string" ? (masked(() => line) ?? line) : line;
    };
  }
}

interface WinstonInfo {
  level?: unknown;
  message?: unknown;
  [WINSTON_LEVEL]?: unknown;
  [WINSTON_SPLAT]?: unknown;
  [key: string]: unknown;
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

/** Masks the fields of a winston info object in place, and its `%s`
 * arguments, before the formats of the logger make the line. A field that
 * masking does not change keeps its value. */
function maskInfo(info: WinstonInfo): void {
  const line = masked(() => JSON.stringify({ fields: info, splat: info[WINSTON_SPLAT] }));
  if (line === null) return;
  const { fields, splat } = JSON.parse(line) as { fields: Record<string, unknown>; splat?: unknown };
  const same = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b);
  for (const [key, value] of Object.entries(fields)) {
    if (!same(info[key], value)) info[key] = value;
  }
  if (splat !== undefined && !same(info[WINSTON_SPLAT], splat)) info[WINSTON_SPLAT] = splat;
}

/** Every winston level method, `log`, and child logger ends in the Logger's
 * stream write with one info object. */
function installWinston(require: NodeJS.Require, hooks: LogHooks): void {
  let winston: { Logger?: { prototype: Record<string, unknown> } };
  try {
    winston = require("winston") as typeof winston;
  } catch {
    return;
  }
  const prototype = winston.Logger?.prototype;
  const realWrite = prototype?.write;
  if (!fits(require, "winston", { "Logger.prototype.write": realWrite }, LIBRARY_EFFECT) || !prototype) return;
  prototype.write = function write(this: { levels?: Record<string, unknown> }, ...args: unknown[]): unknown {
    const info = args[0] as WinstonInfo | null;
    if (info && typeof info === "object") {
      if (hooks.notes && winstonError(this.levels, info)) {
        guarded(() => noteLog(() => (typeof info.message === "string" ? info.message : format(info.message ?? ""))));
      }
      if (hooks.masks) guarded(() => maskInfo(info));
    }
    return Reflect.apply(realWrite as Method, this, args);
  };
}

export function install(require: NodeJS.Require, hooks: LogHooks): void {
  guarded(() => installConsole(hooks));
  guarded(() => installPino(require, hooks));
  guarded(() => installWinston(require, hooks));
}

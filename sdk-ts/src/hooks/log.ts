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

import { createRequire, registerHooks } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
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
const LIBRARY_EFFECT =
  "Its error logs are not noted, and its lines are not masked";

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
    context.logged = {
      error_type: "error_log",
      ...place,
      route: context.name,
      message: message().slice(0, MESSAGE_CHARS),
    };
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

type Prototype = Record<symbol, unknown>;

/** The prototypes that are hooked. Each copy of pino has its own, and two
 * paths can find the same one. */
const hookedPino = new WeakSet<object>();
/** A child logger inherits from its parent, so the chain grows with each
 * level of children. */
const CHAIN_LIMIT = 64;

/** Every logger and child logger of one copy of pino inherits one
 * prototype. Each level method ends in its write function with the numeric
 * level, and the write function makes the JSON line with `asJson`. Every
 * path that finds a pino logger ends here. */
function hookPino(
  prototype: Prototype,
  writeSym: symbol,
  asJsonSym: symbol,
  hooks: LogHooks,
): void {
  const realWrite = prototype[writeSym];
  const realAsJson = prototype[asJsonSym];
  if (
    hookedPino.has(prototype) ||
    typeof realWrite !== "function" ||
    typeof realAsJson !== "function"
  )
    return;
  hookedPino.add(prototype);
  if (hooks.notes) {
    prototype[writeSym] = function write(
      this: unknown,
      ...args: unknown[]
    ): unknown {
      guarded(() => {
        const [object, message, level] = args;
        if (typeof level === "number" && level >= PINO_ERROR)
          noteLog(() => pinoMessage(object, message));
      });
      return Reflect.apply(realWrite as Method, this, args);
    };
  }
  if (hooks.masks) {
    prototype[asJsonSym] = function asJson(
      this: unknown,
      ...args: unknown[]
    ): unknown {
      const line = Reflect.apply(realAsJson as Method, this, args);
      return typeof line === "string" ? (masked(() => line) ?? line) : line;
    };
  }
}

/** The hooks of this process, once `install` ran. */
let active: LogHooks | null = null;

/** Hooks the copy of pino that made `logger`, such as the logger that
 * Fastify makes from its own dependency (decision 292). A copy makes its
 * own symbols, so they are found by their names. Not a pino logger: no
 * change. */
export function hookLogger(logger: unknown): void {
  const hooks = active;
  let object: unknown = logger;
  for (
    let depth = 0;
    hooks &&
    typeof object === "object" &&
    object !== null &&
    depth < CHAIN_LIMIT;
    depth += 1
  ) {
    const symbols = Object.getOwnPropertySymbols(object);
    const writeSym = symbols.find(
      (symbol) => symbol.description === "pino.write",
    );
    const asJsonSym = symbols.find(
      (symbol) => symbol.description === "pino.asJson",
    );
    if (writeSym && asJsonSym)
      return hookPino(object as Prototype, writeSym, asJsonSym, hooks);
    object = Object.getPrototypeOf(object);
  }
}

/** Hooks the copy of pino at `entry`, its `pino.js`. */
function installPino(
  require: NodeJS.Require,
  entry: string,
  hooks: LogHooks,
): void {
  const pino = require(entry) as {
    symbols?: { writeSym?: symbol; asJsonSym?: symbol };
  };
  const { writeSym, asJsonSym } = pino.symbols ?? {};
  // pino.js loads the same file, so this is the prototype of its loggers.
  const prototype = probe(() => {
    const makeProto = require(
      join(dirname(entry), "lib", "proto.js"),
    ) as () => object;
    return Object.getPrototypeOf(makeProto()) as Prototype;
  });
  const realWrite = writeSym && prototype?.[writeSym];
  const realAsJson = asJsonSym && prototype?.[asJsonSym];
  const shape = {
    "prototype[symbols.writeSym]": realWrite,
    "prototype[symbols.asJsonSym]": realAsJson,
  };
  if (
    !fits(require, "pino", shape, LIBRARY_EFFECT) ||
    !writeSym ||
    !asJsonSym ||
    !prototype
  )
    return;
  hookPino(prototype, writeSym, asJsonSym, hooks);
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
function winstonError(
  levels: Record<string, unknown> | undefined,
  info: WinstonInfo,
): boolean {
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
  const line = masked(() =>
    JSON.stringify({ fields: info, splat: info[WINSTON_SPLAT] }),
  );
  if (line === null) return;
  const { fields, splat } = JSON.parse(line) as {
    fields: Record<string, unknown>;
    splat?: unknown;
  };
  const same = (a: unknown, b: unknown): boolean =>
    JSON.stringify(a) === JSON.stringify(b);
  for (const [key, value] of Object.entries(fields)) {
    if (!same(info[key], value)) info[key] = value;
  }
  if (splat !== undefined && !same(info[WINSTON_SPLAT], splat))
    info[WINSTON_SPLAT] = splat;
}

/** Every winston level method, `log`, and child logger ends in the Logger's
 * stream write with one info object. Hooks the copy of winston at `entry`. */
function installWinston(
  require: NodeJS.Require,
  entry: string,
  hooks: LogHooks,
): void {
  const winston = require(entry) as {
    Logger?: { prototype: Record<string, unknown> };
  };
  const prototype = winston.Logger?.prototype;
  const realWrite = prototype?.write;
  if (
    !fits(
      require,
      "winston",
      { "Logger.prototype.write": realWrite },
      LIBRARY_EFFECT,
    ) ||
    !prototype
  )
    return;
  prototype.write = function write(
    this: { levels?: Record<string, unknown> },
    ...args: unknown[]
  ): unknown {
    const info = args[0] as WinstonInfo | null;
    if (info && typeof info === "object") {
      if (hooks.notes && winstonError(this.levels, info)) {
        guarded(() =>
          noteLog(() =>
            typeof info.message === "string"
              ? info.message
              : format(info.message ?? ""),
          ),
        );
      }
      if (hooks.masks) guarded(() => maskInfo(info));
    }
    return Reflect.apply(realWrite as Method, this, args);
  };
}

const LOGGERS = { pino: installPino, winston: installWinston } as const;
type Logger = keyof typeof LOGGERS;
const isLogger = (name: string): name is Logger => Object.hasOwn(LOGGERS, name);

/** The entry file of each copy of a logger that was hooked or tried. */
const copies = new Set<string>();

function installCopy(name: Logger, entry: string, hooks: LogHooks): void {
  if (copies.has(entry)) return;
  copies.add(entry);
  guarded(() => LOGGERS[name](createRequire(entry), entry, hooks));
}

/** True while the SDK finds where a library is, to hook it when it loads.
 * From Node.js 26, `require.resolve` also runs the resolve hooks, and that
 * resolve is not a load by the app: it must not load the logger
 * (decision 359). */
let sdkResolving = false;

/** Runs `find`, a resolve of the SDK's own, with no logger hooked by it. */
export function sdkResolve<T>(find: () => T): T {
  sdkResolving = true;
  try {
    return find();
  } finally {
    sdkResolving = false;
  }
}

/** npm puts a second version of a logger in the folder of the package that
 * needs it, such as node_modules/fastify/node_modules/pino. The app's
 * `require` does not see that copy, so the SDK hooks each copy as `require`
 * or `import` resolves it (decision 292). */
function watchCopies(hooks: LogHooks): void {
  registerHooks({
    resolve(specifier, context, next) {
      const resolved = next(specifier, context);
      if (
        !sdkResolving &&
        isLogger(specifier) &&
        resolved.url.startsWith("file:")
      ) {
        guarded(() =>
          installCopy(specifier, fileURLToPath(resolved.url), hooks),
        );
      }
      return resolved;
    },
  });
}

export function install(hooks: LogHooks): void {
  if (active || (!hooks.notes && !hooks.masks)) return;
  active = hooks;
  guarded(() => installConsole(hooks));
  guarded(() => watchCopies(hooks));
}

/** The copy of each logger that the app's `require` finds, hooked when the
 * app loads it, as the drivers are (decision 357). */
export const LIBRARIES: [
  specifiers: string[],
  install: (require: NodeJS.Require) => void,
][] = (Object.keys(LOGGERS) as Logger[]).map((name) => [
  [name],
  (require) => {
    const entry = probe(() => require.resolve(name));
    if (entry && active) installCopy(name, entry, active);
  },
]);

// The one import: `import "@reproit/sdk/register"`, first in the app's entry
// file. It chooses the mode, opens the startup operation, and installs every
// hook before the app loads its libraries. A database driver is hooked when
// the app loads it.

import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import Module, { createRequire } from "node:module";
import { join } from "node:path";

import * as crypto from "./hooks/crypto.ts";
import * as env from "./hooks/env.ts";
import * as http from "./hooks/http.ts";
import * as log from "./hooks/log.ts";
import * as mongodb from "./hooks/mongodb.ts";
import * as mysql2 from "./hooks/mysql2.ts";
import * as pg from "./hooks/pg.ts";
import * as rand from "./hooks/rand.ts";
import * as redis from "./hooks/redis.ts";
import * as time from "./hooks/time.ts";
import { settleAll } from "./buffer.ts";
import { probe } from "./drift.ts";
import { native } from "./engine.ts";
import * as express from "./middleware/express.ts";
import {
  driverWork,
  guarded,
  init,
  journalFatal,
  noteError,
  operations,
} from "./mode.ts";
import * as serve from "./serve.ts";

/** The git revision: `REPROIT_REVISION`, then `.reproit-revision` (written
 * at build time for containers without git), then `git rev-parse HEAD`. */
function revision(): string {
  if (process.env.REPROIT_REVISION) return process.env.REPROIT_REVISION;
  // Only record mode stamps captures. Replay runs in the sandbox, where git
  // may not work.
  const mode = process.env.REPROIT_MODE;
  if (mode === "replay" || mode === "off") return "";
  try {
    return readFileSync(
      join(process.cwd(), ".reproit-revision"),
      "utf8",
    ).trim();
  } catch {
    // No file: ask git.
  }
  try {
    return execFileSync("git", ["rev-parse", "HEAD"], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "ignore"],
      timeout: 5_000,
    }).trim();
  } catch {
    return "";
  }
}

type Install = (require: NodeJS.Require) => void;

/** Each database driver hook, and the specifiers whose entry files start
 * it. mysql2/promise does not load the main entry of mysql2. */
const DRIVERS: [specifiers: string[], install: Install][] = [
  [["pg"], pg.install],
  [["redis", "@redis/client"], redis.installNodeRedis],
  [["ioredis"], redis.installIoredis],
  [["mongodb"], mongodb.install],
  [["mysql2", "mysql2/promise"], mysql2.install],
];

type Load = (...args: unknown[]) => unknown;

/** Hooks each driver when the app first loads it, not here. A driver that
 * loads at start costs memory and time even when the app never uses it, and
 * that made a replay under memory pressure depend on the installed packages.
 * `require` and `import` of a CommonJS driver both evaluate it in
 * `Module._load` in every supported Node.js version (22.18 and later). A
 * resolve hook is not enough: the static imports of the entry file resolve
 * before this file runs. The wrap patches the driver when its entry file
 * has loaded, before `_load` gives it to the app or to the ESM loader. So no
 * call reaches an unhooked driver.
 * Loading the driver is driver work: its clock, randomness, and environment
 * reads are not the app's calls. */
function hookDriversOnLoad(
  require: NodeJS.Require,
  hooks: [string[], Install][],
): void {
  const pending = new Map<Install, string[]>();
  for (const [specifiers, install] of hooks) {
    const entries = specifiers.flatMap(
      (specifier) =>
        probe(() => log.sdkResolve(() => require.resolve(specifier))) ?? [],
    );
    if (entries.length > 0) pending.set(install, entries);
  }
  const loader = Module as unknown as { _load: Load };
  const realLoad = loader._load;
  const installLoaded = (): void => {
    for (const [install, entries] of pending) {
      const modules = entries.map((entry) => require.cache[entry]);
      // An entry that is still loading can load another entry first, as
      // redis loads @redis/client: its exports are not complete yet.
      if (
        !modules.some((module) => module?.loaded) ||
        modules.some((module) => module && !module.loaded)
      )
        continue;
      // Removed first: the install loads the driver again.
      pending.delete(install);
      driverWork(() => install(require));
    }
    // Another wrap after this one stays in place.
    if (pending.size === 0 && loader._load === load) loader._load = realLoad;
  };
  const load = function load(this: unknown, ...args: unknown[]): unknown {
    const exports = Reflect.apply(realLoad, this, args);
    installLoaded();
    return exports;
  };
  loader._load = load;
  // A driver that a preload script loaded is hooked now.
  installLoaded();
}

function start(): void {
  let mode;
  try {
    mode = init(revision());
  } catch (error) {
    // Replay fails closed: without the CLI nothing may run. Elsewhere
    // `[capture] required` stopped a start with capture off (decision 256):
    // 78 is EX_CONFIG, the code of the Rust SDK.
    console.error(`reproit: ${(error as Error).message}`);
    process.exit(process.env.REPROIT_MODE === "replay" ? 70 : 78);
  }
  const require = createRequire(join(process.cwd(), "package.json"));
  if (mode === "off") {
    // Record mode is off with no redaction key, but the app's log lines are
    // still masked. `REPROIT_MODE=off` turns off the whole SDK (decision 257).
    if (process.env.REPROIT_MODE !== "off") {
      guarded(() =>
        log.install({ notes: false, masks: native.masksAppLogs() }),
      );
      hookDriversOnLoad(require, log.LIBRARIES);
    }
    return;
  }
  time.install();
  rand.install();
  http.install();
  express.install(require);
  // `[capture] error_logs`: both modes read it, so replay counts the same failures.
  log.install({ notes: native.errorLogs(), masks: native.masksAppLogs() });
  hookDriversOnLoad(require, [
    ...DRIVERS,
    ...crypto.LIBRARIES,
    ...log.LIBRARIES,
  ]);
  serve.install();
  // Observes an error that will crash the process, without changing that.
  process.on("uncaughtExceptionMonitor", (error) => {
    const context = operations.getStore();
    if (context) noteError(context, error);
    journalFatal(context, error);
  });
  if (mode === "record") installShutdown();
  // Last: the hooks above read the environment while they install.
  env.install();
}

/** Shutdown in record mode. A SIGTERM listener turns off the default exit of
 * Node.js. So the SDK drains the uploads only when no other SIGTERM listener
 * exists, and then it raises SIGTERM again with the default action: the
 * process still ends by SIGTERM. An app with its own listener decides when
 * to exit, and the SDK only spools the queued captures on exit. */
function installShutdown(): void {
  let draining = false;
  const end = (): void => {
    process.removeListener("SIGTERM", onTerm);
    process.kill(process.pid, "SIGTERM");
  };
  const onTerm = (): void => {
    if (process.listenerCount("SIGTERM") > 1) return;
    // A second SIGTERM ends the process at once.
    if (draining) return end();
    draining = true;
    // Captures that wait for overlapping operations go before the drain.
    guarded(settleAll);
    native.drain().then(end, end);
  };
  process.on("SIGTERM", onTerm);
  process.on("exit", () => {
    try {
      native.spoolQueued();
    } catch {
      // The captures are lost. The exit is not affected.
    }
  });
}

start();

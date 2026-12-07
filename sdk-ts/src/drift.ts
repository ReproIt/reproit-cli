// Library drift (design "Adoption"). A hooked library whose shape changed is
// not patched at all: a partial patch could change what the app sees. The
// SDK logs one warning and, for a library that does I/O, marks the captures
// incomplete, because replay cannot see the calls the unpatched library makes.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";

import { noteDrift } from "./mode.ts";

/** Directories to climb from the resolved entry file to the package root. */
const PACKAGE_DEPTH = 8;

/** The library's version from its package.json, or `unknown version`. */
function versionOf(require: NodeJS.Require, library: string): string {
  try {
    let dir = dirname(require.resolve(library));
    for (let depth = 0; depth < PACKAGE_DEPTH; depth += 1) {
      try {
        const manifest = JSON.parse(readFileSync(join(dir, "package.json"), "utf8")) as { name?: unknown; version?: unknown };
        if (manifest.name === library && typeof manifest.version === "string") return manifest.version;
      } catch {
        // No readable package.json here: look in the parent.
      }
      dir = dirname(dir);
    }
  } catch {
    // Not resolvable: the version is not known.
  }
  return "unknown version";
}

/** True when every value in `needed` is a function. Otherwise warns once for
 * the library. With no `effect` the library does I/O, and the warning marks
 * the captures incomplete. The keys name the missing parts, for example
 * `Client.prototype.query`. */
export function fits(require: NodeJS.Require, library: string, needed: Record<string, unknown>, effect?: string): boolean {
  const missing = Object.keys(needed).filter((name) => typeof needed[name] !== "function");
  if (missing.length === 0) return true;
  const reason = `${library} ${versionOf(require, library)} is not hooked: it has no ${missing.join(", ")}`;
  process.stderr.write(`reproit: warning: ${reason}. ${effect ?? "Captures are incomplete"}.\n`);
  if (effect === undefined) noteDrift(reason);
  return false;
}

/** The value `make` returns, or undefined when it throws: a probe of a
 * changed library must not stop the app. */
export function probe<T>(make: () => T): T | undefined {
  try {
    return make();
  } catch {
    return undefined;
  }
}

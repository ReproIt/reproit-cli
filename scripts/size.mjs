#!/usr/bin/env node
// The size check of the design "Code layout" section (decisions 192 and 212).
//
//   node scripts/size.mjs     print each budget and exit 1 when one is over
//
// A Rust file counts each line before a `#[cfg(test)]` module, and a
// `tests.rs` file or a file under `tests/` does not count. A TypeScript or
// Python file counts all its lines. A wire module and a driver adapter count against their
// own limit, not against the core or SDK budget that holds them.
import { readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");

// A hard ceiling set by the owner (decisions 247, 299, 342, and 350).
const CORE_LINES = 27_000;
const SDK_LINES = 4_000;
const WIRE_LINES = 1_200;
const ADAPTER_LINES = 1_000;

/** Wire modules: one protocol server for each database protocol. */
const WIRES = ["crates/wire-postgres/src", "crates/wire-mysql/src"];
/** Driver adapters: one for each driver. A Rust adapter is its file and its
 * folder of submodules. */
const ADAPTERS = [
  ["crates/sdk/src/hooks/sqlx_postgres.rs", "crates/sdk/src/hooks/sqlx_postgres"],
  ["crates/sdk/src/hooks/sqlx_mysql.rs", "crates/sdk/src/hooks/sqlx_mysql"],
  ["crates/sdk/src/hooks/redis.rs"],
  ["sdk-ts/src/hooks/pg.ts"],
  ["sdk-ts/src/hooks/mysql2.ts"],
  ["sdk-ts/src/hooks/mongodb.ts"],
  ["sdk-ts/src/hooks/redis.ts"],
];
/** Seed parts of driver adapters, by name: the engine and CLI modules that
 * seed one system (decisions 227 and 228). They count against the adapter limit. */
const SEED_PARTS = [
  ["seed mongodb", "crates/engine/src/seed/mongodb.rs", "crates/engine/src/seed/mongodb", "crates/cli/src/seeded/mongodb.rs", "crates/cli/src/seeded/mongodb"],
  ["seed mysql", "crates/engine/src/seed/mysql.rs", "crates/engine/src/seed/mysql", "crates/cli/src/seeded/mysql.rs"],
];

function files(path) {
  const full = join(root, path);
  let stat;
  try {
    stat = statSync(full);
  } catch {
    return [];
  }
  if (stat.isFile()) return [path];
  return readdirSync(full).flatMap((name) => files(join(path, name)));
}

function rustLines(text) {
  const lines = text.split("\n");
  if (lines.at(-1) === "") lines.pop();
  for (let i = 0; i < lines.length; i++) {
    if (lines[i].trim() !== "#[cfg(test)]") continue;
    let next = i + 1;
    while (next < lines.length && lines[next].trim().startsWith("#[")) next++;
    if (/^\s*(pub(\(.*\))?\s+)?mod\s/.test(lines[next] ?? "")) return i;
  }
  return lines.length;
}

function lines(path) {
  const name = path.split("/").at(-1);
  const text = readFileSync(join(root, path), "utf8");
  if (path.endsWith(".ts") || path.endsWith(".py")) return text.split("\n").length - (text.endsWith("\n") ? 1 : 0);
  if (!path.endsWith(".rs") || name === "tests.rs" || path.split("/").includes("tests")) return 0;
  return rustLines(text);
}

/** Python driver adapters: each file in this folder but its `__init__.py`. */
const PYTHON_DRIVERS = "sdk-py/python/reproit/drivers";
ADAPTERS.push(...files(PYTHON_DRIVERS).filter((path) => path.endsWith(".py") && !path.endsWith("__init__.py")).map((path) => [path]));

const owned = new Set([...ADAPTERS.flat(), ...SEED_PARTS.flatMap(([, ...paths]) => paths)].flatMap(files));
const total = (paths) => paths.flatMap(files).filter((path) => !owned.has(path)).reduce((sum, path) => sum + lines(path), 0);

const budgets = [
  ["core (record, engine, CLI)", total(["crates/record/src", "crates/engine/src", "crates/cli/src"]), CORE_LINES],
  ["Rust SDK", total(["crates/sdk/src"]), SDK_LINES],
  ["TypeScript SDK", total(["sdk-ts/src"]), SDK_LINES],
  ["Python SDK", total(["sdk-py/src", "sdk-py/python"]), SDK_LINES],
  ...WIRES.map((path) => [`wire ${relative("crates", dirname(path))}`, total([path]), WIRE_LINES]),
  ...ADAPTERS.map((paths) => {
    const sum = paths.flatMap(files).reduce((count, path) => count + lines(path), 0);
    return [`adapter ${relative(root, join(root, paths[0]))}`, sum, ADAPTER_LINES];
  }),
  ...SEED_PARTS.map(([name, ...paths]) => [`adapter ${name}`, paths.flatMap(files).reduce((count, path) => count + lines(path), 0), ADAPTER_LINES]),
];

let over = false;
for (const [name, count, limit] of budgets) {
  const mark = count > limit ? "OVER" : "ok";
  over ||= count > limit;
  console.log(`${mark.padEnd(4)} ${String(count).padStart(6)} / ${String(limit).padStart(6)}  ${name}`);
}
process.exit(over ? 1 : 0);

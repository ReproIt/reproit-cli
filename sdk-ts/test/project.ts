// A temporary project for the tests that replay with the real CLI. The
// Windows AppContainer reads only the project (decision 43), so the fixture
// app, the SDK, and the packages it imports are copied into it. Also the
// bounded stop of a fixture app.
import type { ChildProcess } from "node:child_process";
import { once } from "node:events";
import { createHash } from "node:crypto";
import { copyFileSync, cpSync, existsSync, linkSync, lstatSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, symlinkSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join, relative, sep } from "node:path";
import { after } from "node:test";
import { fileURLToPath } from "node:url";

import { RUN_ROOTS } from "./packages-setup.ts";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");

/** The temporary directories that are not removed yet. */
const made = new Set<string>();

function removeDir(dir: string): void {
  if (!made.has(dir)) return;
  // Windows cannot delete the working directory of a live process.
  if (!relative(dir, process.cwd()).startsWith("..")) process.chdir(tmpdir());
  // A linked `node_modules` is the SDK's own: remove the link, not its files.
  const link = join(dir, "node_modules");
  if (existsSync(link) && lstatSync(link).isSymbolicLink()) unlinkSync(link);
  rmSync(dir, { recursive: true, force: true, maxRetries: 5 });
  made.delete(dir);
}

/** How long a temporary directory lives. "test": until the test or the hook
 * that makes it ends, also when it fails. "file": until the test file ends,
 * for a directory that a `before` hook makes for the tests after it. */
export type DirScope = "test" | "file";

/** A temporary directory that is deleted when its `scope` ends. A project
 * is about 600 MiB, and each app run leaves a 256 MiB journal, which Windows
 * allocates in full. When the folders waited for the exit of the test
 * process, a run that a signal or a timeout ended left all of them, and they
 * filled the disk. */
export function tempDir(prefix: string, scope: DirScope = "test", parent = tmpdir()): string {
  // The real path: on macOS the temporary folder is under a symbolic link
  // (/var is /private/var), and the CLI and `require` print real paths.
  const dir = realpathSync(mkdtempSync(join(parent, prefix)));
  made.add(dir);
  if (scope === "test") after(() => removeDir(dir));
  return dir;
}

// Registered when a test file imports this module, so it runs when the file
// ends. It removes the "file" directories.
after(() => {
  for (const dir of made) removeDir(dir);
});

// The last chance for a directory whose hook did not run, or failed. A
// signal ends the process with no "exit" event, so each signal that ends a
// test run exits through it.
process.on("exit", () => {
  for (const dir of made) {
    try {
      removeDir(dir);
    } catch (error) {
      console.error(`could not remove ${dir}: ${String(error)}`);
      process.exitCode = 1;
    }
  }
});
for (const [signal, code] of [["SIGINT", 130], ["SIGTERM", 143], ["SIGHUP", 129]] as const) {
  process.once(signal, () => process.exit(code));
}

/** The installed package directories that `names` need at run time, from
 * their `dependencies` and the optional ones that are installed. Each one is
 * resolved as Node.js does: the nearest `node_modules` up from its user. */
function packageClosure(names: string[]): Set<string> {
  const found = new Set<string>();
  const pending = names.map((name) => ({ from: sdk, name, optional: false }));
  while (pending.length > 0) {
    const { from, name, optional } = pending.pop()!;
    let dir = from;
    let resolved: string | undefined;
    while (!resolved && dir.startsWith(sdk)) {
      const candidate = join(dir, "node_modules", name);
      if (existsSync(join(candidate, "package.json"))) resolved = candidate;
      dir = dirname(dir);
    }
    if (!resolved) {
      if (optional) continue;
      throw new Error(`${name} is not installed for ${from}: run npm ci`);
    }
    if (found.has(resolved)) continue;
    found.add(resolved);
    const manifest = JSON.parse(readFileSync(join(resolved, "package.json"), "utf8")) as Record<string, Record<string, string> | undefined>;
    for (const dep of Object.keys(manifest.dependencies ?? {})) pending.push({ from: resolved, name: dep, optional: false });
    for (const dep of Object.keys(manifest.optionalDependencies ?? {})) pending.push({ from: resolved, name: dep, optional: true });
  }
  return found;
}

/** The addon in native/, and the CLI next to it. */
const ADDON = /^reproit\..+\.node$/;
const CLI = /^reproit-[^.]+(\.exe)?$/;

/** native/ of the SDK in `to`, without the CLI: the tests run the CLI from
 * the Cargo target directory, and the app loads only the addon. The addon
 * is a hard link, because no test writes it. A copy of a debug binary is
 * about 150 MiB, and on Windows the virus scanner reads each new copy again
 * before the app may load it. Where no link can be made, as across two
 * volumes, it is a copy. */
function copyNative(to: string): void {
  const from = join(sdk, "native");
  const skipped = (source: string): boolean => CLI.test(basename(source)) || ADDON.test(basename(source));
  cpSync(from, to, { recursive: true, filter: (source) => !skipped(source) });
  for (const name of readdirSync(from).filter((entry) => ADDON.test(entry))) {
    try {
      linkSync(join(from, name), join(to, name));
    } catch (error) {
      if (!["EXDEV", "EPERM", "ENOTSUP"].includes((error as NodeJS.ErrnoException).code ?? "")) throw error;
      copyFileSync(join(from, name), join(to, name));
    }
  }
}

/** Package files that Node.js never loads: types, source maps, documents,
 * and tool settings. Each file that Windows makes takes 1 to 2 ms, and a
 * project held 3,800 files of packages, 10 s on the test VM (decision 350).
 * Without these it holds about half of them. */
const UNLOADED = /\.d\.[cm]?ts$|\.map$|\.(md|markdown|yml|yaml)$|^(licen[cs]e|changelog|history)(\..*)?$|^\./i;

/** How a project holds its packages. "shared": the project is made in a
 * folder whose `node_modules` all projects of this test process with the
 * same `packages` share, as an app in a workspace finds the packages that
 * are hoisted to its root. A copy is 2,400 files: 6.5 s on the test VM and
 * 0.1 s on Linux, and 24 s each with 8 at once, so a copy for each project
 * took most of the Windows suite (decision 350). A link to one copy cost
 * each sandboxed replay 0.8 s more on Windows, because the sandbox runs
 * Node.js with `--preserve-symlinks` and each module read crossed the link.
 * "copied": the project's own copy, for a test that changes a package or
 * needs it in the project. "linked": a link to the SDK's own
 * `node_modules`, for a test whose app never runs in the replay sandbox
 * (only with `--no-sandbox`, or with no CLI) and that never changes a
 * package. A change there would change the SDK's packages. */
export type Packages = "shared" | "copied" | "linked";

/** The folders that hold the shared packages of this test process, by package set. */
const sharedRoots = new Map<string, string>();

/** The folder whose `node_modules` holds `packages`, made once for each set. */
function sharedRoot(packages: string[]): string {
  const key = [...packages].sort().join(" ");
  let root = sharedRoots.get(key);
  if (root === undefined) {
    const run = process.env[RUN_ROOTS];
    // Removed when the test file ends, after the projects in it. The names
    // are short because a project sits inside this folder, and macOS limits
    // a Unix socket path to 104 bytes (a fixture listens on one in it).
    root = run ? runRoot(run, key, packages) : tempDir("rsp-", "file");
    if (!run) copyPackages(join(root, "node_modules"), packages);
    sharedRoots.set(key, root);
  }
  return root;
}

/** The file that a finished package folder holds: its package set. */
const SET_FILE = "set.txt";
/** How long a test process waits for another one to copy a package set. A
 * copy took 24 s on the test VM with 8 at once. */
const COPY_WAIT_MS = 180_000;

/** The folder in `run` for package set `key`, for all test processes of the
 * run. Each test process made its own copy, 6.5 s on the test VM and more
 * with 8 at once. The first process copies under a lock folder, and the
 * others wait for the set file. The name is 4 characters for the socket limit. */
function runRoot(run: string, key: string, packages: string[]): string {
  const root = join(run, createHash("sha256").update(key).digest("hex").slice(0, 4));
  const lock = `${root}.lock`;
  const waited = Date.now();
  while (!existsSync(join(root, SET_FILE))) {
    try {
      mkdirSync(lock);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code !== "EEXIST") throw error;
      if (Date.now() - waited > COPY_WAIT_MS) throw new Error(`no copy of the packages "${key}" in ${root} after ${COPY_WAIT_MS} ms`);
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 100);
      continue;
    }
    try {
      // A copy that a killed process left may be partial.
      rmSync(root, { recursive: true, force: true, maxRetries: 5 });
      copyPackages(join(root, "node_modules"), packages);
      writeFileSync(join(root, SET_FILE), key);
    } finally {
      rmSync(lock, { recursive: true, force: true });
    }
  }
  const held = readFileSync(join(root, SET_FILE), "utf8");
  if (held !== key) throw new Error(`the package sets "${held}" and "${key}" have one folder ${root}`);
  return root;
}

/** A temporary project that holds the fixture app, the SDK, and the
 * packages the app imports, in the layout of `sdk-ts`. The Windows
 * AppContainer reads only the project (decision 43) and the package folders
 * that Node.js loads from, so nothing may load from outside them.
 * `packages` are the packages the app imports beyond the frameworks and
 * `jsonwebtoken`. */
export function projectWithApp(packages: string[] = [], held: Packages = "shared"): string {
  const parent = held === "shared" ? sharedRoot(packages) : tmpdir();
  const dir = tempDir("rsa-", "test", parent);
  for (const part of ["package.json", "src", join("test", "fixtures")]) {
    cpSync(join(sdk, part), join(dir, part), { recursive: true });
  }
  copyNative(join(dir, "native"));
  if (held === "copied") copyPackages(join(dir, "node_modules"), packages);
  if (held === "linked") symlinkSync(join(sdk, "node_modules"), join(dir, "node_modules"), "junction");
  return dir;
}

/** Copies the packages that the fixture apps and `packages` need into `to`. */
function copyPackages(to: string, packages: string[]): void {
  const modules = join(sdk, "node_modules");
  for (const found of packageClosure(["express", "fastify", "jsonwebtoken", ...packages])) {
    // A nested package is copied with the top-level package that holds it.
    const [first = "", second = ""] = relative(modules, found).split(sep);
    const top = first.startsWith("@") ? join(first, second) : first;
    const copy = join(to, top);
    if (!existsSync(copy)) cpSync(join(modules, top), copy, { recursive: true, filter: (source) => !UNLOADED.test(basename(source)) });
  }
}

/** Every file under `dir`, none when it is missing, and not under a folder
 * named in `skip`. The entry types come with the listing: a sink or journal
 * renames a `.partial` file when it is complete, so a later stat of a listed
 * name can fail. */
export function filesUnder(dir: string, skip: string[] = []): string[] {
  if (!existsSync(dir)) return [];
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    if (skip.includes(entry.name)) return [];
    const path = join(dir, entry.name);
    return entry.isDirectory() ? filesUnder(path, skip) : [path];
  });
}

/** How long a test waits for a fixture app to exit. */
const EXIT_LIMIT_MS = 20_000;

/** Does `stop`, then waits at most `EXIT_LIMIT_MS` for the app to exit. */
async function stopApp(child: ChildProcess, stop: () => void): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) return;
  const exited = once(child, "exit");
  stop();
  let timer: NodeJS.Timeout | undefined;
  const limit = new Promise<never>((_resolve, reject) => {
    timer = setTimeout(() => reject(new Error(`the app did not exit in ${EXIT_LIMIT_MS} ms`)), EXIT_LIMIT_MS);
  });
  try {
    await Promise.race([exited, limit]);
  } finally {
    clearTimeout(timer);
  }
}

/** Ends a fixture app that has an IPC channel with exit code 1, and waits
 * for the exit. The engine locks a live journal, and on Windows the lock
 * also stops reads by other processes. So a test reads a journal after the
 * app ends. The exit writes the queued records, and after an exit with a
 * code other than 0 the SDK keeps the journal. */
export async function endApp(child: ChildProcess): Promise<void> {
  await stopApp(child, () => child.send("fail"));
}

/** Kills a fixture app and waits for the exit. Windows keeps the files of a
 * process open until it ends, so a cleanup must wait. */
export async function killApp(child: ChildProcess, signal: NodeJS.Signals = "SIGTERM"): Promise<void> {
  await stopApp(child, () => child.kill(signal));
}

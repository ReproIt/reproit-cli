// A temporary project for the tests that replay with the real CLI. The
// Windows AppContainer reads only the project (decision 43), so the fixture
// app, the SDK, and the packages it imports are copied into it.
import { cpSync, existsSync, mkdtempSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

const sdk = join(dirname(fileURLToPath(import.meta.url)), "..");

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

/** A temporary project that holds the fixture app, the SDK, and the
 * packages the app imports, in the layout of `sdk-ts`. The Windows
 * AppContainer reads only the project (decision 43), so nothing may load
 * from outside it. */
export function projectWithApp(): string {
  const dir = mkdtempSync(join(tmpdir(), "reproit-sdk-project-"));
  for (const part of ["package.json", "src", "native", join("test", "fixtures")]) {
    cpSync(join(sdk, part), join(dir, part), { recursive: true });
  }
  const modules = join(sdk, "node_modules");
  for (const found of packageClosure(["express", "fastify", "jsonwebtoken"])) {
    // A nested package is copied with the top-level package that holds it.
    const [first = "", second = ""] = relative(modules, found).split(sep);
    const top = first.startsWith("@") ? join(first, second) : first;
    const copy = join(dir, "node_modules", top);
    if (!existsSync(copy)) cpSync(join(modules, top), copy, { recursive: true });
  }
  return dir;
}


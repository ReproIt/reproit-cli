// The prebuilt binaries: the engine addon and the `reproit` CLI. Each
// platform has its own package, `@reproit/sdk-<platform>`, which npm installs
// as an optional dependency only on that platform. A source build in the
// repository puts them in native/ instead. engine.ts and bin/reproit.js both
// find their file here.

import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export const PLATFORMS = [
  "linux-x64-gnu",
  "linux-x64-musl",
  "linux-arm64-gnu",
  "linux-arm64-musl",
  "darwin-x64",
  "darwin-arm64",
  "win32-x64",
] as const;

/** This machine as `<os>-<arch>`, with the C library on Linux. A glibc
 * process reports its glibc version. A musl process (Alpine) reports none. */
export function platform(): string {
  const base = `${process.platform}-${process.arch}`;
  if (process.platform !== "linux") return base;
  const header = (process.report.getReport() as { header?: { glibcVersionRuntime?: string } }).header;
  return `${base}-${header?.glibcVersionRuntime ? "gnu" : "musl"}`;
}

const NATIVE = join(dirname(fileURLToPath(import.meta.url)), "..", "native");
const require = createRequire(import.meta.url);

/** The directory of the installed `@reproit/sdk-<name>`, or undefined. */
export function packageDir(
  name: string,
  resolve: (id: string) => string = require.resolve,
): string | undefined {
  try {
    return dirname(resolve(`@reproit/sdk-${name}/package.json`));
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "MODULE_NOT_FOUND") return undefined;
    throw error;
  }
}

/** The path of a prebuilt file for this platform. A source build in native/
 * comes first, so a repository that also has a published platform package
 * installed tests its own build. It fails with one message that names the
 * platform and the fix. */
export function binary(kind: "addon" | "cli", native = NATIVE, pkg = packageDir(platform())): string {
  const name = platform();
  const exe = process.platform === "win32" ? ".exe" : "";
  const file = kind === "addon" ? `reproit.${name}.node` : `reproit-${name}${exe}`;
  for (const dir of [native, pkg]) {
    if (dir !== undefined && existsSync(join(dir, file))) return join(dir, file);
  }
  const what = kind === "addon" ? "engine addon" : "reproit CLI";
  if (!(PLATFORMS as readonly string[]).includes(name)) {
    throw new Error(
      `@reproit/sdk has no ${what} for ${name}. Prebuilt platforms: ${PLATFORMS.join(", ")}. ` +
        "For a source build, run npm run build:native in sdk-ts.",
    );
  }
  if (pkg !== undefined) {
    throw new Error(`@reproit/sdk-${name} in ${pkg} has no ${file}. Run npm install again.`);
  }
  throw new Error(
    `@reproit/sdk cannot find its ${what} for ${name}: the package @reproit/sdk-${name} is not ` +
      "installed. npm skips it when optional dependencies are omitted, or when node_modules " +
      "comes from another platform. Run npm install --include=optional in this project.",
  );
}

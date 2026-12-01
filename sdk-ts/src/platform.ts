// The prebuilt binaries in native/: the engine addon and the `reproit` CLI
// for each platform. The package carries all of them, so an install never
// compiles Rust. engine.ts and bin/reproit.js both find their file here.

import { existsSync } from "node:fs";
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

/** The path of a prebuilt file for this platform. It fails with one message
 * that names the platform when the package has no build for it. */
export function binary(kind: "addon" | "cli", dir = NATIVE): string {
  const name = platform();
  const file = kind === "addon" ? `reproit.${name}.node` : `reproit-${name}${process.platform === "win32" ? ".exe" : ""}`;
  const path = join(dir, file);
  if (existsSync(path)) return path;
  const what = kind === "addon" ? "engine addon" : "reproit CLI";
  throw new Error(
    `@reproit/sdk has no ${what} for ${name}. Prebuilt platforms: ${PLATFORMS.join(", ")}. ` +
      "For a source build, run npm run build:native in sdk-ts.",
  );
}

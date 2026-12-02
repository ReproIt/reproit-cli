// Stages the eight npm packages of the SDK for npm publish or npm pack:
//
//   OUT_DIR/<platform>/  @reproit/sdk-<platform>: only that platform's engine
//                        addon and CLI, from native/ (scripts/prebuild.sh puts
//                        them there). Its `os`, `cpu`, and `libc` fields let
//                        npm install it only on that platform.
//   OUT_DIR/sdk/         @reproit/sdk: dist/ and bin/, with every platform
//                        package as an optional dependency at its own version.
//
// The optional dependencies are added here, not in package.json, because a
// lockfile cannot resolve a version that is not published yet, and npm ci
// then fails in the repository.
//
// Usage: node scripts/stage-packages.mjs [OUT_DIR]   (default: npm/)
// Run npm run build first (npm run stage does both).
import { copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { PLATFORMS } from "../src/platform.ts";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const out = resolve(process.argv[2] ?? join(root, "npm"));
const main = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));

/** Writes a fresh DIR with a package.json, and returns DIR. */
function packageDir(name, manifest) {
  const dir = join(out, name);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
  return dir;
}

for (const name of PLATFORMS) {
  const [os, cpu, libc] = name.split("-");
  const files = [`reproit.${name}.node`, `reproit-${name}${os === "win32" ? ".exe" : ""}`];
  for (const file of files) {
    if (!existsSync(join(root, "native", file))) {
      throw new Error(`native/${file} is missing: run scripts/prebuild.sh`);
    }
  }
  const dir = packageDir(name, {
    name: `@reproit/sdk-${name}`,
    version: main.version,
    description: `The ${name} engine addon and reproit CLI of @reproit/sdk.`,
    license: main.license,
    os: [os],
    cpu: [cpu],
    ...(libc ? { libc: [libc === "gnu" ? "glibc" : "musl"] } : {}),
    files,
  });
  for (const file of files) copyFileSync(join(root, "native", file), join(dir, file));
  console.log(`stage-packages: ${dir}`);
}

if (!existsSync(join(root, "dist", "index.js"))) throw new Error("dist/ is missing: run npm run build");
// The staged package is public and has no build step.
const { private: _, scripts: __, devDependencies: ___, ...manifest } = main;
manifest.optionalDependencies = Object.fromEntries(
  PLATFORMS.map((name) => [`@reproit/sdk-${name}`, main.version]),
);
const dir = packageDir("sdk", manifest);
for (const path of main.files) cpSync(join(root, path), join(dir, path), { recursive: true });
console.log(`stage-packages: ${dir}`);

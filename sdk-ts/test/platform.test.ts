import assert from "node:assert/strict";
import { mkdirSync, realpathSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { test } from "node:test";

import { tempDir } from "./project.ts";

import { binary, packageDir, platform, PLATFORMS } from "../src/platform.ts";

const exe = process.platform === "win32" ? ".exe" : "";

/** A directory that holds this platform's addon and CLI. */
function withBinaries(): string {
  const dir = tempDir("reproit-platform-");
  writeFileSync(join(dir, `reproit.${platform()}.node`), "");
  writeFileSync(join(dir, `reproit-${platform()}${exe}`), "");
  return dir;
}

void test("this machine is a prebuilt platform, with its C library on Linux", () => {
  const name = platform();
  assert.ok((PLATFORMS as readonly string[]).includes(name), name);
  if (process.platform === "linux") assert.match(name, /-(gnu|musl)$/);
});

void test("the developer build has the addon and the CLI for this platform", () => {
  assert.ok(binary("addon").endsWith(`reproit.${platform()}.node`));
  assert.match(binary("cli"), new RegExp(`reproit-${platform()}(\\.exe)?$`));
});

void test("an installed platform package gives the binaries when native/ has none", () => {
  const empty = tempDir("reproit-platform-");
  const pkg = withBinaries();
  assert.equal(binary("addon", empty, pkg), join(pkg, `reproit.${platform()}.node`));
  assert.equal(binary("cli", empty, pkg), join(pkg, `reproit-${platform()}${exe}`));
});

void test("a source build in native/ comes before the platform package", () => {
  const native = withBinaries();
  assert.equal(binary("addon", native, withBinaries()), join(native, `reproit.${platform()}.node`));
});

void test("the platform package is found from the SDK's own location", () => {
  const project = tempDir("reproit-platform-");
  const pkg = join(project, "node_modules", "@reproit", `sdk-${platform()}`);
  mkdirSync(pkg, { recursive: true });
  writeFileSync(join(pkg, "package.json"), JSON.stringify({ name: `@reproit/sdk-${platform()}` }));
  const from = join(project, "node_modules", "@reproit", "sdk", "dist", "platform.js");
  const { resolve } = createRequire(from);
  assert.equal(packageDir(platform(), resolve), realpathSync(pkg));
  assert.equal(packageDir("linux-sparc-gnu", resolve), undefined);
});

void test("a missing platform package gives one error that names the platform and the fix", () => {
  const empty = tempDir("reproit-platform-");
  assert.throws(() => binary("addon", empty, undefined), (error: Error) => {
    assert.equal(
      error.message,
      `@reproit/sdk cannot find its engine addon for ${platform()}: the package ` +
        `@reproit/sdk-${platform()} is not installed. npm skips it when optional dependencies ` +
        "are omitted, or when node_modules comes from another platform. " +
        "Run npm install --include=optional in this project.",
    );
    return true;
  });
  assert.throws(() => binary("cli", empty, undefined), /cannot find its reproit CLI for /);
});

void test("a platform package without the file says to install again", () => {
  const empty = tempDir("reproit-platform-");
  assert.throws(
    () => binary("addon", empty, empty),
    (error: Error) =>
      error.message === `@reproit/sdk-${platform()} in ${empty} has no reproit.${platform()}.node. ` +
        "Run npm install again.",
  );
});

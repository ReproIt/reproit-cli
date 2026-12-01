import assert from "node:assert/strict";
import { mkdtempSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

import { binary, platform, PLATFORMS } from "../src/platform.ts";

void test("this machine is a prebuilt platform, with its C library on Linux", () => {
  const name = platform();
  assert.ok((PLATFORMS as readonly string[]).includes(name), name);
  if (process.platform === "linux") assert.match(name, /-(gnu|musl)$/);
});

void test("the developer build has the addon and the CLI for this platform", () => {
  assert.ok(binary("addon").endsWith(`reproit.${platform()}.node`));
  assert.match(binary("cli"), new RegExp(`reproit-${platform()}(\\.exe)?$`));
});

void test("a missing binary gives one error that names the platform", () => {
  const empty = mkdtempSync(join(tmpdir(), "reproit-platform-"));
  assert.throws(() => binary("addon", empty), (error: Error) => {
    assert.match(error.message, new RegExp(`no engine addon for ${platform()}\\.`));
    assert.match(error.message, /Prebuilt platforms: linux-x64-gnu, .*win32-x64\./);
    return true;
  });
  assert.throws(() => binary("cli", empty), new RegExp(`no reproit CLI for ${platform()}\\.`));
});

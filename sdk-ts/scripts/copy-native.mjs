// A developer build: copies the addon and the CLI from the Cargo target
// directory to native/, under the names src/platform.ts looks for.
import { copyFileSync, existsSync, mkdirSync, rmSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { platform } from "../src/platform.ts";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(root, "..", "target");
const profile = process.env.REPROIT_NATIVE_PROFILE ?? "debug";
const library = {
  darwin: "libreproit_node.dylib",
  linux: "libreproit_node.so",
  win32: "reproit_node.dll",
}[process.platform];
if (!library) throw new Error(`no native build for ${process.platform}`);
const exe = process.platform === "win32" ? ".exe" : "";
const name = platform();
const copies = [
  [library, `reproit.${name}.node`],
  [`reproit${exe}`, `reproit-${name}${exe}`],
];
mkdirSync(join(root, "native"), { recursive: true });
for (const [from, to] of copies) {
  const source = join(target, profile, from);
  if (!existsSync(source)) throw new Error(`${source} is missing: run cargo build -p reproit-node -p reproit-cli`);
  const destination = join(root, "native", to);
  // macOS kills a process that loads a signed file overwritten in place, so
  // the copy goes to a new file.
  rmSync(destination, { force: true });
  copyFileSync(source, destination);
  console.log(`copied ${destination}`);
}

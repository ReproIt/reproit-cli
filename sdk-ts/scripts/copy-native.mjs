// Copies the native addon from the Cargo target directory to native/, under
// the name engine.ts loads: reproit.<platform>-<arch>.node.
import { copyFileSync, existsSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const target = process.env.CARGO_TARGET_DIR ?? join(root, "..", "target");
const profile = process.env.REPROIT_NATIVE_PROFILE ?? "debug";
const library = {
  darwin: "libreproit_node.dylib",
  linux: "libreproit_node.so",
  win32: "reproit_node.dll",
}[process.platform];
if (!library) throw new Error(`no native build for ${process.platform}`);
const source = join(target, profile, library);
if (!existsSync(source)) throw new Error(`${source} is missing: run cargo build -p reproit-node`);
mkdirSync(join(root, "native"), { recursive: true });
const destination = join(root, "native", `reproit.${process.platform}-${process.arch}.node`);
copyFileSync(source, destination);
console.log(`copied ${destination}`);

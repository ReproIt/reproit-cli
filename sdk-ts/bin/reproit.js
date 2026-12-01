#!/usr/bin/env node
// `npx reproit`: runs the prebuilt CLI for this platform, so a Node.js user
// needs no Rust toolchain.
import { spawn } from "node:child_process";
import { accessSync, chmodSync, constants } from "node:fs";

import { binary } from "../dist/platform.js";

let cli;
try {
  cli = binary("cli");
} catch (error) {
  console.error(`reproit: ${error.message}`);
  process.exit(1);
}
if (process.platform !== "win32") {
  try {
    accessSync(cli, constants.X_OK);
  } catch {
    // A package manager can drop the execute bit of a file that is not a bin entry.
    chmodSync(cli, 0o755);
  }
}

const child = spawn(cli, process.argv.slice(2), { stdio: "inherit" });
// A container stop sends SIGTERM to this process only, so it goes on to the
// CLI, and `reproit run` can drain captures. A terminal sends SIGINT and
// SIGHUP to the whole process group, so the CLI already has them.
const signals = ["SIGINT", "SIGTERM", "SIGHUP"];
process.on("SIGTERM", () => child.kill("SIGTERM"));
process.on("SIGINT", () => {});
process.on("SIGHUP", () => {});
child.on("error", (error) => {
  console.error(`reproit: cannot start ${cli}: ${error.message}`);
  process.exit(1);
});
child.on("exit", (code, signal) => {
  if (signal) {
    for (const name of signals) process.removeAllListeners(name);
    process.kill(process.pid, signal);
  } else {
    process.exit(code ?? 1);
  }
});

// The `reproit` npm command (bin/reproit.js): it runs the prebuilt CLI for
// this platform, so a Node.js user needs no Rust toolchain.

import { spawn } from "node:child_process";
import { accessSync, chmodSync, constants } from "node:fs";
import { constants as os } from "node:os";

import { binary } from "./platform.ts";

/** Signals that no terminal sends, so only a direct `kill` brings them, and
 * the launcher passes them on. */
const FORWARDED: NodeJS.Signals[] = ["SIGTERM", "SIGUSR2", "SIGALRM"];
/** Signals that a terminal sends to its whole foreground process group, so
 * the child already has them. As PID 1 in a container there is no such
 * group delivery, and the launcher passes them on too. */
const GROUP: NodeJS.Signals[] = ["SIGINT", "SIGHUP", "SIGQUIT"];

/** Runs `reproit ARGS`. When the CLI is missing, it fails with the message. */
export function launch(args: string[], findCli: () => string = () => binary("cli")): void {
  let cli: string;
  try {
    cli = findCli();
  } catch (error) {
    console.error(`reproit: error: ${(error as Error).message}`);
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
  start(cli, args);
}

/** Runs PROGRAM with this process's stdio, passes signals on, and exits as
 * it exits: with its code, or with 128 + N when signal N ended it (decision
 * 67). Raising the signal again is no use as PID 1, where the kernel drops
 * it, and the launcher then exited with 0. */
function start(program: string, args: string[]): void {
  const child = spawn(program, args, { stdio: "inherit" });
  if (process.platform !== "win32") {
    for (const name of FORWARDED) process.on(name, () => child.kill(name));
    for (const name of GROUP) {
      process.on(name, () => (process.pid === 1 ? child.kill(name) : undefined));
    }
  } else {
    // The console sends Ctrl-C and close to every process on it, and the
    // child decides.
    for (const name of ["SIGINT", "SIGHUP"] as const) process.on(name, () => {});
  }
  child.on("error", (error: NodeJS.ErrnoException) => {
    console.error(`reproit: cannot start ${program}: ${error.message}`);
    process.exit(error.code === "ENOENT" ? 127 : 126);
  });
  child.on("exit", (code, signal) => {
    process.exit(signal ? 128 + os.signals[signal] : (code ?? 1));
  });
}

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

/** Runs `reproit ARGS`. When the CLI is missing, `reproit run -- COMMAND`
 * runs COMMAND with no supervisor, because a missing engine package must
 * not stop the app (decision 160). Other commands fail. */
export function launch(
  args: string[],
  findCli: () => string = () => binary("cli"),
  findAddon: () => string = () => binary("addon"),
): void {
  let cli: string;
  try {
    cli = findCli();
  } catch (error) {
    const message = (error as Error).message;
    const command = args[0] === "run" && args[1] === "--" ? args.slice(2) : [];
    if (command.length === 0) {
      console.error(`reproit: ${message}`);
      process.exit(1);
    }
    // The CLI and the addon come in one package. When both are missing, the
    // SDK in the app prints the one warning, so this one would be a second.
    if (found(findAddon)) console.warn(`reproit: ${message} Until then, nothing is recorded.`);
    supervise(command[0]!, command.slice(1));
    return;
  }
  if (process.platform !== "win32") {
    try {
      accessSync(cli, constants.X_OK);
    } catch {
      // A package manager can drop the execute bit of a file that is not a bin entry.
      chmodSync(cli, 0o755);
    }
  }
  supervise(cli, args);
}

function found(find: () => string): boolean {
  try {
    find();
    return true;
  } catch {
    return false;
  }
}

/** Runs PROGRAM with this process's stdio, passes signals on, and exits as
 * it exits: with its code, or with 128 + N when signal N ended it, as
 * `reproit run` does (decision 67). Raising the signal again is no use as
 * PID 1, where the kernel drops it, and the launcher then exited with 0. */
function supervise(program: string, args: string[]): void {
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

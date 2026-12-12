// Counts the docker calls of one CLI run (decision 350), so that the
// container commands of a seeded replay cannot grow back. The shim is a link
// of node named `docker`: the CLI starts only an `.exe` on Windows, so a shell
// script cannot take its place there. Off Windows the link is symbolic,
// because Homebrew's node loads its library relative to its real folder,
// which a hard link elsewhere does not have. A preload in `NODE_OPTIONS` logs each
// call of the shim and runs the real docker with the same stdio. Any other
// node process, such as the app, ignores the preload.
import { spawnSync } from "node:child_process";
import { copyFileSync, existsSync, linkSync, mkdirSync, readFileSync, symlinkSync, writeFileSync } from "node:fs";
import { delimiter, join } from "node:path";

const PRELOAD = `"use strict";
const { appendFileSync } = require("node:fs");
const { basename, extname } = require("node:path");
if (basename(process.argv0, extname(process.argv0)).toLowerCase() === "docker") {
  // Node made the first argument a path in the working folder: take its name back.
  const args = [basename(process.argv[1] ?? ""), ...process.argv.slice(2)];
  appendFileSync(process.env.REPROIT_TEST_DOCKER_LOG, JSON.stringify(args) + "\\n");
  const real = require("node:child_process").spawnSync(process.env.REPROIT_TEST_DOCKER, args, { stdio: "inherit" });
  process.exit(real.status ?? 1);
}
`;

/** The real docker on PATH, or undefined when there is none. */
function realDocker(): string | undefined {
  const windows = process.platform === "win32";
  const found = windows ? spawnSync("where.exe", ["docker.exe"], { encoding: "utf8" }) : spawnSync("sh", ["-c", "command -v docker"], { encoding: "utf8" });
  const first = found.status === 0 ? found.stdout.split(/\r?\n/)[0]?.trim() : undefined;
  return first ? first : undefined;
}

export type DockerCount = { env: NodeJS.ProcessEnv; calls: () => string[][] };

/** A shim folder in `dir` (the sandbox grants the project) and the env that
 * puts it first on PATH. Undefined when no docker is installed. */
export function dockerCount(dir: string): DockerCount | undefined {
  const real = realDocker();
  if (!real) return undefined;
  const shim = join(dir, ".docker-count");
  mkdirSync(shim, { recursive: true });
  const docker = join(shim, process.platform === "win32" ? "docker.exe" : "docker");
  if (!existsSync(docker)) {
    if (process.platform !== "win32") symlinkSync(process.execPath, docker);
    else {
      try {
        linkSync(process.execPath, docker);
      } catch {
        copyFileSync(process.execPath, docker);
      }
    }
  }
  const preload = join(shim, "count.cjs");
  const log = join(shim, "calls.log");
  writeFileSync(preload, PRELOAD);
  writeFileSync(log, "");
  // NODE_OPTIONS reads a backslash as an escape, and Windows takes forward slashes.
  const required = `--require "${preload.replaceAll("\\", "/")}"`;
  const options = [process.env.NODE_OPTIONS, required].filter(Boolean).join(" ");
  // Windows names the variable `Path`, and a second `PATH` key would be ambiguous.
  const key = Object.keys(process.env).find((name) => name.toUpperCase() === "PATH") ?? "PATH";
  const path = [shim, process.env[key] ?? ""].join(delimiter);
  const env = { ...process.env, [key]: path, NODE_OPTIONS: options, REPROIT_TEST_DOCKER: real, REPROIT_TEST_DOCKER_LOG: log };
  const calls = (): string[][] => readFileSync(log, "utf8").split("\n").filter(Boolean).map((line) => JSON.parse(line) as string[]);
  return { env, calls };
}

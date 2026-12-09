// Ports for the fixture apps and the stub servers of the tests. A fixture
// app listens on port 0 and names its port in a file (`listen-port.ts`). A
// port that the test picks and frees first can be taken by another process
// before the app binds it. Then the app cannot listen, or the test talks to
// the other listener.
import type { ChildProcess } from "node:child_process";
import { readFileSync, rmSync } from "node:fs";
import { createServer as createNetServer, type Server } from "node:net";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

/** How long a test waits for a fixture app to listen. A fresh copy starts
 * in up to 16 s on the Windows VM (decision 102). */
const LISTEN_LIMIT_MS = 60_000;
const POLL_MS = 50;

const preload = pathToFileURL(join(import.meta.dirname, "listen-port.ts")).href;
let made = 0;

export interface AppPort {
  /** The variables that make the app listen on a free port and name it. */
  env: Record<string, string>;
  /** The port of `child`, once it listens. Throws when the app ends first or
   * does not listen in `LISTEN_LIMIT_MS`. */
  port: (child: ChildProcess) => Promise<number>;
}

/** A port file in `dir` for one start of a fixture app. */
export function appPort(dir: string): AppPort {
  made += 1;
  const file = join(dir, `.test-port-${process.pid}-${made}`);
  rmSync(file, { force: true });
  const options = [process.env.NODE_OPTIONS, `--import=${preload}`].filter(Boolean).join(" ");
  return {
    env: { PORT: "0", NODE_OPTIONS: options, REPROIT_TEST_PORT_FILE: file },
    port: (child) => waitForPort(file, child),
  };
}

function readPort(file: string): string | undefined {
  try {
    return readFileSync(file, "utf8");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
    throw error;
  }
}

async function waitForPort(file: string, child: ChildProcess): Promise<number> {
  const deadline = performance.now() + LISTEN_LIMIT_MS;
  for (;;) {
    const text = readPort(file);
    if (text !== undefined) {
      rmSync(file, { force: true });
      const port = Number(text);
      if (!Number.isInteger(port) || port < 1 || port > 65_535) throw new Error(`the app named no valid port: ${text}`);
      return port;
    }
    if (child.exitCode !== null || child.signalCode !== null) {
      throw new Error(`the app ended before it listened: exit ${child.exitCode}, signal ${child.signalCode}`);
    }
    if (performance.now() > deadline) throw new Error(`the app did not listen in ${LISTEN_LIMIT_MS} ms`);
    await new Promise((resolve) => setTimeout(resolve, POLL_MS));
  }
}

export interface RefusedPort {
  port: number;
  /** Ends the refusal and listens with `server` on the port. */
  listen: (server: Server) => Promise<void>;
  /** Ends the refusal and frees the port. */
  close: () => Promise<void>;
}

/** Ports below the ephemeral ranges of Linux (from 32768) and of macOS and
 * Windows (from 49152). No system gives them to a listener on port 0 or to
 * an outgoing connection. */
const FIXED_PORTS = { first: 20_000, last: 32_000 };
const PICK_ATTEMPTS = 50;

/** A loopback port that refuses each connection, as a sink that is down.
 * Nothing listens on it, and the port is outside the ephemeral ranges, so
 * no other socket of the tests takes it. An ephemeral port is not safe:
 * Linux gives the source port of one outgoing connection to another
 * connection with a different peer, and then the later listen fails with
 * `EADDRINUSE` (decision 324). A listener that ends each connection gives
 * the engine another error than a refusal. */
export async function refusedPort(): Promise<RefusedPort> {
  for (let attempt = 0; attempt < PICK_ATTEMPTS; attempt++) {
    const port = FIXED_PORTS.first + Math.floor(Math.random() * (FIXED_PORTS.last - FIXED_PORTS.first));
    const probe = createNetServer();
    if (!(await listenOn(probe, port).then(() => true, () => false))) continue;
    await new Promise<void>((resolve) => probe.close(() => resolve()));
    return { port, listen: (server) => listenOn(server, port), close: () => Promise.resolve() };
  }
  throw new Error(`no free port from ${FIXED_PORTS.first} to ${FIXED_PORTS.last}`);
}

function listenOn(server: Server, port: number): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    server.once("error", reject);
    server.listen(port, "127.0.0.1", () => {
      server.off("error", reject);
      resolve();
    });
  });
}

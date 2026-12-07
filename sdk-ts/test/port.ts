// Ports for the fixture apps and the stub servers of the tests. A fixture
// app listens on port 0 and names its port in a file (`listen-port.ts`). A
// port that the test picks and frees first can be taken by another process
// before the app binds it. Then the app cannot listen, or the test talks to
// the other listener.
import type { ChildProcess } from "node:child_process";
import { readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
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

export interface DownServer {
  port: number;
  /** From now on the server answers each request with an empty 200. */
  up: () => void;
  close: () => Promise<void>;
}

/** A loopback HTTP server that is down: it ends each connection at once,
 * until `up`. It stays bound, so no other process takes its port while the
 * test needs it down. Close it in a `finally`. */
export async function downServer(): Promise<DownServer> {
  let down = true;
  const server = createServer((_request, response) => response.end());
  server.on("connection", (socket) => {
    if (down) socket.destroy();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  return {
    port,
    up: () => {
      down = false;
    },
    close: () =>
      new Promise<void>((resolve) => {
        server.closeAllConnections();
        server.close(() => resolve());
      }),
  };
}

// Ports for the fixture apps and the stub servers of the tests. A fixture
// app listens on port 0 and names its port in a file (`listen-port.ts`). A
// port that the test picks and frees first can be taken by another process
// before the app binds it. Then the app cannot listen, or the test talks to
// the other listener.
import type { ChildProcess } from "node:child_process";
import { once } from "node:events";
import { readFileSync, rmSync } from "node:fs";
import { type AddressInfo, connect, createServer as createNetServer, type Server, type Socket } from "node:net";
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

/** How long a release of the held port may take. */
const RELEASE_LIMIT_MS = 5_000;

/** A loopback port that refuses each connection, as a sink that is down.
 * A connected client socket holds the port, so no other process can listen
 * on it, but nothing listens there. A freed port that the test picks can be
 * taken by another process, and a listener that ends each connection gives
 * the engine another error than a refusal. Close it in a `finally`. */
export async function refusedPort(): Promise<RefusedPort> {
  const holder = createNetServer();
  await new Promise<void>((resolve) => holder.listen(0, "127.0.0.1", resolve));
  const accepted = once(holder, "connection") as Promise<[Socket]>;
  const client = connect((holder.address() as AddressInfo).port, "127.0.0.1");
  client.on("error", () => undefined);
  await once(client, "connect");
  const [socket] = await accepted;
  socket.on("error", () => undefined);
  // No new connection reaches the holder. The two sockets stay open.
  holder.close();
  const port = client.localPort;
  if (port === undefined) throw new Error("the holding socket has no port");
  let released: Promise<void> | undefined;
  // The accepted side closes first, so its TIME_WAIT is on the port of the
  // holder and not on `port`.
  const release = (): Promise<void> =>
    (released ??= (async () => {
      const closed = once(client, "close");
      socket.destroy();
      let timer: NodeJS.Timeout | undefined;
      const limit = new Promise<never>((_resolve, reject) => {
        timer = setTimeout(() => reject(new Error("the held port was not released")), RELEASE_LIMIT_MS);
      });
      try {
        await Promise.race([closed, limit]);
      } finally {
        clearTimeout(timer);
      }
    })());
  return {
    port,
    listen: async (server) => {
      await release();
      await new Promise<void>((resolve, reject) => {
        server.once("error", reject);
        server.listen(port, "127.0.0.1", () => {
          server.off("error", reject);
          resolve();
        });
      });
    },
    close: release,
  };
}

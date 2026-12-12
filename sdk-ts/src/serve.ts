// Serving. In record and off mode, the first `listen` ends startup and
// listens as usual. In replay mode `listen` opens no port: it ends startup,
// connects to the CLI, and runs each recorded operation in-process. An HTTP
// operation goes into the server through an in-memory socket pair, and the
// middleware reports its outcome back here.

import type http from "node:http";
import { duplexPair } from "node:stream";

import { bodyBytes, type Body, EMPTY_BODY, native, type RawOutcome, SDK_VERSION } from "./engine.ts";
import { runJob } from "./hooks/task.ts";
import { realHttp } from "./hooks/http.ts";
import { watchBody } from "./middleware/begin.ts";
import { currentMode, finishStartup, newContext, real } from "./mode.ts";

// The SDK takes node:http with `getBuiltinModule`: an `import` of it makes its
// whole namespace, which loads undici, about 40 ms of each start on Windows
// (decision 357).
const nodeHttp = process.getBuiltinModule("node:http");

export const OPERATION_HEADER = "x-reproit-operation";
export const NAME_HEADER = "x-reproit-name";

interface RunOperation {
  id: string;
  name: string;
  parent: string | null;
  /** Send the body with spaces up to this length (decision 434). */
  body_bytes?: number;
  // The record format's Input: `{ kind, input }`.
  input: {
    kind: string;
    input: { method?: string; path?: string; headers?: [string, string][]; body?: Body; message?: unknown };
  };
}

interface Replayed {
  outcome: RawOutcome;
  handled: boolean;
}

const waiting = new Map<string, (replayed: Replayed) => void>();

/** Called by the middleware when a replayed request finishes. */
export function reportOutcome(id: string, outcome: RawOutcome, handled: boolean): void {
  waiting.get(id)?.({ outcome, handled });
  waiting.delete(id);
}

/** Without the middleware there is no reported outcome, so the response
 * itself is the outcome. */
const OUTCOME_WAIT_MS = 2_000;

/** How long an HTTP operation waits for the server of the middleware to
 * listen, when the middleware exists and no server of it listens yet. */
const APP_SERVER_WAIT_MS = 10_000;

/** The servers of the SDK middleware: the Fastify instance server, and each
 * server whose Express app holds an `express()` middleware. */
const appServers = new WeakSet<http.Server>();
/** Each `express()` middleware, to find its app server at `listen`. */
const middlewares = new WeakSet<object>();
/** Replay mode: the servers that called `listen`, in order. */
const listening: http.Server[] = [];
let middlewareMade = false;
let fallback: http.Server | null = null;
const listenWaiters = new Set<() => void>();

export function markAppServer(server: unknown): void {
  middlewareMade = true;
  if (server instanceof nodeHttp.Server) appServers.add(server as http.Server);
}

export function markMiddleware<T extends object>(middleware: T): T {
  middlewareMade = true;
  middlewares.add(middleware);
  return middleware;
}

type Stack = { handle?: unknown }[];
type Routed = { router?: { stack?: Stack }; _router?: { stack?: Stack } };

/** True when a request listener of `server` is an Express app with an
 * `express()` middleware in its own stack, where the docs put it. */
function holdsMiddleware(server: http.Server): boolean {
  return server.listeners("request").some((listener) => {
    const app = listener as Routed;
    const stack = app._router?.stack ?? app.router?.stack;
    return Array.isArray(stack) && stack.some((layer) => typeof layer.handle === "function" && middlewares.has(layer.handle));
  });
}

/** The server that replays an HTTP operation: the one the middleware runs on,
 * as in production. A helper server in the same process can listen first
 * (trial 53). Without the middleware, or when no server of it listens in
 * `APP_SERVER_WAIT_MS`, the first server that listened. */
async function appServer(): Promise<http.Server> {
  const find = (): http.Server | undefined => listening.find((server) => appServers.has(server));
  if (!find() && middlewareMade && !fallback) {
    await new Promise<void>((resolve) => {
      const timer = real.setTimeout(done, APP_SERVER_WAIT_MS);
      function done(): void {
        real.clearTimeout(timer);
        listenWaiters.delete(check);
        resolve();
      }
      function check(): void {
        if (find()) done();
      }
      listenWaiters.add(check);
    });
  }
  const found = find();
  if (found) return found;
  fallback ??= listening[0] ?? null;
  if (!fallback) throw new Error("no server listens");
  return fallback;
}

async function runHttp(operation: RunOperation): Promise<Replayed> {
  const server = await appServer();
  const { method = "GET", path = "/", headers = [], body = { encoding: "empty" } } = operation.input.input;
  let bytes = bodyBytes(body) ?? Buffer.alloc(0);
  const padding = (operation.body_bytes ?? 0) - bytes.length;
  if (padding > 0) bytes = Buffer.concat([bytes, Buffer.alloc(padding, " ")]);
  const requestHeaders: Record<string, string> = {};
  for (const [name, value] of headers) {
    if (name !== "content-length" && name !== "transfer-encoding") requestHeaders[name] = value;
  }
  // A declared body that the recording does not hold never came: the
  // process ended first. The app gets the head and no byte, as it did. The
  // rule is `Input::body_missing` of the engine (decision 328).
  const length = headers.find(([name]) => name === "content-length")?.[1];
  const chunked = headers.find(([name]) => name === "transfer-encoding")?.[1];
  const missing = body.encoding === "empty" && (Number(length) > 0 || chunked !== undefined);
  if (missing && chunked !== undefined) requestHeaders["transfer-encoding"] = chunked;
  else requestHeaders["content-length"] = missing ? String(length) : String(bytes.length);
  requestHeaders[OPERATION_HEADER] = operation.id;
  requestHeaders[NAME_HEADER] = operation.name;
  const reported = new Promise<Replayed>((resolve) => waiting.set(operation.id, resolve));
  const [client, serverSide] = duplexPair();
  server.emit("connection", serverSide);
  const response = await new Promise<{ status: number; headers: [string, string][]; body: Buffer }>((resolve, reject) => {
    const request = realHttp.request(
      { method, path, headers: requestHeaders, createConnection: () => client },
      (incoming) => {
        const chunks: Buffer[] = [];
        incoming.on("data", (chunk: Buffer) => chunks.push(chunk));
        incoming.on("end", () => {
          const pairs = Object.entries(incoming.headers).map(([k, v]) => [k, String(v)] as [string, string]);
          resolve({ status: incoming.statusCode ?? 0, headers: pairs, body: Buffer.concat(chunks) });
        });
      },
    );
    request.on("error", reject);
    if (missing) request.flushHeaders();
    else request.end(bytes);
  });
  const fallback = new Promise<Replayed>((resolve) =>
    setImmediate(() => {
      const timer = real.setTimeout(() => {
        const outcome: RawOutcome = { status: response.status, headers: response.headers, body: EMPTY_BODY, error: null };
        resolve({ outcome, handled: response.status !== 404 });
      }, OUTCOME_WAIT_MS);
      void reported.then(() => real.clearTimeout(timer));
    }),
  );
  return Promise.race([reported, fallback]);
}

async function runOperation(operation: RunOperation): Promise<Replayed> {
  const { kind, input } = operation.input;
  if (kind === "http") return runHttp(operation);
  if (kind === "job") return runJob(newContext(operation.id, operation.name), operation.name, input.message ?? null);
  const error = { error_type: "unsupported_operation", frame: "", route: operation.name, message: "" };
  return { outcome: { status: 500, headers: [], body: EMPTY_BODY, error }, handled: false };
}

/** Replay fails closed: a fault in it ends the process. */
function replayFailed(error: unknown): void {
  console.error("reproit: replay failed:", error);
  process.exit(70);
}

/** Runs each operation the CLI starts without waiting for the earlier ones,
 * and sends each outcome when it finishes (decision 94). Strict replay
 * starts one at a time, so it still runs them in order. */
async function replayLoop(): Promise<void> {
  native.connectControl(SDK_VERSION);
  // An uncaught error ends the app while a worker thread still waits for the
  // next operation, and Node.js waits for that thread at exit.
  process.once("exit", () => native.closeControl());
  for (;;) {
    const json = await native.nextOperation();
    if (json === null) break;
    const operation = JSON.parse(json) as RunOperation;
    runOperation(operation).then(({ outcome, handled }) => {
      native.sendOutcome(operation.id, JSON.stringify(outcome), handled);
    }, replayFailed).catch(replayFailed);
  }
  process.exit(0);
}

export function install(): void {
  // Called below with apply, so `this` is the server.
  // eslint-disable-next-line @typescript-eslint/unbound-method
  const realListen = nodeHttp.Server.prototype.listen;
  let started = false;
  nodeHttp.Server.prototype.listen = function listen(this: http.Server, ...args: unknown[]): http.Server {
    finishStartup();
    // Watch each body before any body parser reads it (decision 264).
    if (currentMode() === "record") this.prependListener("request", (request: http.IncomingMessage) => watchBody(request));
    if (currentMode() !== "replay") return realListen.apply(this, args as Parameters<typeof realListen>);
    listening.push(this);
    if (holdsMiddleware(this)) appServers.add(this);
    for (const check of listenWaiters) check();
    const callback = args.find((arg) => typeof arg === "function") as (() => void) | undefined;
    // Frameworks read the address once listening (Fastify logs it). The
    // server is bound to nothing, so it reports the requested port.
    const requested = args.find((arg) => typeof arg === "number" || (typeof arg === "object" && arg !== null));
    const port = typeof requested === "number" ? requested : Number((requested as { port?: unknown } | undefined)?.port ?? 0);
    this.address = () => ({ address: "127.0.0.1", family: "IPv4", port });
    const first = !started;
    started = true;
    process.nextTick(() => {
      if (callback) callback();
      this.emit("listening");
      if (first) replayLoop().catch(replayFailed);
    });
    return this;
  };
}

// The parts of an HTTP operation that the Express and Fastify middleware
// share: the request and response as the record format holds them, and the
// begin record. Without the begin record, a crash during the request leaves
// effects with no operation, so the journal gives no crash capture (trial 12,
// Fastify).

import type { IncomingMessage, ServerResponse } from "node:http";

import { deferredBody, type RawBody, rawBody, type RawOutcome } from "../engine.ts";
import { beginOperation, failureFor, journalInput, type OpContext } from "../mode.ts";

// The SDK takes node:http with `getBuiltinModule`: an `import` of it makes its
// whole namespace, which loads undici, about 40 ms of each start on Windows
// (decision 357).
const nodeHttp = process.getBuiltinModule("node:http");

/** An HTTP input as the journal stores it. */
export interface HttpInput {
  method: string;
  path: string;
  headers: [string, string][];
  body: RawBody;
}

export function headerPairs(headers: Record<string, unknown>): [string, string][] {
  const pairs: [string, string][] = [];
  for (const name of Object.keys(headers)) {
    const value = headers[name] as string | number | string[] | undefined;
    if (value !== undefined) pairs.push([name.toLowerCase(), Array.isArray(value) ? value.join(", ") : String(value)]);
  }
  return pairs;
}

export function httpInput(method: string, path: string, headers: Record<string, unknown>): HttpInput {
  const pairs = headerPairs(headers);
  const contentType = pairs.find(([name]) => name === "content-type")?.[1];
  return { method, path, headers: pairs, body: deferredBody(contentType) };
}

/** The outcome. In record mode the body bytes go to the engine as a buffer;
 * in replay they go back to the dispatcher inline. */
export function httpOutcome(
  context: OpContext,
  response: { statusCode: number; getHeaders(): Record<string, unknown> },
  sent: Buffer,
  inline: boolean,
): RawOutcome {
  const headers = headerPairs(response.getHeaders());
  const contentType = headers.find(([name]) => name === "content-type")?.[1];
  const status = response.statusCode;
  const body = inline ? rawBody(sent, contentType) : deferredBody(contentType);
  return { status, headers, body, error: failureFor(context, status) };
}

/** The body chunks of a watched request, and the work to run when the
 * parser pushes its end. */
interface Watch {
  chunks: Buffer[];
  ended?: () => void;
}

const watched = new WeakMap<IncomingMessage, Watch>();
const sending = new WeakMap<ServerResponse, Buffer[]>();
let hooked = false;

/** Patches the prototypes once. Own methods on each request and response
 * took the slow path of V8, because Express replaces their prototypes, and
 * cost Express about 5 us per request (decision 326). */
function hookPrototypes(): void {
  if (hooked) return;
  hooked = true;
  // eslint-disable-next-line @typescript-eslint/unbound-method
  const { push } = nodeHttp.IncomingMessage.prototype;
  nodeHttp.IncomingMessage.prototype.push = function watchedPush(this: IncomingMessage, chunk: unknown, encoding?: BufferEncoding): boolean {
    const watch = watched.get(this);
    if (watch && chunk === null) watch.ended?.();
    else if (watch && chunk !== undefined) watch.chunks.push(Buffer.from(chunk as Uint8Array));
    return push.call(this, chunk, encoding);
  };
  // eslint-disable-next-line @typescript-eslint/unbound-method
  const { write, end } = nodeHttp.ServerResponse.prototype;
  nodeHttp.ServerResponse.prototype.write = function watchedWrite(this: ServerResponse, chunk: unknown, ...rest: unknown[]): boolean {
    keepSent(this, chunk, rest[0]);
    return (write as (...a: unknown[]) => boolean).call(this, chunk, ...rest);
  };
  nodeHttp.ServerResponse.prototype.end = function watchedEnd(this: ServerResponse, chunk?: unknown, ...rest: unknown[]): ServerResponse {
    if (typeof chunk !== "function") keepSent(this, chunk, rest[0]);
    return (end as (...a: unknown[]) => ServerResponse).call(this, chunk, ...rest);
  };
}

/** Keeps a chunk of a watched response. An event stream keeps none: it can
 * run for hours, and its capture is `unsupported`, so its body is never
 * compared. */
function keepSent(response: ServerResponse, chunk: unknown, encoding: unknown): void {
  const chunks = sending.get(response);
  if (!chunks || /^\s*text\/event-stream\b/i.test(String(response.getHeader("content-type") ?? ""))) return;
  if (typeof chunk === "string") chunks.push(Buffer.from(chunk, (encoding as BufferEncoding) ?? "utf8"));
  else if (chunk instanceof Uint8Array) chunks.push(Buffer.from(chunk));
}

/** Watches the response: every chunk the app writes. */
export function watchResponse(response: ServerResponse): Buffer[] {
  hookPrototypes();
  const chunks: Buffer[] = [];
  sending.set(response, chunks);
  return chunks;
}

/** Watches the request stream: every chunk the HTTP parser pushes. Record
 * mode starts it as each request arrives (`serve.ts`), so a body parser
 * before the middleware cannot hide the body (decision 264). */
export function watchBody(request: IncomingMessage): Buffer[] {
  const known = watched.get(request);
  if (known) return known.chunks;
  hookPrototypes();
  const watch: Watch = { chunks: [] };
  watched.set(request, watch);
  return watch.chunks;
}

/** Keeps no more of the body of a request that is not recorded. */
export function unwatchBody(request: IncomingMessage): void {
  watched.get(request)?.chunks.splice(0);
  watched.delete(request);
}

/** Why a capture is incomplete: an HTTP server that `serve.ts` does not
 * watch (such as `https`), and a body parser before the middleware. */
export const READ_EARLY =
  "a body parser read the request body before app.use(reproit.express()), so the capture has no request body";

let warnedRead = false;

/** True when the body was read before the middleware saw the request, and
 * nothing watched it. Warns once with the fix. */
export function readTooEarly(request: IncomingMessage): boolean {
  const { "content-length": length, "transfer-encoding": chunked } = request.headers;
  if (watched.has(request) || !request.readableEnded || ((length ?? "0") === "0" && !chunked)) return false;
  if (!warnedRead) process.stderr.write(`reproit: warning: ${READ_EARLY}. Put it before express.json() and the other body parsers.\n`);
  warnedRead = true;
  return true;
}

/** Journals the request when it arrives, and again with its body once the
 * body is read, so a crash in the handler keeps the input. `received` fills
 * with the body chunks as the server reads them. The second record has no
 * headers: the journal reader keeps those of the first, and redacting them
 * twice cost about 10 us per request (decision 209). */
export function journalBegin(context: OpContext, input: HttpInput, request: IncomingMessage, received: Buffer[]): void {
  beginOperation(context, { kind: "http", input: { ...input, body: { ...input.body, raw: "" } } });
  const withBody = (): void => {
    if (received.length === 0) return;
    const body = { ...input.body, raw: Buffer.concat(received).toString("base64") };
    journalInput(context, { kind: "http", input: { ...input, headers: [], body } });
  };
  // The parser pushed the whole body already, or pushes its end later. An
  // `end` listener for each request cost more (decision 326).
  const watch = watched.get(request);
  if (request.complete || request.readableEnded || !watch) withBody();
  else watch.ended = withBody;
}
